//! Times the sequential decoder against `xz-native` on one file, single-threaded, whole
//! compressed file in memory, alternating the two and reporting the best of several rounds.
//!
//! Two comparisons:
//!   streaming  output handed over in pieces and discarded, as a streaming reader uses it:
//!              `blazing_xz::decompress` into a sink against `xz_native::XzReader` with a
//!              4 MiB buffer
//!   one-shot   whole output in one `Vec`: `blazing_xz::decompress` into a preallocated `Vec`
//!              against `xz_native::decompress`
//!
//! Usage: cargo run --release --example bench -- FILE.xz [ROUNDS]

use std::io::Read;
use std::time::Instant;

fn main() {
    let path = std::env::args().nth(1).expect("usage: bench FILE.xz [ROUNDS]");
    let rounds: usize = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(3);
    let data = std::fs::read(&path).expect("read input");
    let size = blazing_xz::read_layout(&data[..]).expect("layout").uncompressed_size() as usize;
    let opts = blazing_xz::Options::default();
    let mut best = [f64::MAX; 4];
    let mut buf = vec![0u8; 4 << 20];
    for _ in 0..rounds {
        let t = Instant::now();
        let n = blazing_xz::decompress(&data[..], &mut std::io::sink(), opts).expect("blazing-xz decode");
        best[0] = best[0].min(t.elapsed().as_secs_f64());
        assert_eq!(n as usize, size);

        let t = Instant::now();
        let mut rdr = xz_native::XzReader::new(&data[..]);
        let mut total = 0;
        loop {
            let n = rdr.read(&mut buf).expect("xz-native read");
            if n == 0 {
                break;
            }
            total += n;
        }
        best[1] = best[1].min(t.elapsed().as_secs_f64());
        assert_eq!(total, size);

        let t = Instant::now();
        let mut out = Vec::with_capacity(size);
        blazing_xz::decompress(&data[..], &mut out, opts).expect("blazing-xz decode");
        best[2] = best[2].min(t.elapsed().as_secs_f64());

        let t = Instant::now();
        let reference = xz_native::decompress(&data).expect("xz-native decode");
        best[3] = best[3].min(t.elapsed().as_secs_f64());
        assert!(out == reference, "outputs differ");
    }
    let mib = size as f64 / (1 << 20) as f64;
    println!("{path}\n  {mib:.0} MiB out, best of {rounds}");
    for (name, a, b) in [("streaming", best[0], best[1]), ("one-shot", best[2], best[3])] {
        println!(
            "  {name:<9} blazing-xz {:>6.1} MiB/s | xz-native {:>6.1} MiB/s | ratio {:.2}",
            mib / a,
            mib / b,
            b / a
        );
    }
}
