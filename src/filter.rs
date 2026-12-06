//! The filters that may precede LZMA2 in an `.xz` block: Delta and the branch/call/jump (BCJ)
//! converters for x86, PowerPC, IA-64, ARM, ARM-Thumb, SPARC, ARM64 and RISC-V.
//!
//! Only decoding is implemented. The converters follow liblzma (`delta/delta_decoder.c`,
//! `simple/*.c`) byte for byte: a BCJ filter turns the absolute branch targets the encoder
//! stored back into relative ones, using the position of the instruction in the block
//! (plus the start offset from the filter properties) as the program counter.
//!
//! A BCJ filter cannot decide the last few bytes it has seen until more arrive (an instruction
//! may continue), so [`FilterChain::push`] holds back a short tail per filter and
//! [`FilterChain::finish`] releases it unconverted, as liblzma does at the end of a block.

use std::io;

use crate::error::{Error, Result};

const ID_DELTA: u64 = 0x03;
const ID_X86: u64 = 0x04;
const ID_POWERPC: u64 = 0x05;
const ID_IA64: u64 = 0x06;
const ID_ARM: u64 = 0x07;
const ID_ARMTHUMB: u64 = 0x08;
const ID_SPARC: u64 = 0x09;
const ID_ARM64: u64 = 0x0A;
const ID_RISCV: u64 = 0x0B;

/// Bytes filtered per pass over the chain: small enough to stay in the L2 cache between the
/// copy in, the filters and the consumer, large enough that the per-pass overhead vanishes.
const PIECE: usize = 1 << 16;

/// Most bytes one BCJ filter leaves undecided (IA-64: a 16-byte bundle less one byte).
const MAX_HELD: usize = 15;

#[derive(Clone)]
enum Kind {
    /// `hist` holds the last `dist` output bytes, oldest first.
    Delta { dist: usize, hist: Box<[u8; 256]> },
    /// `prev_mask` and `prev_pos` as in liblzma's `x86.c`.
    X86 { prev_mask: u32, prev_pos: u32 },
    PowerPc,
    Ia64,
    Arm,
    ArmThumb,
    Sparc,
    Arm64,
    RiscV,
}

#[derive(Clone)]
struct Stage {
    kind: Kind,
    /// Start offset from the filter properties.
    start: u32,
    /// liblzma's `now_pos`: start offset plus the bytes converted so far, modulo 2^32.
    pos: u32,
    /// Bytes this stage has received but not converted yet.
    held: usize,
}

impl Stage {
    fn reset(&mut self) {
        self.pos = self.start;
        self.held = 0;
        match &mut self.kind {
            Kind::Delta { hist, .. } => hist.fill(0),
            Kind::X86 { prev_mask, prev_pos } => {
                *prev_mask = 0;
                *prev_pos = 0u32.wrapping_sub(5);
            }
            _ => {}
        }
    }

    /// Converts a prefix of `buf` in place and returns its length.
    fn run(&mut self, buf: &mut [u8]) -> usize {
        let pos = self.pos;
        let n = match &mut self.kind {
            Kind::Delta { dist, hist } => delta(buf, *dist, hist),
            Kind::X86 { prev_mask, prev_pos } => x86(buf, pos, prev_mask, prev_pos),
            Kind::PowerPc => powerpc(buf, pos),
            Kind::Ia64 => ia64(buf, pos),
            Kind::Arm => arm(buf, pos),
            Kind::ArmThumb => armthumb(buf, pos),
            Kind::Sparc => sparc(buf, pos),
            Kind::Arm64 => arm64(buf, pos),
            Kind::RiscV => riscv(buf, pos),
        };
        self.pos = pos.wrapping_add(n as u32);
        n
    }
}

/// Decoders for the filters that precede LZMA2 in an .xz block's chain.
#[derive(Clone)]
pub struct FilterChain {
    /// In decoding order: the reverse of the order in the block header.
    stages: Vec<Stage>,
    /// Work area. Between calls it starts with the held-back bytes of every stage, in stream
    /// order (those of the last stage first).
    buf: Vec<u8>,
}

