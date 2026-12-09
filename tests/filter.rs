//! Tests of the pre-LZMA2 filters (`blazing_xz::filter`): Delta and the BCJ converters.
//!
//! Three references are used:
//! - files encoded by `xz-native` with a filter chain: this crate's own block decoder gives
//!   the LZMA2 output (the filtered form), which pushed through `FilterChain` must give the
//!   original bytes back;
//! - `xz_native::BcjKind::decode`, a one-shot converter, on arbitrary bytes (not produced by
//!   an encoder), which is where a BCJ decoder's corner cases are;
//! - the `xz` command line (real liblzma), when installed, for both of the above. Those
//!   tests print a note and pass when `xz` cannot be run.

use std::io::Write;
use std::process::{Command, Stdio};

use blazing_xz::block::BlockDecoder;
use blazing_xz::filter::FilterChain;
use blazing_xz::input::Window;
use blazing_xz::lzma::INPUT_PAD;
use blazing_xz::read_layout;
use blazing_xz::scan::ChunkWalker;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use xz_native::{BcjKind, Check, EncoderOptions, Filter, RawMethod, RawOptions};

const DELTA: u64 = 0x03;

struct Arch {
    name: &'static str,
    id: u64,
    kind: BcjKind,
    align: u32,
    /// A non-zero start offset that is aligned for the instruction set.
    start: u32,
    /// The `xz` option that selects the filter (`None` for RISC-V, which older `xz` versions lack).
    xz_flag: Option<&'static str>,
}

const ARCHS: [Arch; 8] = [
    Arch { name: "x86", id: 0x04, kind: BcjKind::X86, align: 1, start: 0x0040_1003, xz_flag: Some("--x86") },
    Arch { name: "powerpc", id: 0x05, kind: BcjKind::PowerPc, align: 4, start: 0x1000_0004, xz_flag: Some("--powerpc") },
    Arch { name: "ia64", id: 0x06, kind: BcjKind::Ia64, align: 16, start: 0x0000_4010, xz_flag: Some("--ia64") },
    Arch { name: "arm", id: 0x07, kind: BcjKind::Arm, align: 4, start: 0x0000_8004, xz_flag: Some("--arm") },
    Arch { name: "armthumb", id: 0x08, kind: BcjKind::ArmThumb, align: 2, start: 0x0000_8002, xz_flag: Some("--armthumb") },
    Arch { name: "sparc", id: 0x09, kind: BcjKind::Sparc, align: 4, start: 0xFFFF_F000, xz_flag: Some("--sparc") },
    Arch { name: "arm64", id: 0x0A, kind: BcjKind::Arm64, align: 4, start: 0x0001_0000, xz_flag: Some("--arm64") },
    Arch { name: "riscv", id: 0x0B, kind: BcjKind::RiscV, align: 2, start: 0x0001_0002, xz_flag: None },
];

fn arch(kind: BcjKind) -> &'static Arch {
    ARCHS.iter().find(|a| a.kind == kind).expect("known kind")
}

// ---------------------------------------------------------------------------------------
// Test data
// ---------------------------------------------------------------------------------------

