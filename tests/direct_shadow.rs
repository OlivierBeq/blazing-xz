//! The 4-bit shadow (`src/shadow.rs`) when the destination is the window (`src/direct.rs`).
//!
//! One test function: the modes are process-wide settings.

use std::sync::atomic::Ordering;

use blazing_xz::block::{SHADOW_FALLBACKS, SHADOW_MIN_DIST, SHADOW_MODE, SHADOW_PROBE, SHADOW_SERVED, SHADOW_SWITCHES};
use blazing_xz::direct::Direct;
use blazing_xz::{decompress_slice, decompress_to_vec, Options};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

/// Rows of decimal numbers with a label, like the files the shadow is for.
fn numbers(rng: &mut StdRng, bytes: usize, label_every: usize) -> Vec<u8> {
    let mut s = Vec::with_capacity(bytes + 64);
    let mut n = 0usize;
    while s.len() < bytes {
        if n.is_multiple_of(label_every) {
            s.extend_from_slice(format!("\r\nP{:05}_WT", rng.random_range(0..99999)).as_bytes());
        }
        n += 1;
        let v: f64 = rng.random_range(-1.0..1.0);
        let digits = rng.random_range(3..9);
        s.extend_from_slice(format!("\t{v:.digits$}").as_bytes());
    }
    s
}

/// Appends copies of earlier parts of `data`, near and far, each followed by a few bytes
/// from `alphabet`.
fn add_matches(rng: &mut StdRng, data: &mut Vec<u8>, count: usize, alphabet: &[u8]) {
    for i in 0..count {
        let back = match rng.random_range(0..6) {
            0 => rng.random_range(1..40),
            1 => rng.random_range(1..4000),
            _ => rng.random_range((1 << 20).min(data.len() - 1)..data.len()),
        };
        let len = if i % 40 == 0 { rng.random_range(2..700) } else { rng.random_range(2..30) };
        let from = data.len() - back;
        for k in 0..len {
            data.push(data[from + k]);
        }
        for _ in 0..[0, 0, 1, 1, 2, 5][rng.random_range(0..6)] {
            data.push(alphabet[rng.random_range(0..alphabet.len())]);
        }
        if i % 3 == 0 {
            // One byte that the source continues with, then a different one: a short rep.
            let next = data[from + len];
            data.push(next);
            data.push(alphabet[rng.random_range(0..alphabet.len())]);
            data.push(data[from + len + 2]);
        }
    }
}

/// `xz` decoded in place: into a new vector, and into a buffer that holds other bytes.
fn in_place(xz: &[u8]) -> Vec<u8> {
    let out = decompress_to_vec(xz, Options::default()).expect("decode");
    let d = Direct::new(xz).expect("in place");
    let mut other = vec![0xEEu8; d.size()];
    d.decode(&mut other, u64::MAX, &mut |_| Ok(())).expect("decode");
    assert!(other == out, "the two destinations differ");
    out
}