impl FilterChain {
    /// `pre_filters` are the block's filters before LZMA2, as `(id, properties)` in file
    /// order; decoding applies them in reverse order. Fails with `Error::Unsupported` for an
    /// unknown ID and `Error::Corrupt` for bad properties.
    pub fn new(pre_filters: &[(u64, Vec<u8>)]) -> Result<Self> {
        let mut stages = Vec::with_capacity(pre_filters.len());
        for (id, props) in pre_filters.iter().rev() {
            let (kind, start) = if *id == ID_DELTA {
                let [d] = props.as_slice() else {
                    return Err(Error::Corrupt("delta filter properties must be one byte"));
                };
                (Kind::Delta { dist: *d as usize + 1, hist: Box::new([0; 256]) }, 0)
            } else {
                let (kind, align) = match *id {
                    ID_X86 => (Kind::X86 { prev_mask: 0, prev_pos: 0 }, 1),
                    ID_POWERPC => (Kind::PowerPc, 4),
                    ID_IA64 => (Kind::Ia64, 16),
                    ID_ARM => (Kind::Arm, 4),
                    ID_ARMTHUMB => (Kind::ArmThumb, 2),
                    ID_SPARC => (Kind::Sparc, 4),
                    ID_ARM64 => (Kind::Arm64, 4),
                    ID_RISCV => (Kind::RiscV, 2),
                    _ => return Err(Error::Unsupported("unknown filter id")),
                };
                let start = match *props.as_slice() {
                    [] => 0,
                    [a, b, c, d] => u32::from_le_bytes([a, b, c, d]),
                    _ => return Err(Error::Corrupt("BCJ filter properties must be empty or four bytes")),
                };
                if start % align != 0 {
                    return Err(Error::Corrupt("BCJ start offset is not aligned for its instruction set"));
                }
                (kind, start)
            };
            let mut stage = Stage { kind, start, pos: start, held: 0 };
            stage.reset();
            stages.push(stage);
        }
        let buf = if stages.is_empty() { Vec::new() } else { Vec::with_capacity(PIECE + stages.len() * MAX_HELD) };
        Ok(Self { stages, buf })
    }

    /// True when the block has no filter before LZMA2: `push` then passes the bytes through.
    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    /// Feeds the next bytes of LZMA2 output of the block, in order, and calls `emit` with
    /// finished (fully filtered) bytes. May hold back a short tail that a BCJ filter cannot
    /// decide yet. Must cope with any split of the stream into `push` calls.
    pub fn push(&mut self, data: &[u8], emit: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        if self.stages.is_empty() {
            return if data.is_empty() { Ok(()) } else { emit(data) };
        }
        for piece in data.chunks(PIECE) {
            // Never reallocates: the buffer holds less than `stages * MAX_HELD + 1` bytes here.
            self.buf.extend_from_slice(piece);
            // Each stage converts its own held-back bytes plus what the stage before released.
            let mut end = self.buf.len();
            let mut start = end - piece.len();
            for stage in &mut self.stages {
                start -= stage.held;
                let done = stage.run(&mut self.buf[start..end]);
                stage.held = end - start - done;
                end = start + done;
            }
            debug_assert_eq!(start, 0);
            if end != 0 {
                emit(&self.buf[..end])?;
                let len = self.buf.len();
                self.buf.copy_within(end..len, 0);
                self.buf.truncate(len - end);
            }
        }
        Ok(())
    }

    /// End of the block: emits whatever is held back (unconverted, as liblzma does). A filter
    /// later in the decoding order still converts what the filter before it released
    /// unconverted. The chain is then ready for another block with the same filters.
    pub fn finish(&mut self, emit: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        if self.stages.is_empty() {
            return Ok(());
        }
        let end = self.buf.len();
        let mut start = end;
        for stage in &mut self.stages {
            start -= stage.held;
            stage.run(&mut self.buf[start..end]);
        }
        debug_assert_eq!(start, 0);
        let result = if end != 0 { emit(&self.buf) } else { Ok(()) };
        self.buf.clear();
        self.stages.iter_mut().for_each(Stage::reset);
        result
    }
}

// ---------------------------------------------------------------------------------------
// Delta
// ---------------------------------------------------------------------------------------