/// Bytes that look like code of the given instruction set to its BCJ filter: random filler
/// with many convertible branch instructions at aligned positions.
fn code_like(kind: BcjKind, rng: &mut StdRng, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    rng.fill(&mut v[..]);
    let mut i = 0;
    match kind {
        BcjKind::X86 => {
            // CALL/JMP with small displacements, some back to back or overlapping.
            while i + 5 <= len {
                if rng.random_range(0..4) == 0 {
                    let disp: i32 = rng.random_range(-0x00FF_FFFF..0x00FF_FFFF);
                    v[i] = 0xE8 | rng.random_range(0..2u8);
                    v[i + 1..i + 5].copy_from_slice(&disp.to_le_bytes());
                    i += rng.random_range(1..=6);
                } else {
                    i += rng.random_range(1..=9);
                }
            }
        }
        BcjKind::PowerPc => {
            while i + 4 <= len {
                if rng.random_range(0..3) == 0 {
                    let w = 0x4800_0001 | (rng.random::<u32>() & 0x03FF_FFFC);
                    v[i..i + 4].copy_from_slice(&w.to_be_bytes());
                }
                i += 4;
            }
        }
        BcjKind::Arm => {
            while i + 4 <= len {
                if rng.random_range(0..3) == 0 {
                    v[i + 3] = 0xEB;
                }
                i += 4;
            }
        }
        BcjKind::ArmThumb => {
            while i + 4 <= len {
                if rng.random_range(0..3) == 0 {
                    v[i + 1] = 0xF0 | (v[i + 1] & 7);
                    v[i + 3] = 0xF8 | (v[i + 3] & 7);
                    i += 4;
                } else {
                    i += 2;
                }
            }
        }
        BcjKind::Sparc => {
            while i + 4 <= len {
                match rng.random_range(0..6) {
                    0 => {
                        v[i] = 0x40;
                        v[i + 1] &= 0x3F;
                    }
                    1 => {
                        v[i] = 0x7F;
                        v[i + 1] |= 0xC0;
                    }
                    _ => {}
                }
                i += 4;
            }
        }
        BcjKind::Arm64 => {
            while i + 4 <= len {
                let r: u32 = rng.random();
                let w = match rng.random_range(0..6) {
                    0 => Some(0x9400_0000 | (r & 0x03FF_FFFF)),
                    // ADRP with a small positive or negative page offset.
                    1 => Some(0x9000_0000 | (r & 0x6003_FFFF)),
                    2 => Some(0x90FC_0000 | (r & 0x6003_FFFF)),
                    _ => None,
                };
                if let Some(w) = w {
                    v[i..i + 4].copy_from_slice(&w.to_le_bytes());
                }
                i += 4;
            }
        }
        BcjKind::Ia64 => {
            const TEMPLATES: [u8; 10] = [0x10, 0x11, 0x12, 0x13, 0x16, 0x17, 0x18, 0x19, 0x1C, 0x1D];
            while i + 16 <= len {
                if rng.random_range(0..2) == 0 {
                    let mut b = u128::from_le_bytes(v[i..i + 16].try_into().unwrap());
                    b = (b & !0x1F) | TEMPLATES[rng.random_range(0..TEMPLATES.len())] as u128;
                    for slot in 0..3 {
                        let shift = 5 + 41 * slot;
                        // Opcode 5 and btype 0: br.call.
                        b &= !((0xFu128 << (shift + 37)) | (0x7u128 << (shift + 9)));
                        b |= 0x5u128 << (shift + 37);
                    }
                    v[i..i + 16].copy_from_slice(&b.to_le_bytes());
                }
                i += 16;
            }
        }
        BcjKind::RiscV => {
            while i + 8 <= len {
                let r: u32 = rng.random();
                match rng.random_range(0..8) {
                    0 => {
                        // JAL ra / JAL t0.
                        v[i] = 0xEF;
                        v[i + 1] &= 0xF2;
                        i += 4;
                    }
                    1 | 2 => {
                        // AUIPC rd, then an instruction with rs1 = rd.
                        let rd = [1u32, 5, 6, 7, 10, 28][rng.random_range(0..6usize)];
                        let auipc = 0x17 | (rd << 7) | (r & 0xFFFF_F000);
                        let second = (rng.random::<u32>() & !0x000F_8003) | 3 | (rd << 15);
                        v[i..i + 4].copy_from_slice(&auipc.to_le_bytes());
                        v[i + 4..i + 8].copy_from_slice(&second.to_le_bytes());
                        i += 8;
                    }
                    3 => {
                        // AUIPC x0 / x2: the forms the encoder has to escape.
                        let auipc = 0x17 | ((r & 2) << 7) | (r & 0xFFFF_F000);
                        v[i..i + 4].copy_from_slice(&auipc.to_le_bytes());
                        i += 4;
                    }
                    _ => i += 2 * rng.random_range(1..=3usize),
                }
            }
        }
        _ => unreachable!("unknown BCJ kind"),
    }
    v
}

/// Arbitrary bytes that are dense in whatever the filter looks at (opcode bytes, and for
/// x86 the 00/FF bytes its state machine cares about). Not the output of any encoder.
fn hostile(kind: BcjKind, rng: &mut StdRng, len: usize) -> Vec<u8> {
    if kind == BcjKind::X86 {
        return (0..len)
            .map(|_| match rng.random_range(0..8) {
                0 | 1 => 0xE8,
                2 => 0xE9,
                3 => 0x00,
                4 => 0xFF,
                _ => rng.random(),
            })
            .collect();
    }
    // Code-like data, with a quarter of the bytes replaced by noise and by bytes that the
    // filters test for.
    let mut v = code_like(kind, rng, len);
    for b in v.iter_mut() {
        match rng.random_range(0..16) {
            0 => *b = rng.random(),
            1 => *b = [0xEF, 0x17, 0x97, 0xEB, 0x40, 0x7F, 0x48, 0x4B, 0xF0, 0xF8, 0x94, 0x90, 0x10, 0x16][rng.random_range(0..14usize)],
            2 => *b = 0,
            3 => *b = 0xFF,
            _ => {}
        }
    }
    v
}

