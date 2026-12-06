//! The packed shadow of the byte window (`src/shadow.rs`): output must equal the input of
//! `xz-native`'s encoder whether the shadow is chosen by the statistics, always (from the
//! first bytes on, with a code that then fits badly: many matches fall back to the byte
//! window) or never.
//!
//! One test function: the modes are process-wide settings.

use blazing_xz::block::{SHADOW_FALLBACKS, SHADOW_MIN_DIST, SHADOW_MODE, SHADOW_PROBE, SHADOW_SERVED, SHADOW_SWITCHES};
use blazing_xz::{decompress, Options};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::sync::atomic::Ordering;

fn ours(xz: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    decompress(xz, &mut out, Options::default()).expect("decode");
    out
}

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

/// Appends copies of earlier parts of `data`: near, far (1 MiB or more back), each followed
/// by a few fresh bytes from `alphabet`, so that literals and short reps follow far matches.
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

#[test]
fn shadow_gives_the_same_output() {
    let mut rng = StdRng::seed_from_u64(77);
    let digits = b"0123456789.-\t";
    // One byte in 150 is outside the code: fine for a shadow.
    let mut labels = numbers(&mut rng, 3 << 20, 60);
    add_matches(&mut rng, &mut labels, 80_000, digits);
    // Long enough for the window to slide and for the shadow to be reviewed.
    let mut long = numbers(&mut rng, 4 << 20, 60);
    add_matches(&mut rng, &mut long, 30_000, digits);
    while long.len() < 40 << 20 {
        let from = rng.random_range(0..long.len() - 300_000);
        long.extend_from_within(from..from + 300_000);
        long.extend_from_slice(b"\r\nQ1_x\t0.5");
        add_matches(&mut rng, &mut long, 300, digits);
    }
    // Bytes of every value with far matches: nearly every far match falls back.
    let mut wild = vec![0u8; 2 << 20];
    rng.fill(&mut wild[..]);
    let all: Vec<u8> = (0..=255).collect();
    add_matches(&mut rng, &mut wild, 30_000, &all);
    // The alphabet changes: a shadow chosen on the numbers is dropped on the letters.
    let mut shift = numbers(&mut rng, 3 << 20, 60);
    add_matches(&mut rng, &mut shift, 20_000, digits);
    shift.extend((0..(20 << 20)).map(|_| rng.random_range(b'A'..=b'z')));
    add_matches(&mut rng, &mut shift, 150_000, b"abcdefghijklmnopqrstuvwxyz");
    let corpus: Vec<(&str, Vec<u8>, Vec<u32>)> = vec![
        ("empty", Vec::new(), vec![6]),
        ("one byte", vec![b'7'], vec![6]),
        ("labels", labels, vec![6, 9]),
        ("long", long, vec![3, 9]),
        ("wild", wild, vec![6, 9]),
        ("shift", shift, vec![9]),
    ];
    SHADOW_PROBE.store(256 << 10, Ordering::Relaxed);
    for (name, data, presets) in &corpus {
        for &preset in presets {
            let xz = xz_native::compress(data, preset).expect("encode");
            for (mode, min_dist) in [(1u8, 1usize << 20), (0, 1 << 20), (2, 1 << 20), (2, 1 << 22), (2, 1 << 16)] {
                SHADOW_MODE.store(mode, Ordering::Relaxed);
                SHADOW_MIN_DIST.store(min_dist, Ordering::Relaxed);
                let before = SHADOW_SWITCHES.load(Ordering::Relaxed);
                assert!(ours(&xz) == *data, "{name} preset {preset} mode {mode}: output differs");
                let made = SHADOW_SWITCHES.load(Ordering::Relaxed) - before;
                match (mode, *name, preset) {
                    (1, _, _) => assert_eq!(made, 0, "{name}: a shadow although switched off"),
                    (0, _, p) if p < 9 => assert_eq!(made, 0, "{name}: small dictionaries get no shadow"),
                    (0, "wild", _) => assert_eq!(made, 0, "wild: a shadow on bytes of every value"),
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
    assert!(SHADOW_SERVED.load(Ordering::Relaxed) > 10_000, "served {}", SHADOW_SERVED.load(Ordering::Relaxed));
    assert!(SHADOW_FALLBACKS.load(Ordering::Relaxed) > 1_000, "fallbacks {}", SHADOW_FALLBACKS.load(Ordering::Relaxed));
    // Corrupt input must be an error or the right output, with a shadow too.
    let (_, data, _) = &corpus[2];
    let xz = xz_native::compress(data, 9).expect("encode");
    for mode in [2u8, 0] {
        SHADOW_MODE.store(mode, Ordering::Relaxed);
        for _ in 0..150 {
            let mut bad = xz.clone();
            let i = rng.random_range(0..bad.len());
            bad[i] ^= 1 << rng.random_range(0..8);
            let mut out = Vec::new();
            if decompress(&bad[..], &mut out, Options::default()).is_ok() {
                assert!(out == *data, "flipped bit at {i} decoded to different data without an error");
            }
        }
    }
    SHADOW_MODE.store(0, Ordering::Relaxed);
}