/// `out[i] = in[i] + out[i - dist]`, with `hist` standing for the output before `buf`.
fn delta(buf: &mut [u8], dist: usize, hist: &mut [u8; 256]) -> usize {
    let n = buf.len();
    for (b, h) in buf.iter_mut().zip(&hist[..dist]) {
        *b = b.wrapping_add(*h);
    }
    if n > dist {
        match dist {
            1 => delta_lanes::<1>(buf),
            2 => delta_lanes::<2>(buf),
            3 => delta_lanes::<3>(buf),
            4 => delta_lanes::<4>(buf),
            5 => delta_lanes::<5>(buf),
            6 => delta_lanes::<6>(buf),
            7 => delta_lanes::<7>(buf),
            8..=15 => delta_eights(buf, dist),
            _ => delta_runs(buf, dist),
        }
    }
    if n >= dist {
        hist[..dist].copy_from_slice(&buf[n - dist..]);
    } else {
        hist.copy_within(n..dist, 0);
        hist[dist - n..dist].copy_from_slice(buf);
    }
    n
}

/// Small distances: one running sum per lane, kept in registers so that the additions do
/// not wait on a store followed by a load of the same byte. `buf[..D]` is already final.
#[inline(always)]
fn delta_lanes<const D: usize>(buf: &mut [u8]) {
    let (first, rest) = buf.split_at_mut(D);
    let mut acc = [0u8; D];
    acc.copy_from_slice(first);
    let (groups, rest) = rest.as_chunks_mut::<D>();
    for g in groups {
        for k in 0..D {
            acc[k] = acc[k].wrapping_add(g[k]);
            g[k] = acc[k];
        }
    }
    for (b, a) in rest.iter_mut().zip(acc) {
        *b = b.wrapping_add(a);
    }
}

/// Distances of 8 to 15: eight bytes at a time, which do not depend on each other.
/// `buf[..dist]` is already final.
fn delta_eights(buf: &mut [u8], dist: usize) {
    debug_assert!(dist >= 8);
    let n = buf.len();
    let mut i = dist;
    while i + 8 <= n {
        let prev = u64::from_le_bytes(buf[i - dist..i - dist + 8].try_into().expect("8 bytes"));
        let cur = u64::from_le_bytes(buf[i..i + 8].try_into().expect("8 bytes"));
        // Bytewise addition without carries between the bytes.
        const HIGH: u64 = 0x8080_8080_8080_8080;
        let sum = ((prev & !HIGH).wrapping_add(cur & !HIGH)) ^ ((prev ^ cur) & HIGH);
        buf[i..i + 8].copy_from_slice(&sum.to_le_bytes());
        i += 8;
    }
    while i < n {
        buf[i] = buf[i].wrapping_add(buf[i - dist]);
        i += 1;
    }
}

/// Distances of 16 and more: runs of `dist` bytes, each added to the run before it, which
/// the compiler turns into vector additions. `buf[..dist]` is already final.
fn delta_runs(buf: &mut [u8], dist: usize) {
    let mut i = dist;
    while i < buf.len() {
        let (done, todo) = buf.split_at_mut(i);
        let run = dist.min(todo.len());
        for (d, s) in todo[..run].iter_mut().zip(&done[i - dist..]) {
            *d = d.wrapping_add(*s);
        }
        i += run;
    }
}

// ---------------------------------------------------------------------------------------
// x86
// ---------------------------------------------------------------------------------------

/// Offset of the first `E8` or `E9` byte in `buf[from..]`, or `buf.len()`.
#[inline(always)]
fn find_call_jmp(buf: &[u8], mut from: usize) -> usize {
    const LOW: u64 = 0x0101_0101_0101_0101;
    while from + 8 <= buf.len() {
        let w = u64::from_le_bytes(buf[from..from + 8].try_into().expect("8 bytes"));
        // A byte of `t` is zero where the input byte is E8 or E9. The lowest flag set by the
        // zero-byte test is exact (borrows only disturb the bytes above a zero byte).
        let t = (w & (LOW * 0xFE)) ^ (LOW * 0xE8);
        let zero = t.wrapping_sub(LOW) & !t & (LOW * 0x80);
        if zero != 0 {
            return from + (zero.trailing_zeros() / 8) as usize;
        }
        from += 8;
    }
    while from < buf.len() && buf[from] & 0xFE != 0xE8 {
        from += 1;
    }
    from
}