/// Real x86-64 machine code found on this machine: this test executable, and the Python
/// interpreter when it is installed.
fn real_x86() -> Vec<(String, Vec<u8>)> {
    let mut v = Vec::new();
    let candidates = [std::env::current_exe().ok(), Some("/usr/bin/python3".into())];
    for path in candidates.into_iter().flatten() {
        if let Ok(mut bytes) = std::fs::read(&path) {
            // Under 1 MiB, a file is a launcher rather than a program (macOS's
            // /usr/bin/python3 is one), with too little code to show anything.
            if bytes.len() < 1 << 20 {
                continue;
            }
            bytes.truncate(3 << 20);
            v.push((path.display().to_string(), bytes));
        }
    }
    v
}

// ---------------------------------------------------------------------------------------
// Plumbing
// ---------------------------------------------------------------------------------------

type Filters = Vec<(u64, Vec<u8>)>;
/// A filter for the `xz-native` encoder with its `(id, properties)` in a block header.
type Step = (Filter, (u64, Vec<u8>));
/// A chain for the `xz` command line: `(arch, start offset)` or `(None, delta distance)`.
type XzChain = Vec<(Option<&'static Arch>, u32)>;

fn bcj(a: &Arch, start: u32) -> Step {
    let f = Filter::bcj_with_start_offset(a.kind, start).expect("aligned start offset");
    // xz-native, like liblzma, writes no properties for a start offset of zero.
    (f, (a.id, if start == 0 { Vec::new() } else { start.to_le_bytes().to_vec() }))
}

fn delta(dist: u16) -> Step {
    (Filter::delta(dist).expect("distance"), (DELTA, vec![(dist - 1) as u8]))
}

fn encode(data: &[u8], filters: &[Filter], block_size: u64) -> Vec<u8> {
    let opts = EncoderOptions::preset(0).expect("preset").check(Check::Crc32).filters(filters.to_vec()).block_size(block_size);
    xz_native::compress_with_options(data, &opts).expect("encode")
}

/// The LZMA2 output of every block of `xz` (what the filters before LZMA2 produced when
/// encoding), with the block's filters in file order. Decoded by this crate.
fn lzma2_output(xz: &[u8]) -> Vec<(Filters, Vec<u8>)> {
    let layout = read_layout(xz).expect("layout");
    let mut win = Window::new(xz);
    let mut blocks = Vec::new();
    for block in &layout.blocks {
        let mut dec = BlockDecoder::new(block.dict_size, u64::MAX).expect("decoder");
        let mut walker = ChunkWalker::new(block.payload_off);
        let mut raw = Vec::new();
        while let Some(chunk) = walker.next(&mut win).expect("chunk") {
            let packed = chunk.header.packed as usize;
            let tail = win.len().saturating_sub(chunk.payload_off + packed as u64).min(INPUT_PAD as u64);
            let input = win.slice(chunk.payload_off, packed + tail as usize).expect("payload");
            raw.extend_from_slice(dec.decode_in_plain(&chunk.header, input).expect("LZMA2"));
        }
        blocks.push((block.pre_filters.clone(), raw));
    }
    blocks
}

/// How the stream is cut into `push` calls.
#[derive(Clone, Copy, Debug)]
enum Split {
    /// 1 byte to 1 MiB, uniformly.
    Wide,
    /// A mix of tiny (1 to 16 bytes), small (up to 4 KiB) and large (up to 1 MiB) pushes.
    Mixed,
    /// 1 to `n` bytes.
    UpTo(usize),
    /// Everything in one push.
    Whole,
}

fn run_chain(chain: &mut FilterChain, raw: &[u8], split: Split, rng: &mut StdRng) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut largest = 0usize;
    let mut emit = |b: &[u8]| {
        assert!(!b.is_empty(), "empty emit");
        largest = largest.max(b.len());
        out.extend_from_slice(b);
        Ok(())
    };
    let mut at = 0;
    while at < raw.len() {
        let n = match split {
            Split::Wide => rng.random_range(1..=1usize << 20),
            Split::Mixed => match rng.random_range(0..3) {
                0 => rng.random_range(1..=16usize),
                1 => rng.random_range(1..=4096usize),
                _ => rng.random_range(1..=1usize << 20),
            },
            Split::UpTo(n) => rng.random_range(1..=n),
            Split::Whole => raw.len(),
        }
        .min(raw.len() - at);
        chain.push(&raw[at..at + n], &mut emit).expect("push");
        at += n;
    }
    chain.finish(&mut emit).expect("finish");
    out
}