#[test]
fn shadow_on_the_destination() {
    let mut rng = StdRng::seed_from_u64(78);
    let digits = b"0123456789.-\t";
    // One byte in 150 is outside the code: fine for a shadow.
    let mut labels = numbers(&mut rng, 3 << 20, 60);
    add_matches(&mut rng, &mut labels, 80_000, digits);
    // Long enough to pass the end of the shadow's ring several times.
    let mut long = numbers(&mut rng, 4 << 20, 60);
    add_matches(&mut rng, &mut long, 30_000, digits);
    while long.len() < 40 << 20 {
        let from = rng.random_range(0..long.len() - 300_000);
        long.extend_from_within(from..from + 300_000);
        long.extend_from_slice(b"\r\nQ1_x\t0.5");
        add_matches(&mut rng, &mut long, 300, digits);
    }
    // The alphabet changes: a shadow chosen on the numbers is dropped on the letters.
    let mut shift = numbers(&mut rng, 3 << 20, 60);
    add_matches(&mut rng, &mut shift, 20_000, digits);
    shift.extend((0..(20 << 20)).map(|_| rng.random_range(b'A'..=b'z')));
    add_matches(&mut rng, &mut shift, 150_000, b"abcdefghijklmnopqrstuvwxyz");
    let corpus: Vec<(&str, Vec<u8>, Vec<u32>)> = vec![("one byte", vec![b'7'], vec![6]), ("labels", labels, vec![6, 9]), ("long", long, vec![3, 9]), ("shift", shift, vec![9])];
    SHADOW_PROBE.store(256 << 10, Ordering::Relaxed);
    let served_before = SHADOW_SERVED.load(Ordering::Relaxed);
    let fallbacks_before = SHADOW_FALLBACKS.load(Ordering::Relaxed);
    for (name, data, presets) in &corpus {
        for &preset in presets {
            let xz = xz_native::compress(data, preset).expect("encode");
            for (mode, min_dist) in [(1u8, 1usize << 20), (0, 1 << 20), (2, 1 << 20), (2, 1 << 16)] {
                SHADOW_MODE.store(mode, Ordering::Relaxed);
                SHADOW_MIN_DIST.store(min_dist, Ordering::Relaxed);
                let before = SHADOW_SWITCHES.load(Ordering::Relaxed);
                assert!(in_place(&xz) == *data, "{name} preset {preset} mode {mode}: output differs");
                // Two decodes.
                let made = (SHADOW_SWITCHES.load(Ordering::Relaxed) - before) / 2;
                // What the streaming decoder does with the same file.
                let before = SHADOW_SWITCHES.load(Ordering::Relaxed);
                let mut out = Vec::new();
                decompress_slice(&xz, &mut out, Options::default()).expect("decode");
                assert!(out == *data);
                let streamed = SHADOW_SWITCHES.load(Ordering::Relaxed) - before;
                assert_eq!(made, streamed, "{name} preset {preset} mode {mode}: shadows made in place, and by the streaming decoder");
                match (mode, *name, preset) {
                    (1, _, _) => assert_eq!(made, 0, "{name}: a shadow although switched off"),
                    (0, _, p) if p < 9 => assert_eq!(made, 0, "{name}: small dictionaries get no shadow"),
                    (0, "labels" | "long" | "shift", 9) if blazing_xz::lzma::shadow::simd_available() => {
                        assert_eq!(made, 1, "{name}: expected one shadow")
                    }
                    // From the second chunk on (a chunk holds at most 2 MiB).
                    (2, _, _) if data.len() > 2 << 20 => assert_eq!(made, 1, "{name}: no shadow when forced"),
                    _ => {}
                }
            }
        }
    }
    // The shadow was read, and it handed matches back.
    let served = SHADOW_SERVED.load(Ordering::Relaxed) - served_before;
    let fallbacks = SHADOW_FALLBACKS.load(Ordering::Relaxed) - fallbacks_before;
    assert!(served > 10_000 && fallbacks > 1_000, "served {served}, fallbacks {fallbacks}");
    // Corrupt input: the same error as the streaming decoder, or the right output.
    let (_, data, _) = &corpus[1];
    let xz = xz_native::compress(data, 9).expect("encode");
    for mode in [2u8, 0] {
        SHADOW_MODE.store(mode, Ordering::Relaxed);
        for _ in 0..100 {
            let mut bad = xz.clone();
            let i = rng.random_range(0..bad.len());
            bad[i] ^= 1 << rng.random_range(0..8);
            let mut out = Vec::new();
            let want = decompress_slice(&bad, &mut out, Options::default()).map(|_| out).map_err(|e| e.to_string());
            let got = decompress_to_vec(&bad, Options::default()).map_err(|e| e.to_string());
            assert!(got == want, "flipped bit at {i}: in place {:?}, streaming {:?}", got.as_ref().map(Vec::len), want.as_ref().map(Vec::len));
            if let Ok(out) = got {
                assert!(out == *data, "flipped bit at {i} decoded to different data without an error");
            }
        }
    }
    SHADOW_MODE.store(0, Ordering::Relaxed);
    SHADOW_MIN_DIST.store(1 << 20, Ordering::Relaxed);
}