#[inline(always)]
fn is_00_or_ff(b: u8) -> bool {
    b == 0x00 || b == 0xFF
}

/// `CALL rel32` (E8) and `JMP rel32` (E9) whose displacement has a top byte of 00 or FF.
/// `prev_mask` records which of the bytes just before the current candidate were opcode
/// bytes that were not converted, and whether their would-be top byte was 00/FF; a candidate
/// overlapping those is converted only in the cases the encoder can undo.
fn x86(buf: &mut [u8], now_pos: u32, mask_state: &mut u32, pos_state: &mut u32) -> usize {
    /// Which byte of the displacement an earlier skipped opcode makes ambiguous.
    const MASK_TO_BIT_NUMBER: [u32; 5] = [0, 1, 2, 2, 3];
    let size = buf.len();
    if size < 5 {
        return 0;
    }
    let mut prev_mask = *mask_state;
    let mut prev_pos = *pos_state;
    if now_pos.wrapping_sub(prev_pos) > 5 {
        prev_pos = now_pos.wrapping_sub(5);
    }
    // A candidate needs its four displacement bytes: the last one may start at `size - 5`.
    let scan_end = size - 4;
    let mut i = 0;
    loop {
        i = find_call_jmp(&buf[..scan_end], i);
        if i >= scan_end {
            break;
        }
        let here = now_pos.wrapping_add(i as u32);
        let offset = here.wrapping_sub(prev_pos);
        prev_pos = here;
        if offset > 5 {
            prev_mask = 0;
        } else {
            for _ in 0..offset {
                prev_mask = (prev_mask & 0x77) << 1;
            }
        }
        let top = buf[i + 4];
        if is_00_or_ff(top) && (prev_mask >> 1) <= 4 && (prev_mask >> 1) != 3 {
            let mut src = u32::from_le_bytes([buf[i + 1], buf[i + 2], buf[i + 3], top]);
            let pc = here.wrapping_add(5);
            let dest = loop {
                let dest = src.wrapping_sub(pc);
                if prev_mask == 0 {
                    break dest;
                }
                let bit = MASK_TO_BIT_NUMBER[(prev_mask >> 1) as usize] * 8;
                if !is_00_or_ff((dest >> (24 - bit)) as u8) {
                    break dest;
                }
                src = dest ^ ((1u64 << (32 - bit)) - 1) as u32;
            };
            // 25 bits, sign-extended.
            let dest = (dest & 0x00FF_FFFF) | (0u32.wrapping_sub((dest >> 24) & 1) << 24);
            buf[i + 1..i + 5].copy_from_slice(&dest.to_le_bytes());
            i += 5;
            prev_mask = 0;
        } else {
            i += 1;
            prev_mask |= 1;
            if is_00_or_ff(top) {
                prev_mask |= 0x10;
            }
        }
    }
    *mask_state = prev_mask;
    *pos_state = prev_pos;
    // `scan_end`, or up to four bytes more when the last candidate was converted.
    i
}

// ---------------------------------------------------------------------------------------
// Fixed four-byte instruction sets
// ---------------------------------------------------------------------------------------

/// Runs `f(word, pc)` on every aligned four-byte word and stores what it returns.
#[inline(always)]
fn words(buf: &mut [u8], now_pos: u32, big_endian: bool, f: impl Fn(u32, u32) -> u32) -> usize {
    let size = buf.len() & !3;
    let mut pc = now_pos;
    for c in buf.as_chunks_mut::<4>().0 {
        if big_endian {
            *c = f(u32::from_be_bytes(*c), pc).to_be_bytes();
        } else {
            *c = f(u32::from_le_bytes(*c), pc).to_le_bytes();
        }
        pc = pc.wrapping_add(4);
    }
    size
}

/// PowerPC (big endian) `bl`: opcode 18 with AA = 0 and LK = 1.
fn powerpc(buf: &mut [u8], now_pos: u32) -> usize {
    words(buf, now_pos, true, |w, pc| {
        if w & 0xFC00_0003 == 0x4800_0001 {
            0x4800_0001 | ((w & 0x03FF_FFFC).wrapping_sub(pc) & 0x03FF_FFFC)
        } else {
            w
        }
    })
}