/// Runs `raw` through a new chain under several splits and checks each against `want`.
fn check_all_splits(filters: &Filters, raw: &[u8], want: &[u8], what: &str) {
    let mut rng = StdRng::seed_from_u64(0xF117E5 ^ raw.len() as u64);
    let mut splits = vec![Split::Whole, Split::Wide, Split::Wide, Split::Mixed, Split::Mixed, Split::UpTo(40), Split::UpTo(4096)];
    if raw.len() <= 20_000 {
        splits.push(Split::UpTo(1));
        splits.push(Split::UpTo(3));
    }
    for split in splits {
        let mut chain = FilterChain::new(filters).expect("chain");
        assert_eq!(chain.is_empty(), filters.is_empty());
        let got = run_chain(&mut chain, raw, split, &mut rng);
        assert_eq!(got.len(), want.len(), "{what}: length, split {split:?}");
        if let Some(i) = (0..got.len()).find(|&i| got[i] != want[i]) {
            panic!("{what}: first difference at byte {i} of {}, split {split:?}", got.len());
        }
    }
}

/// Encodes `data` with `xz-native` and the given chain, takes the LZMA2 output of the file
/// with this crate's decoder and checks that the chain gives `data` back. Returns the number
/// of bytes the encoder's filters changed.
fn roundtrip(data: &[u8], chain: &[Step], what: &str) -> usize {
    let filters: Vec<Filter> = chain.iter().map(|c| c.0).collect();
    let expected: Filters = chain.iter().map(|c| c.1.clone()).collect();
    let xz = encode(data, &filters, 0);
    let blocks = lzma2_output(&xz);
    if data.is_empty() {
        // No block at all, or one empty block.
        assert!(blocks.iter().all(|(_, raw)| raw.is_empty()), "{what}");
        check_all_splits(&expected, &[], &[], what);
        return 0;
    }
    assert_eq!(blocks.len(), 1, "{what}: one block");
    let (filters_read, raw) = &blocks[0];
    assert_eq!(filters_read, &expected, "{what}: filters in the block header");
    assert_eq!(raw.len(), data.len(), "{what}");
    check_all_splits(filters_read, raw, data, what);
    raw.iter().zip(data).filter(|(a, b)| a != b).count()
}

// ---------------------------------------------------------------------------------------
// Files encoded by xz-native
// ---------------------------------------------------------------------------------------

#[test]
fn every_bcj_filter_restores_code_like_data() {
    let mut rng = StdRng::seed_from_u64(1);
    for a in &ARCHS {
        for start in [0, a.start] {
            assert_eq!(start % a.align, 0);
            let data = code_like(a.kind, &mut rng, 700_001);
            let changed = roundtrip(&data, &[bcj(a, start)], &format!("{} start {start:#x}", a.name));
            // The data must really have been converted, or the test shows nothing.
            assert!(changed > 20_000, "{} start {start:#x}: only {changed} bytes were converted", a.name);
        }
    }
}

#[test]
fn x86_filter_restores_real_machine_code() {
    let x86 = arch(BcjKind::X86);
    let files = real_x86();
    assert!(!files.is_empty(), "the test executable can be read");
    for (name, data) in &files {
        for start in [0, x86.start] {
            let changed = roundtrip(data, &[bcj(x86, start)], &format!("{name} start {start:#x}"));
            assert!(changed > 1000, "{name}: only {changed} bytes were converted");
        }
    }
}

#[test]
fn delta_filter_restores_every_kind_of_distance() {
    let mut rng = StdRng::seed_from_u64(2);
    // Slowly varying samples, so that the delta really changes the data.
    let mut data = vec![0u8; 400_003];
    let mut x = 0u8;
    for b in data.iter_mut() {
        x = x.wrapping_add(rng.random_range(0..5));
        *b = x;
    }
    for dist in [1u16, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 31, 32, 100, 255, 256] {
        let changed = roundtrip(&data, &[delta(dist)], &format!("delta {dist}"));
        assert!(changed > 100_000, "delta {dist}");
    }
}

#[test]
fn chains_of_filters() {
    let mut rng = StdRng::seed_from_u64(3);
    let x86 = arch(BcjKind::X86);
    let arm64 = arch(BcjKind::Arm64);
    let arm = arch(BcjKind::Arm);
    let riscv = arch(BcjKind::RiscV);
    let mut code = real_x86().swap_remove(0).1;
    code.truncate(1 << 20);
    code.extend(code_like(BcjKind::X86, &mut rng, 300_000));
    let a64 = code_like(BcjKind::Arm64, &mut rng, 600_002);
    let chains: Vec<(&str, &[u8], Vec<Step>)> = vec![
        ("delta+x86", &code, vec![delta(1), bcj(x86, 0)]),
        ("x86+delta", &code, vec![bcj(x86, x86.start), delta(4)]),
        ("delta+arm64", &a64, vec![delta(4), bcj(arm64, 0)]),
        ("arm64+delta", &a64, vec![bcj(arm64, arm64.start), delta(256)]),
        ("x86+arm64", &a64, vec![bcj(x86, 0), bcj(arm64, 0)]),
        ("arm64+x86", &code, vec![bcj(arm64, 0), bcj(x86, 0)]),
        ("delta+arm+x86", &code, vec![delta(3), bcj(arm, arm.start), bcj(x86, 0)]),
        ("riscv+delta+x86", &code, vec![bcj(riscv, 0), delta(2), bcj(x86, 7)]),
        ("x86+x86+x86", &code, vec![bcj(x86, 0), bcj(x86, 0x1000), bcj(x86, 0)]),
    ];
    for (name, data, chain) in chains {
        let changed = roundtrip(data, &chain, name);
        assert!(changed > 1000, "{name}: only {changed} bytes were converted");
    }
}

