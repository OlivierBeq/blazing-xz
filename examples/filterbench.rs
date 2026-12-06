//! Speed of each pre-LZMA2 filter decoder over 256 MiB, fed in 1 MiB pushes.
//! `cargo run --release --example filterbench [code-file]`

use std::hint::black_box;
use std::time::Instant;

use blazing_xz::filter::FilterChain;
use xz_native::BcjKind;

const SIZE: usize = 256 << 20;

fn xorshift(n: usize, mut x: u64) -> Vec<u8> {
    let mut v = vec![0u8; n];
    for c in v.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = x.to_le_bytes();
        c.copy_from_slice(&b[..c.len()]);
    }
    v
}

/// Code-like data: mostly non-branch words, one call in `every` instructions.
fn synthetic(kind: BcjKind, every: u64) -> Vec<u8> {
    let mut v = xorshift(SIZE, 0x1234_5678_9ABC_DEF1);
    let mut x = 88172645463325252u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let step = if kind == BcjKind::Ia64 { 16 } else { 4 };
    for i in (0..SIZE - 16).step_by(step) {
        let r = next();
        let call = r % every == 0;
        let r32 = (r >> 32) as u32;
        match kind {
            BcjKind::PowerPc => {
                let w = if call { 0x4800_0001 | (r32 & 0x00FF_FFFC) } else { 0x7C00_0000 | (r32 & 0x03FF_FFFF) };
                v[i..i + 4].copy_from_slice(&w.to_be_bytes());
            }
            BcjKind::Arm => v[i + 3] = if call { 0xEB } else { 0xE5 },
            BcjKind::ArmThumb => {
                if call {
                    v[i + 1] = 0xF0 | (v[i + 1] & 7);
                    v[i + 3] = 0xF8 | (v[i + 3] & 7);
                } else {
                    v[i + 1] &= 0x7F;
                    v[i + 3] &= 0x7F;
                }
            }
            BcjKind::Sparc => {
                let w = if call { 0x4000_0000 | (r32 & 0x003F_FFFF) } else { 0x8000_0000 | (r32 >> 1) };
                v[i..i + 4].copy_from_slice(&w.to_be_bytes());
            }
            BcjKind::Arm64 => {
                let w = match (call, r32 & 1) {
                    (true, 0) => 0x9400_0000 | (r32 & 0x00FF_FFFF),
                    (true, _) => 0x9000_0000 | (r32 & 0x6003_FFFF),
                    _ => 0xF900_0000 | (r32 & 0x00FF_FFFF),
                };
                v[i..i + 4].copy_from_slice(&w.to_le_bytes());
            }
            BcjKind::Ia64 => {
                let mut b = u128::from_le_bytes(v[i..i + 16].try_into().unwrap());
                b = (b & !0x1F) | if call { 0x10 } else { 0x08 };
                if call {
                    let s = 5 + 41 * 2;
                    b &= !((0xFu128 << (s + 37)) | (0x7u128 << (s + 9)));
                    b |= 0x5u128 << (s + 37);
                }
                v[i..i + 16].copy_from_slice(&b.to_le_bytes());
            }
            BcjKind::RiscV => {
                if call {
                    let auipc = 0x17 | (1 << 7) | (r32 & 0x00FF_F000);
                    let jalr = 0x67 | (1 << 7) | (1 << 15) | (r32 & 0xFFF0_0000);
                    v[i..i + 4].copy_from_slice(&auipc.to_le_bytes());
                    v[i + 4..i + 8].copy_from_slice(&jalr.to_le_bytes());
                } else if v[i] == 0xEF || v[i] & 0x7F == 0x17 {
                    v[i] = 0x13;
                }
                if v[i + 2] == 0xEF || v[i + 2] & 0x7F == 0x17 {
                    v[i + 2] = 0x13;
                }
            }
            _ => {}
        }
    }
    v
}

fn bench(name: &str, data_name: &str, filters: &[(u64, Vec<u8>)], data: &[u8]) {
    let mut best = f64::MAX;
    let mut total = 0u64;
    for _ in 0..5 {
        let mut chain = FilterChain::new(filters).unwrap();
        total = 0;
        let mut sum = 0u64;
        let mut emit = |b: &[u8]| {
            total += b.len() as u64;
            sum += b[0] as u64 + b[b.len() - 1] as u64;
            Ok(())
        };
        let t = Instant::now();
        for piece in data.chunks(1 << 20) {
            chain.push(black_box(piece), &mut emit).unwrap();
        }
        chain.finish(&mut emit).unwrap();
        best = best.min(t.elapsed().as_secs_f64());
        black_box(sum);
    }
    assert_eq!(total, data.len() as u64);
    println!("{name:<16} {data_name:<10} {:8.0} MiB/s", data.len() as f64 / best / (1 << 20) as f64);
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "/usr/bin/python3".into());
    let random = xorshift(SIZE, 0x9E37_79B9_7F4A_7C15);

    // Baseline: what the copy into the work buffer alone costs.
    let mut sink = vec![0u8; 1 << 16];
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        for piece in random.chunks(1 << 16) {
            sink[..piece.len()].copy_from_slice(black_box(piece));
            black_box(&sink);
        }
        best = best.min(t.elapsed().as_secs_f64());
    }
    println!("{:<16} {:<10} {:8.0} MiB/s", "(copy only)", "", SIZE as f64 / best / (1 << 20) as f64);

    for dist in [1u16, 2, 3, 4, 8, 16, 256] {
        let f = vec![(0x03u64, vec![(dist - 1) as u8])];
        bench(&format!("delta {dist}"), "random", &f, &random);
    }
    // Delta-encoded samples: 16-bit stereo-like slowly varying data.
    let mut pcm = vec![0u8; SIZE];
    for (i, b) in pcm.iter_mut().enumerate() {
        *b = if i % 2 == 0 { random[i] & 0x1F } else { (random[i] >> 7).wrapping_sub(random[i] & 1) };
    }
    for dist in [1u16, 2, 4] {
        bench(&format!("delta {dist}"), "realistic", &[(0x03u64, vec![(dist - 1) as u8])], &pcm);
    }

    // Real x86-64 code, tiled to 256 MiB and BCJ-encoded as a file would hold it.
    let code = std::fs::read(&path).expect("code file");
    let mut x86: Vec<u8> = code.iter().copied().cycle().take(SIZE).collect();
    BcjKind::X86.encode(0, &mut x86);
    bench("x86", "random", &[(0x04, vec![])], &random);
    bench("x86", "realistic", &[(0x04, vec![])], &x86);
    bench("delta 1 + x86", "realistic", &[(0x03, vec![0]), (0x04, vec![])], &x86);

    for (name, id, kind, every) in [
        ("powerpc", 0x05u64, BcjKind::PowerPc, 16u64),
        ("ia64", 0x06, BcjKind::Ia64, 6),
        ("arm", 0x07, BcjKind::Arm, 16),
        ("armthumb", 0x08, BcjKind::ArmThumb, 16),
        ("sparc", 0x09, BcjKind::Sparc, 16),
        ("arm64", 0x0A, BcjKind::Arm64, 12),
        ("riscv", 0x0B, BcjKind::RiscV, 12),
    ] {
        bench(name, "random", &[(id, vec![])], &random);
        let mut data = synthetic(kind, every);
        kind.encode(0, &mut data);
        bench(name, "realistic", &[(id, vec![])], &data);
    }
}