/// ARM (little endian) `BL` with the "always" condition: top byte EB, 24-bit word offset.
fn arm(buf: &mut [u8], now_pos: u32) -> usize {
    words(buf, now_pos, false, |w, pc| {
        if w >> 24 == 0xEB {
            let dest = (w << 2).wrapping_sub(pc.wrapping_add(8)) >> 2;
            0xEB00_0000 | (dest & 0x00FF_FFFF)
        } else {
            w
        }
    })
}

/// SPARC `call` whose 30-bit displacement is a sign-extended 23-bit value.
fn sparc(buf: &mut [u8], now_pos: u32) -> usize {
    words(buf, now_pos, true, |w, pc| {
        if w & 0xFFC0_0000 == 0x4000_0000 || w & 0xFFC0_0000 == 0x7FC0_0000 {
            let dest = (w << 2).wrapping_sub(pc) >> 2;
            let sign = 0u32.wrapping_sub((dest >> 22) & 1);
            ((sign << 22) & 0x3FFF_FFFF) | (dest & 0x003F_FFFF) | 0x4000_0000
        } else {
            w
        }
    })
}

/// ARM64 `BL` (26-bit word offset) and `ADRP` (21-bit page offset, converted only when it is
/// within +/-512 MiB so that other uses of the bit pattern are rarely touched).
fn arm64(buf: &mut [u8], now_pos: u32) -> usize {
    words(buf, now_pos, false, |w, pc| {
        if w >> 26 == 0x25 {
            0x9400_0000 | (w.wrapping_sub(pc >> 2) & 0x03FF_FFFF)
        } else if w & 0x9F00_0000 == 0x9000_0000 {
            // immlo is bits 29..30, immhi bits 5..23.
            let src = ((w >> 29) & 3) | ((w >> 3) & 0x001F_FFFC);
            if src.wrapping_add(0x0002_0000) & 0x001C_0000 != 0 {
                return w;
            }
            let dest = src.wrapping_sub(pc >> 12);
            (w & 0x9000_001F)
                | ((dest & 3) << 29)
                | ((dest & 0x0003_FFFC) << 3)
                | (0u32.wrapping_sub(dest & 0x0002_0000) & 0x00E0_0000)
        } else {
            w
        }
    })
}

// ---------------------------------------------------------------------------------------
// ARM-Thumb, IA-64, RISC-V
// ---------------------------------------------------------------------------------------

/// Thumb `BL`: two 16-bit halves, F000..F7FF then F800..FFFF, 11 offset bits each.
fn armthumb(buf: &mut [u8], now_pos: u32) -> usize {
    let size = buf.len();
    let mut i = 0;
    while i + 4 <= size {
        if buf[i + 1] & 0xF8 == 0xF0 && buf[i + 3] & 0xF8 == 0xF8 {
            let hi = u16::from_le_bytes([buf[i], buf[i + 1]]) as u32;
            let lo = u16::from_le_bytes([buf[i + 2], buf[i + 3]]) as u32;
            let src = (((hi & 0x7FF) << 11) | (lo & 0x7FF)) << 1;
            let dest = src.wrapping_sub(now_pos.wrapping_add(i as u32).wrapping_add(4)) >> 1;
            let hi = 0xF000 | ((dest >> 11) & 0x7FF);
            let lo = 0xF800 | (dest & 0x7FF);
            buf[i..i + 2].copy_from_slice(&(hi as u16).to_le_bytes());
            buf[i + 2..i + 4].copy_from_slice(&(lo as u16).to_le_bytes());
            i += 2;
        }
        i += 2;
    }
    i
}

