//! Differential tests: output must equal `xz-native`'s for files it encoded.

use blazing_xz::{decompress, Options};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

fn ours(xz: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    decompress(xz, &mut out, Options::default()).expect("decode");
    // The same through the two other input paths: in place, and read ahead on a thread in
    // small blocks so that chunks straddle them.
    let mut in_place = Vec::new();
    blazing_xz::decompress_slice(xz, &mut in_place, Options::default()).expect("decode in place");
    assert!(in_place == out, "in-place output differs");
    let mut threaded = Vec::new();
    let mut src = blazing_xz::pipe::ThreadSrc::new(std::io::Cursor::new(xz.to_vec()), 1 << 17, 2);
    blazing_xz::pipe::decompress_src(&mut src, u64::MAX, &mut |b| {
        threaded.extend_from_slice(b);
        Ok(())
    })
    .expect("decode from reader thread");
    assert!(threaded == out, "reader-thread output differs");
    out
}

fn float_csv(rng: &mut StdRng, rows: usize, cols: usize) -> Vec<u8> {
    let mut base: Vec<f64> = (0..cols).map(|_| rng.random_range(-100.0..100.0)).collect();
    let mut s = String::new();
    for r in 0..rows {
        s.push_str(&format!("s{}", r % 50));
        for v in base.iter_mut() {
            *v += rng.random_range(-0.5..0.5);
            s.push_str(&format!(",{v:.4}"));
        }
        s.push('\n');
    }
    s.into_bytes()
}

fn corpus() -> Vec<(&'static str, Vec<u8>)> {
    let mut rng = StdRng::seed_from_u64(7);
    let mut random = vec![0u8; 300_000];
    rng.fill(&mut random[..]);
    let text: Vec<u8> = (0..400_000).map(|i| b"the quick brown fox jumps "[(i * 7 + i / 13) % 26]).collect();
    let mut mixed = float_csv(&mut rng, 500, 40);
    mixed.extend_from_slice(&random);
    mixed.extend_from_slice(&text);
    vec![
        ("empty", Vec::new()),
        ("one byte", vec![b'x']),
        ("zeros", vec![0u8; 5_000_000]),
        ("text", text),
        ("random", random),
        ("float csv", float_csv(&mut rng, 6000, 60)),
        ("mixed", mixed),
    ]
}

#[test]
fn matches_xz_native_across_presets() {
    for (name, data) in corpus() {
        for preset in [0, 1, 3, 6, 9] {
            let xz = xz_native::compress(&data, preset).expect("encode");
            assert_eq!(xz_native::decompress(&xz).expect("oracle"), data, "{name} preset {preset}: oracle");
            assert!(ours(&xz) == data, "{name} preset {preset}: output differs");
        }
    }
}

#[test]
fn concatenated_streams_with_padding() {
    let a = xz_native::compress(b"first stream ", 6).unwrap();
    let b = xz_native::compress(&vec![b'z'; 100_000], 1).unwrap();
    let mut xz = a.clone();
    xz.extend_from_slice(&[0; 8]);
    xz.extend_from_slice(&b);
    xz.extend_from_slice(&[0; 4]);
    let mut want = b"first stream ".to_vec();
    want.extend_from_slice(&vec![b'z'; 100_000]);
    assert_eq!(ours(&xz), want);
}