#[test]
fn short_inputs_and_blocks_that_end_inside_an_instruction() {
    let mut rng = StdRng::seed_from_u64(4);
    for a in &ARCHS {
        // A stretch of code that is nothing but convertible instructions at its end, cut at
        // every length from "complete" down to 40 bytes shorter, and every length up to 40.
        let mut data = code_like(a.kind, &mut rng, 1984);
        let tail: Vec<u8> = match a.kind {
            BcjKind::X86 => [0xE8, 0x10, 0x20, 0x30, 0x00].repeat(8),
            BcjKind::PowerPc => [0x48, 0x01, 0x02, 0x01].repeat(10),
            BcjKind::Arm => [0x01, 0x02, 0x03, 0xEB].repeat(10),
            BcjKind::ArmThumb => [0x01, 0xF1, 0x02, 0xFA].repeat(10),
            BcjKind::Sparc => [0x40, 0x01, 0x02, 0x03].repeat(10),
            BcjKind::Arm64 => [0x01, 0x02, 0x03, 0x94].repeat(10),
            BcjKind::Ia64 => {
                let mut b = 0x16u128;
                for slot in 0..3 {
                    b |= ((0x5u128 << 37) | (0x1234u128 << 13)) << (5 + 41 * slot);
                }
                b.to_le_bytes().repeat(3)
            }
            BcjKind::RiscV => [0x97, 0x02, 0x01, 0x00, 0xE7, 0x80, 0x42, 0x00].repeat(5),
            _ => unreachable!(),
        };
        // The tail must itself be convertible where it stands.
        let mut probe = tail.clone();
        let converted = a.kind.encode(data.len() as u32, &mut probe);
        assert!(converted > 0 && probe != tail, "{}: the tail is not convertible", a.name);
        data.extend_from_slice(&tail);

        let mut lengths: Vec<usize> = (0..=40).collect();
        lengths.extend(data.len() - 40..=data.len());
        for len in lengths {
            for start in [0, a.start] {
                roundtrip(&data[..len], &[bcj(a, start)], &format!("{} start {start:#x} length {len}", a.name));
            }
            roundtrip(&data[..len], &[delta(3), bcj(a, 0)], &format!("delta+{} length {len}", a.name));
            roundtrip(&data[..len], &[bcj(a, 0), delta(2)], &format!("{}+delta length {len}", a.name));
        }
        // Only the tail: the data starts with an instruction and is at most a few of them.
        for len in 0..=tail.len() {
            roundtrip(&tail[..len], &[bcj(a, a.start)], &format!("{} tail length {len}", a.name));
        }
    }
    for len in [0usize, 1, 2, 3, 255, 256, 257] {
        let data: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
        for dist in [1u16, 2, 256] {
            roundtrip(&data, &[delta(dist)], &format!("delta {dist} length {len}"));
        }
    }
}

#[test]
fn filters_start_afresh_in_every_block() {
    let mut rng = StdRng::seed_from_u64(5);
    let x86 = arch(BcjKind::X86);
    let data = code_like(BcjKind::X86, &mut rng, 1_000_003);
    let (f_delta, p_delta) = delta(5);
    let (f_x86, p_x86) = bcj(x86, 0x30);
    // Blocks of an odd size, so that they end inside instructions and delta groups.
    let xz = encode(&data, &[f_delta, f_x86], 99_991);
    let blocks = lzma2_output(&xz);
    assert_eq!(blocks.len(), 11);
    let mut one_chain: Option<FilterChain> = None;
    let (mut fresh, mut reused) = (Vec::new(), Vec::new());
    for (filters, raw) in &blocks {
        assert_eq!(filters, &vec![p_delta.clone(), p_x86.clone()]);
        // A new chain per block, and one chain reused after `finish`.
        fresh.extend(run_chain(&mut FilterChain::new(filters).unwrap(), raw, Split::Mixed, &mut rng));
        let chain = one_chain.get_or_insert_with(|| FilterChain::new(filters).unwrap());
        reused.extend(run_chain(chain, raw, Split::UpTo(5000), &mut rng));
    }
    assert!(fresh == data, "new chain per block");
    assert!(reused == data, "chain reused after finish");
}

