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

#[test]
fn corruption_is_an_error_never_wrong_output() {
    let mut rng = StdRng::seed_from_u64(11);
    let data = float_csv(&mut rng, 800, 30);
    let xz = xz_native::compress(&data, 6).unwrap();
    for _ in 0..300 {
        let mut bad = xz.clone();
        let i = rng.random_range(0..bad.len());
        bad[i] ^= 1 << rng.random_range(0..8);
        let mut out = Vec::new();
        if decompress(&bad[..], &mut out, Options::default()).is_ok() {
            assert!(out == data, "flipped bit at {i} decoded to different data without an error");
        }
    }
    for cut in [0, 5, 12, 40, xz.len() / 2, xz.len() - 1] {
        let mut out = Vec::new();
        assert!(decompress(&xz[..cut], &mut out, Options::default()).is_err(), "truncated at {cut}");
    }
}

/// Output several times the size of the window, with matches reaching back to the far end of
/// an 8 MiB dictionary: the window slides several times (on Linux by moving its pages, see
/// `src/winbuf.rs`), and what a match reads after a slide must be what was written before it.
#[test]
fn window_slides_keep_the_history() {
    let mut rng = StdRng::seed_from_u64(41);
    let mut data = vec![0u8; 2 << 20];
    rng.fill(&mut data[..]);
    while data.len() < 44 << 20 {
        let reach = data.len().min(8 << 20);
        let back = if rng.random_range(0..4) == 0 { reach - rng.random_range(0..4096.min(reach - 1)) } else { rng.random_range(1..=reach) };
        let len = rng.random_range(8..400);
        let from = data.len() - back;
        for k in 0..len {
            data.push(data[from + k]);
        }
        for _ in 0..rng.random_range(0..3) {
            data.push(rng.random());
        }
    }
    let xz = xz_native::compress(&data, 6).expect("encode");
    // Both kinds of slide (the mode is global: other tests running meanwhile get either kind,
    // and both are correct).
    for mode in [0, 2, 1] {
        blazing_xz::block::WIN_MODE.store(mode, std::sync::atomic::Ordering::Relaxed);
        assert!(ours(&xz) == data, "window mode {mode}: output differs");
    }
}

/// Matches reaching more than 1 MiB back are copied late (see `DEFER_MIN_DIST` in
/// `src/lzma.rs`): followed by literals, by near and far matches, by reps, and at chunk ends.
#[test]
fn far_matches_followed_by_every_kind_of_symbol() {
    let mut rng = StdRng::seed_from_u64(23);
    let mut data = vec![0u8; 3 << 20];
    rng.fill(&mut data[..]);
    for i in 0..60_000 {
        let far = rng.random_range(0..3) != 0;
        let back = if far { rng.random_range(1 << 20..data.len()) } else { rng.random_range(1..4000) };
        let len = if i % 50 == 0 { rng.random_range(2..600) } else { rng.random_range(2..24) };
        let from = data.len() - back;
        for k in 0..len {
            data.push(data[from + k]);
        }
        for _ in 0..[0, 0, 1, 1, 2, 5][rng.random_range(0..6)] {
            data.push(rng.random());
        }
    }
    for preset in [6, 9] {
        let xz = xz_native::compress(&data, preset).expect("encode");
        assert!(ours(&xz) == data, "preset {preset}: output differs");
        // Corrupt data must still be an error or the right output, with copies pending.
        for _ in 0..40 {
            let mut bad = xz.clone();
            let i = rng.random_range(bad.len() / 2..bad.len());
            bad[i] ^= 1 << rng.random_range(0..8);
            let mut out = Vec::new();
            if decompress(&bad[..], &mut out, Options::default()).is_ok() {
                assert!(out == data, "flipped bit at {i} decoded to different data without an error");
            }
        }
    }
}

/// A table that compresses more than 50:1: its check is computed in pieces (`PIECE` in
/// `src/block.rs`) and matches from over 1 MiB back are pending when a piece ends.
#[test]
fn large_chunks_of_long_matches_and_runs() {
    let mut rng = StdRng::seed_from_u64(5);
    let mut rows: Vec<Vec<u8>> = Vec::new();
    let mut data = Vec::new();
    while data.len() < 12 << 20 {
        let mut row = Vec::new();
        if !rows.is_empty() && rng.random_range(0..4) != 0 {
            // An earlier row, near or far, with a few bytes changed.
            row = rows[rng.random_range(0..rows.len())].clone();
            for _ in 0..rng.random_range(0..3) {
                let i = rng.random_range(0..row.len() - 1);
                row[i] = b'0' + rng.random_range(0..10);
            }
        } else {
            for _ in 0..rng.random_range(20..60) {
                if rng.random_range(0..3) == 0 {
                    // A run of one short field: a match that overlaps its own output.
                    let field = [b"0\t".as_slice(), b"1.5\t", b"NA\t", b"\t"][rng.random_range(0..4)];
                    for _ in 0..rng.random_range(10..400) {
                        row.extend_from_slice(field);
                    }
                } else {
                    row.extend_from_slice(format!("{}\t", rng.random_range(0..1_000_000u32)).as_bytes());
                }
            }
            row.push(b'\n');
        }
        data.extend_from_slice(&row);
        if rows.len() < 4000 {
            rows.push(row);
        }
    }
    let xz = xz_native::compress(&data, 6).expect("encode");
    assert!(xz.len() * 50 < data.len(), "the test data must compress more than 50:1");
    assert!(ours(&xz) == data, "output differs");

    // Every change must still be caught, in the last bytes of the file and anywhere else.
    let decode = |bad: &[u8]| {
        let mut out = Vec::new();
        decompress(bad, &mut out, Options::default()).map(|_| out)
    };
    for i in xz.len() - 40..xz.len() {
        let mut bad = xz.clone();
        bad[i] ^= 1 << (i % 8);
        assert!(decode(&bad).is_err(), "flipped bit in byte {i} of {} not noticed", xz.len());
    }
    for _ in 0..60 {
        let mut bad = xz.clone();
        let i = rng.random_range(0..bad.len());
        bad[i] ^= 1 << rng.random_range(0..8);
        if let Ok(out) = decode(&bad) {
            assert!(out == data, "flipped bit at {i} decoded to different data without an error");
        }
    }
}