/// IA-64: 16-byte bundles of a 5-bit template and three 41-bit slots. The template says
/// which slots can hold a branch; `br.call` with a 21-bit bundle offset is converted.
fn ia64(buf: &mut [u8], now_pos: u32) -> usize {
    /// Per template, the slots that may hold a branch (bit `s` for slot `s`).
    const BRANCH_SLOTS: [u8; 32] =
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 6, 6, 0, 0, 7, 7, 4, 4, 0, 0, 4, 4, 0, 0];
    let size = buf.len() & !15;
    let mut pc = now_pos;
    for c in buf.as_chunks_mut::<16>().0 {
        let slots = BRANCH_SLOTS[(c[0] & 0x1F) as usize];
        if slots != 0 {
            let mut bundle = u128::from_le_bytes(*c);
            for slot in 0..3 {
                if (slots >> slot) & 1 == 0 {
                    continue;
                }
                let shift = 5 + 41 * slot;
                let inst = (bundle >> shift) as u64;
                // Opcode 5 in bits 37..40 and btype 0 in bits 9..11.
                if (inst >> 37) & 0xF != 0x5 || (inst >> 9) & 0x7 != 0 {
                    continue;
                }
                // imm20b in bits 13..32, its sign in bit 36; in units of 16 bytes.
                let src = ((((inst >> 13) & 0xF_FFFF) as u32) | ((((inst >> 36) & 1) as u32) << 20)) << 4;
                let dest = src.wrapping_sub(pc) >> 4;
                let field = (((dest & 0xF_FFFF) as u64) << 13) | (((dest & 0x10_0000) as u64) << 16);
                let mask = 0x8F_FFFFu64 << 13;
                bundle = (bundle & !((mask as u128) << shift)) | ((field as u128) << shift);
            }
            *c = bundle.to_le_bytes();
        }
        pc = pc.wrapping_add(16);
    }
    size
}