// ---------------------------------------------------------------------------------------
// Arbitrary bytes against xz-native's one-shot converters
// ---------------------------------------------------------------------------------------

fn undelta(buf: &mut [u8], dist: usize) {
    for i in dist..buf.len() {
        buf[i] = buf[i].wrapping_add(buf[i - dist]);
    }
}

#[test]
fn decoding_arbitrary_bytes_matches_xz_native_converters() {
    let mut rng = StdRng::seed_from_u64(6);
    for a in &ARCHS {
        for round in 0..6 {
            let len = [0usize, 1, 4, 5, 15, 16, 17, 33][rng.random_range(0..8usize)] + if round < 2 { 0 } else { rng.random_range(0..300_000) };
            let data = if round % 2 == 0 { hostile(a.kind, &mut rng, len) } else { code_like(a.kind, &mut rng, len) };
            for start in [0, a.start, 0u32.wrapping_sub(a.align * 16)] {
                let props = if start == 0 { Vec::new() } else { start.to_le_bytes().to_vec() };
                let mut want = data.clone();
                // Converts all but an undecidable tail, which stays as it is.
                a.kind.decode(start, &mut want);
                check_all_splits(&vec![(a.id, props.clone())], &data, &want, &format!("{} start {start:#x} length {len}", a.name));

                // With a delta filter on either side. File order is the reverse of the
                // decoding order.
                let mut want = data.clone();
                a.kind.decode(start, &mut want);
                undelta(&mut want, 2);
                check_all_splits(&vec![(DELTA, vec![1]), (a.id, props.clone())], &data, &want, &format!("delta+{} length {len}", a.name));
                let mut want = data.clone();
                undelta(&mut want, 7);
                a.kind.decode(start, &mut want);
                check_all_splits(&vec![(a.id, props.clone()), (DELTA, vec![6])], &data, &want, &format!("{}+delta length {len}", a.name));
            }
        }
    }
}

#[test]
fn x86_state_survives_any_split() {
    // Dense in E8/E9/00/FF, cut into pushes of one to nine bytes: every push ends within a
    // few bytes of a candidate, so the filter's memory of skipped candidates is always live.
    let mut rng = StdRng::seed_from_u64(7);
    for seed in 0..40u32 {
        let data = hostile(BcjKind::X86, &mut rng, 30_000 + seed as usize);
        let start = seed.wrapping_mul(0x0123_4567);
        let mut want = data.clone();
        BcjKind::X86.decode(start, &mut want);
        let filters = vec![(0x04u64, start.to_le_bytes().to_vec())];
        for split in [Split::UpTo(1), Split::UpTo(2), Split::UpTo(9), Split::UpTo(70_000)] {
            let got = run_chain(&mut FilterChain::new(&filters).unwrap(), &data, split, &mut rng);
            assert!(got == want, "seed {seed} split {split:?}");
        }
    }
}

#[test]
fn two_bcj_filters_pass_the_held_tail_on() {
    // The first decoding stage releases its last bytes unconverted at the end of the block;
    // the second stage must still see them as input, as in liblzma.
    let mut rng = StdRng::seed_from_u64(8);
    for (first, second) in [(BcjKind::Arm64, BcjKind::X86), (BcjKind::X86, BcjKind::Arm), (BcjKind::Ia64, BcjKind::X86), (BcjKind::RiscV, BcjKind::ArmThumb), (BcjKind::X86, BcjKind::X86)] {
        for len in (0..64).chain([1000, 1001, 1002, 1003, 70_001]) {
            let mut data = hostile(first, &mut rng, len);
            // End on convertible x86 calls, so that the tail matters to an x86 stage.
            if len >= 16 {
                data[len - 10..len - 5].copy_from_slice(&[0xE8, 0x44, 0x33, 0x22, 0x00]);
                data[len - 5..].copy_from_slice(&[0xE8, 0x04, 0x03, 0x02, 0xFF]);
            }
            let mut want = data.clone();
            first.decode(0, &mut want);
            second.decode(0, &mut want);
            // File order: the filter decoded second comes first.
            let filters = vec![(arch(second).id, Vec::new()), (arch(first).id, Vec::new())];
            check_all_splits(&filters, &data, &want, &format!("{first:?} then {second:?}, length {len}"));
        }
    }
}

// ---------------------------------------------------------------------------------------
// The xz command line (liblzma itself)
// ---------------------------------------------------------------------------------------

