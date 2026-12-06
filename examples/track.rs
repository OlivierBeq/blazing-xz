//! Times the decoder on the first MAX_MIB of output of one file and prints the best time of
//! ROUNDS in seconds, for tracking the effect of single changes. `--ref` times
//! `xz_native::XzReader` (4 MiB buffer) instead.
//!
//! Usage: cargo run --release --example track -- FILE.xz MAX_MIB ROUNDS [--ref]

use std::io::{Read, Write};
use std::time::Instant;

struct Limit {
    left: usize,
}
impl Write for Limit {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Err(std::io::Error::other("limit"));
        }
        self.left = self.left.saturating_sub(b.len());
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let limit = a[2].parse::<usize>().unwrap() << 20;
    let rounds: usize = a[3].parse().unwrap();
    let reference = a.get(4).is_some_and(|s| s == "--ref");
    let data = std::fs::read(&a[1]).expect("read input");
    let mut best = f64::MAX;
    let mut buf = vec![0u8; 4 << 20];
    for _ in 0..rounds {
        let t = Instant::now();
        if reference {
            let mut rdr = xz_native::XzReader::new(&data[..]);
            let mut total = 0;
            while total < limit {
                let n = rdr.read(&mut buf).expect("xz-native read");
                if n == 0 {
                    break;
                }
                total += n;
            }
        } else {
            let mut sink = Limit { left: limit };
            match blazing_xz::decompress_slice(&data[..], &mut sink, blazing_xz::Options::default()) {
                Ok(_) | Err(blazing_xz::Error::Io(_)) => {}
                Err(e) => panic!("decode failed: {e}"),
            }
        }
        best = best.min(t.elapsed().as_secs_f64());
    }
    println!("{best:.4}");
}