#[inline(always)]
fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// RISC-V: `JAL` with rd = x1 or x5, and `AUIPC` followed by an instruction that uses its
/// result. The encoder stored a `JAL` target as an absolute address in plain bit order, and
/// an `AUIPC` pair as an `AUIPC` with rd = x2 that carries the second instruction's low bits,
/// followed by the absolute address in big endian. An original `AUIPC` with rd = x0 or x2
/// would be mistaken for that form, so the encoder escaped it; that is undone here too.
fn riscv(buf: &mut [u8], now_pos: u32) -> usize {
    if buf.len() < 8 {
        return 0;
    }
    let last = buf.len() - 8;
    let mut i = 0;
    while i <= last {
        let b0 = buf[i] as u32;
        if b0 == 0xEF {
            let b1 = buf[i + 1] as u32;
            if b1 & 0x0D != 0 {
                i += 2;
                continue;
            }
            let (b2, b3) = (buf[i + 2] as u32, buf[i + 3] as u32);
            let pc = now_pos.wrapping_add(i as u32);
            let addr = (((b1 & 0xF0) << 13) | (b2 << 9) | (b3 << 1)).wrapping_sub(pc);
            // Back into the J-type order: imm[20|10:1|11|19:12].
            buf[i + 1] = ((b1 & 0x0F) | ((addr >> 8) & 0xF0)) as u8;
            buf[i + 2] = (((addr >> 16) & 0x0F) | ((addr >> 7) & 0x10) | ((addr << 4) & 0xE0)) as u8;
            buf[i + 3] = (((addr >> 4) & 0x7F) | ((addr >> 13) & 0x80)) as u8;
            i += 4;
        } else if b0 & 0x7F == 0x17 {
            let auipc = le32(buf, i);
            let (inst, inst2);
            if auipc & 0xE80 != 0 {
                // rd is neither x0 nor x2: untouched by the encoder, unless it is the escaped
                // form of an original AUIPC with rd = x0 or x2 (the pairing test tells).
                let next = le32(buf, i + 4);
                if ((auipc << 8) ^ next.wrapping_sub(3)) & 0xF_8003 != 0 {
                    i += 6;
                    continue;
                }
                inst = 0x17 | (2 << 7) | (next << 12);
                inst2 = (auipc & 0xFFFF_F000).wrapping_add(next >> 20);
            } else {
                // rd = x0 or x2: a converted pair, if the fields are consistent. The register
                // of the pair is in bits 27..31, the absolute address in the next four bytes.
                let rs1 = auipc >> 27;
                if (auipc.wrapping_sub(0x3117) << 18) >= (rs1 & 0x1D) {
                    i += 4;
                    continue;
                }
                let addr = u32::from_be_bytes([buf[i + 4], buf[i + 5], buf[i + 6], buf[i + 7]])
                    .wrapping_sub(now_pos.wrapping_add(i as u32));
                inst2 = (auipc >> 12) | (addr << 20);
                inst = 0x17 | (rs1 << 7) | (addr.wrapping_add(0x800) & 0xFFFF_F000);
            }
            buf[i..i + 4].copy_from_slice(&inst.to_le_bytes());
            buf[i + 4..i + 8].copy_from_slice(&inst2.to_le_bytes());
            i += 8;
        } else {
            i += 2;
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(filters: &[(u64, &[u8])]) -> Result<FilterChain> {
        let v: Vec<(u64, Vec<u8>)> = filters.iter().map(|(id, p)| (*id, p.to_vec())).collect();
        FilterChain::new(&v)
    }

    #[test]
    fn new_checks_ids_and_properties() {
        assert!(chain(&[]).unwrap().is_empty());
        for id in 0x04..=0x0B {
            assert!(!chain(&[(id, &[])]).unwrap().is_empty());
            assert!(chain(&[(id, &[0, 0, 0, 0])]).is_ok());
            for bad in [&[0u8][..], &[0, 0], &[0, 0, 0], &[0, 0, 0, 0, 0]] {
                assert!(matches!(chain(&[(id, bad)]), Err(Error::Corrupt(_))), "{id:#x} {bad:?}");
            }
        }
        for (id, align) in [(0x04u64, 1u32), (0x05, 4), (0x06, 16), (0x07, 4), (0x08, 2), (0x09, 4), (0x0A, 4), (0x0B, 2)] {
            for start in [1u32, 2, 4, 8, 16, 0x1000, 0xFFFF_FFF0, 0xFFFF_FFFF, 6, 12, 24] {
                let r = chain(&[(id, &start.to_le_bytes())]);
                if start % align == 0 {
                    assert!(r.is_ok(), "{id:#x} {start}");
                } else {
                    assert!(matches!(r, Err(Error::Corrupt(_))), "{id:#x} {start}");
                }
            }
        }
        for d in [0u8, 1, 255] {
            assert!(chain(&[(0x03, &[d])]).is_ok());
        }
        assert!(matches!(chain(&[(0x03, &[])]), Err(Error::Corrupt(_))));
        assert!(matches!(chain(&[(0x03, &[0, 0])]), Err(Error::Corrupt(_))));
        for id in [0u64, 1, 2, 0x0C, 0x21, 0x4000_0000_0000_0000] {
            assert!(matches!(chain(&[(id, &[])]), Err(Error::Unsupported(_))), "{id:#x}");
        }
        assert!(matches!(chain(&[(0x04, &[]), (0x7F, &[])]), Err(Error::Unsupported(_))));
    }

    #[test]
    fn x86_call_is_made_relative_again() {
        // CALL to absolute 0x1000 at offset 0x100: relative 0x1000 - 0x105.
        let mut c = chain(&[(0x04, &0x100u32.to_le_bytes())]).unwrap();
        let mut out = Vec::new();
        let mut emit = |b: &[u8]| {
            out.extend_from_slice(b);
            Ok(())
        };
        c.push(&[0xE8, 0x00, 0x10, 0x00, 0x00, 0x90, 0x90], &mut emit).unwrap();
        c.push(&[0x90, 0x90, 0x90], &mut emit).unwrap();
        c.finish(&mut emit).unwrap();
        assert_eq!(out, [0xE8, 0xFB, 0x0E, 0x00, 0x00, 0x90, 0x90, 0x90, 0x90, 0x90]);
    }

    #[test]
    fn delta_matches_the_definition_for_every_distance() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        for dist in 1..=256usize {
            let mut want = data.clone();
            for i in dist..want.len() {
                want[i] = want[i].wrapping_add(want[i - dist]);
            }
            let mut c = chain(&[(0x03, &[(dist - 1) as u8])]).unwrap();
            let mut out = Vec::new();
            let mut emit = |b: &[u8]| {
                out.extend_from_slice(b);
                Ok(())
            };
            let mut at = 0;
            let mut step = dist % 7;
            while at < data.len() {
                let n = (step * 37 % 301).min(data.len() - at);
                c.push(&data[at..at + n], &mut emit).unwrap();
                at += n;
                step += 1;
            }
            c.finish(&mut emit).unwrap();
            assert!(out == want, "distance {dist}");
        }
    }
}