/// Runs `xz` with `args` on `input` and returns its output, or `None` if it cannot be run.
fn xz(args: &[String], input: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new("xz").args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let mut stdin = child.stdin.take().expect("stdin");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().expect("xz output");
    writer.join().expect("writer");
    assert!(out.status.success(), "xz {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    Some(out.stdout)
}

fn xz_missing() -> bool {
    if xz(&["--version".to_string()], &[]).is_none() {
        eprintln!("note: the xz command is not available; liblzma cross-check skipped");
        return true;
    }
    false
}

/// The `xz` options and the block-header form of a chain given as `(arch or None for delta,
/// start offset or delta distance)`.
fn xz_chain(chain: &[(Option<&Arch>, u32)]) -> (Vec<String>, Filters) {
    let mut args = Vec::new();
    let mut filters = Vec::new();
    for &(a, n) in chain {
        match a {
            Some(a) => {
                let flag = a.xz_flag.expect("filter known to xz");
                args.push(if n == 0 { flag.to_string() } else { format!("{flag}=start={n}") });
                filters.push((a.id, if n == 0 { Vec::new() } else { n.to_le_bytes().to_vec() }));
            }
            None => {
                args.push(format!("--delta=dist={n}"));
                filters.push((DELTA, vec![(n - 1) as u8]));
            }
        }
    }
    (args, filters)
}

#[test]
fn files_encoded_by_xz_are_restored() {
    if xz_missing() {
        return;
    }
    let mut rng = StdRng::seed_from_u64(9);
    let x86 = arch(BcjKind::X86);
    let arm64 = arch(BcjKind::Arm64);
    let real = real_x86().swap_remove(0).1;
    let mut cases: Vec<(XzChain, Vec<u8>)> = Vec::new();
    for a in ARCHS.iter().filter(|a| a.xz_flag.is_some()) {
        for start in [0, a.start] {
            cases.push((vec![(Some(a), start)], code_like(a.kind, &mut rng, 300_007)));
            cases.push((vec![(Some(a), start)], code_like(a.kind, &mut rng, 37)));
        }
    }
    cases.push((vec![(Some(x86), 0)], real.clone()));
    cases.push((vec![(None, 1), (Some(x86), 0)], real.clone()));
    cases.push((vec![(Some(x86), x86.start), (None, 4)], real.clone()));
    cases.push((vec![(None, 4), (Some(arm64), 0)], code_like(BcjKind::Arm64, &mut rng, 300_002)));
    cases.push((vec![(None, 256)], real[..200_000].to_vec()));
    for (chain, data) in &cases {
        let (mut args, filters) = xz_chain(chain);
        args.extend(["--lzma2=preset=0".to_string(), "-T1".to_string(), "-c".to_string()]);
        let packed = xz(&args, data).expect("xz");
        let blocks = lzma2_output(&packed);
        assert_eq!(blocks.len(), 1, "{args:?}");
        assert_eq!(blocks[0].0, filters, "{args:?}: filters in the block header");
        assert!(data.len() < 100 || blocks[0].1 != *data, "{args:?}: nothing was converted");
        check_all_splits(&filters, &blocks[0].1, data, &format!("xz {args:?}"));
    }
}

#[test]
fn decoding_arbitrary_bytes_matches_liblzma() {
    if xz_missing() {
        return;
    }
    let mut rng = StdRng::seed_from_u64(10);
    let x86 = arch(BcjKind::X86);
    let arm64 = arch(BcjKind::Arm64);
    let ia64 = arch(BcjKind::Ia64);
    let thumb = arch(BcjKind::ArmThumb);
    let mut chains: Vec<(XzChain, BcjKind)> = Vec::new();
    for a in ARCHS.iter().filter(|a| a.xz_flag.is_some()) {
        chains.push((vec![(Some(a), 0)], a.kind));
        chains.push((vec![(Some(a), a.start)], a.kind));
        chains.push((vec![(Some(a), 0u32.wrapping_sub(a.align * 16))], a.kind));
    }
    chains.push((vec![(None, 1), (Some(x86), 0)], BcjKind::X86));
    chains.push((vec![(Some(x86), 5), (None, 3)], BcjKind::X86));
    chains.push((vec![(None, 4), (Some(arm64), 0)], BcjKind::Arm64));
    chains.push((vec![(Some(x86), 0), (Some(arm64), 0)], BcjKind::Arm64));
    chains.push((vec![(Some(arm64), 0), (Some(x86), 0), (None, 2)], BcjKind::X86));
    chains.push((vec![(Some(thumb), 2), (Some(ia64), 16), (Some(x86), 1)], BcjKind::X86));
    chains.push((vec![(None, 1)], BcjKind::X86));
    chains.push((vec![(None, 255), (None, 2)], BcjKind::X86));
    // A raw LZMA2 stream carries no filters: `xz --format=raw -d` applies whichever it is
    // told to, which makes liblzma decode bytes that no BCJ encoder produced.
    let raw_opts = RawOptions::preset(RawMethod::Lzma2, 0).expect("preset");
    for (chain, kind) in &chains {
        for len in [0usize, 3, 4, 5, 6, 17, 31, 32, 33, 150_000 + rng.random_range(0..64usize)] {
            let data = hostile(*kind, &mut rng, len);
            let stream = xz_native::compress_raw(&data, &raw_opts).expect("raw LZMA2");
            let (mut args, filters) = xz_chain(chain);
            args.splice(0..0, ["--format=raw".to_string(), "-dc".to_string()]);
            args.push("--lzma2=dict=1MiB".to_string());
            let want = xz(&args, &stream).expect("xz");
            assert_eq!(want.len(), data.len(), "{args:?}");
            assert!(len < 1000 || want != data, "{args:?}: liblzma converted nothing");
            check_all_splits(&filters, &data, &want, &format!("xz {args:?} length {len}"));
        }
    }
}

// ---------------------------------------------------------------------------------------
// FilterChain::new
// ---------------------------------------------------------------------------------------

#[test]
fn new_rejects_unknown_ids_and_bad_properties() {
    use blazing_xz::Error;
    let new = |id: u64, props: &[u8]| FilterChain::new(&[(id, props.to_vec())]);

    assert!(FilterChain::new(&[]).expect("no filters").is_empty());
    for id in [0u64, 1, 2, 0x0C, 0x20, 0x21, 0x22, 0x0400, u64::MAX >> 1] {
        assert!(matches!(new(id, &[]), Err(Error::Unsupported(_))), "id {id:#x}");
        assert!(matches!(new(id, &[0, 0, 0, 0]), Err(Error::Unsupported(_))), "id {id:#x}");
    }
    // An unknown id anywhere in the chain.
    assert!(matches!(FilterChain::new(&[(0x04, vec![]), (0x0C, vec![])]), Err(Error::Unsupported(_))));
    assert!(matches!(FilterChain::new(&[(0x0C, vec![]), (0x03, vec![0])]), Err(Error::Unsupported(_))));

    // Delta: exactly one byte, any value.
    for d in 0..=255u8 {
        assert!(!new(DELTA, &[d]).expect("delta").is_empty());
    }
    for props in [&[][..], &[0, 0], &[1, 2, 3, 4]] {
        assert!(matches!(new(DELTA, props), Err(Error::Corrupt(_))), "delta {props:?}");
    }

    // BCJ: no properties, or a four-byte start offset that is a multiple of the alignment.
    for a in &ARCHS {
        assert!(new(a.id, &[]).is_ok(), "{}", a.name);
        for len in [1usize, 2, 3, 5, 8] {
            assert!(matches!(new(a.id, &vec![0; len]), Err(Error::Corrupt(_))), "{} with {len} property bytes", a.name);
        }
        for start in [0u32, 1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 0x1000, 0x1001, 0x8000_0000, 0xFFFF_FFF0, 0xFFFF_FFFE, 0xFFFF_FFFF, a.start] {
            let r = new(a.id, &start.to_le_bytes());
            if start % a.align == 0 {
                assert!(r.is_ok(), "{} start {start:#x}", a.name);
                // The same answer as xz-native (liblzma's rule).
                assert!(Filter::bcj_with_start_offset(a.kind, start).is_ok());
            } else {
                assert!(matches!(r, Err(Error::Corrupt(_))), "{} start {start:#x}", a.name);
                assert!(Filter::bcj_with_start_offset(a.kind, start).is_err());
            }
        }
    }
    // A bad filter after a good one.
    assert!(matches!(FilterChain::new(&[(DELTA, vec![0]), (0x07, vec![2, 0, 0, 0])]), Err(Error::Corrupt(_))));
}

#[test]
fn start_offset_is_the_address_of_the_first_byte() {
    // An x86 CALL stored as the absolute target 0x1000, at offset 0x100 of the file.
    let filtered = [0xE8, 0x00, 0x10, 0x00, 0x00, 0x90, 0x90, 0x90, 0x90, 0x90];
    let mut rng = StdRng::seed_from_u64(11);
    let run = |start: u32, rng: &mut StdRng| run_chain(&mut FilterChain::new(&[(0x04, start.to_le_bytes().to_vec())]).unwrap(), &filtered, Split::UpTo(3), rng);
    assert_eq!(run(0x100, &mut rng), [0xE8, 0xFB, 0x0E, 0x00, 0x00, 0x90, 0x90, 0x90, 0x90, 0x90]);
    assert_eq!(run(0, &mut rng), [0xE8, 0xFB, 0x0F, 0x00, 0x00, 0x90, 0x90, 0x90, 0x90, 0x90]);
    // An empty chain passes everything through.
    let mut chain = FilterChain::new(&[]).unwrap();
    assert_eq!(run_chain(&mut chain, &filtered, Split::UpTo(4), &mut rng), filtered);
}
