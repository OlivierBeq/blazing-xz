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
    /// `shuffle`: [`shuffle_available`].
    Delta { dist: usize, hist: Box<[u8; 256]>, shuffle: bool },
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
    /// [`bit_instructions`], found when the chain is made.
    bits: bool,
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
        let (pos, bits) = (self.pos, self.bits);
        let n = match &mut self.kind {
            Kind::Delta { dist, hist, shuffle } => delta(buf, *dist, hist, *shuffle),
            Kind::X86 { prev_mask, prev_pos } => x86(buf, pos, prev_mask, prev_pos, bits),
            Kind::PowerPc => powerpc(buf, pos),
            Kind::Ia64 => ia64(buf, pos),
            Kind::Arm => arm(buf, pos),
            Kind::ArmThumb => armthumb(buf, pos, bits),
            Kind::Sparc => sparc(buf, pos),
            Kind::Arm64 => arm64(buf, pos),
            Kind::RiscV => riscv(buf, pos, bits),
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
                (Kind::Delta { dist: *d as usize + 1, hist: Box::new([0; 256]), shuffle: shuffle_available() }, 0)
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
            let mut stage = Stage { kind, start, pos: start, held: 0, bits: bit_instructions() };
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
/// `shuffle` allows the vector form for distances below 16 (see [`shuffle_available`]).
fn delta(buf: &mut [u8], dist: usize, hist: &mut [u8; 256], shuffle: bool) -> usize {
    let n = buf.len();
    for (b, h) in buf.iter_mut().zip(&hist[..dist]) {
        *b = b.wrapping_add(*h);
    }
    if n > dist {
        // The vector form leaves less than 16 bytes for the forms below.
        let done = if shuffle && dist < 16 && n >= 64 { delta_shuffle(buf, dist) } else { dist };
        let rest = &mut buf[done - dist..];
        if rest.len() > dist {
            match dist {
                1 => delta_lanes::<1>(rest),
                2 => delta_lanes::<2>(rest),
                3 => delta_lanes::<3>(rest),
                4 => delta_lanes::<4>(rest),
                5 => delta_lanes::<5>(rest),
                6 => delta_lanes::<6>(rest),
                7 => delta_lanes::<7>(rest),
                8..=15 => delta_eights(rest, dist),
                _ => delta_runs(rest, dist),
            }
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

/// True if this processor runs [`delta_shuffle`] (SSSE3 on x86-64, NEON on AArch64).
fn shuffle_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("ssse3")
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
    {
        true
    }
    #[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))))]
    {
        false
    }
}

/// The byte shuffles of [`delta_shuffle`] for one distance; an index of 0x80 gives zero.
#[cfg_attr(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))), allow(dead_code))]
struct DeltaShuffles {
    /// `shift[k]` moves a vector up by `dist << k` bytes, filling with zeros.
    shift: [[u8; 16]; 4],
    /// Spreads the last `dist` bytes of a vector over the next 16 positions of the stream.
    carry: [u8; 16],
    /// How many of the shifts are needed: the first with `dist << steps >= 16`.
    steps: usize,
}

#[cfg_attr(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))), allow(dead_code))]
impl DeltaShuffles {
    fn new(dist: usize) -> Self {
        debug_assert!((1..16).contains(&dist));
        let mut t = Self { shift: [[0x80; 16]; 4], carry: [0; 16], steps: 0 };
        while dist << t.steps < 16 {
            let by = dist << t.steps;
            for (j, from) in t.shift[t.steps].iter_mut().enumerate().skip(by) {
                *from = (j - by) as u8;
            }
            t.steps += 1;
        }
        for (j, from) in t.carry.iter_mut().enumerate() {
            *from = (16 - dist + j % dist) as u8;
        }
        t
    }
}

/// The delta filter for a distance below 16, 16 bytes at a time, as a prefix sum by shifts
/// plus the previous block's last `dist` bytes. `buf[..dist]` is final; returns how far
/// the bytes are final, less than 16 bytes before the end.
fn delta_shuffle(buf: &mut [u8], dist: usize) -> usize {
    debug_assert!(dist < 16 && buf.len() > dist);
    #[cfg(target_arch = "x86_64")]
    // SAFETY: the caller has checked that the processor has SSSE3 (`shuffle_available`).
    unsafe {
        match DeltaShuffles::new(dist) {
            t if t.steps == 1 => delta_ssse3::<1>(buf, dist, &t),
            t if t.steps == 2 => delta_ssse3::<2>(buf, dist, &t),
            t if t.steps == 3 => delta_ssse3::<3>(buf, dist, &t),
            t => delta_ssse3::<4>(buf, dist, &t),
        }
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
    // SAFETY: NEON is part of this build's target.
    unsafe {
        match DeltaShuffles::new(dist) {
            t if t.steps == 1 => delta_neon::<1>(buf, dist, &t),
            t if t.steps == 2 => delta_neon::<2>(buf, dist, &t),
            t if t.steps == 3 => delta_neon::<3>(buf, dist, &t),
            t => delta_neon::<4>(buf, dist, &t),
        }
    }
    #[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))))]
    {
        let _ = buf;
        dist
    }
}

/// [`delta_shuffle`] with SSSE3, for a distance that needs `STEPS` shifts.
///
/// SAFETY: the processor must have SSSE3 ([`shuffle_available`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn delta_ssse3<const STEPS: usize>(buf: &mut [u8], dist: usize, t: &DeltaShuffles) -> usize {
    use core::arch::x86_64::*;
    let load = |a: &[u8; 16]| _mm_loadu_si128(a.as_ptr().cast());
    let shift: [__m128i; STEPS] = core::array::from_fn(|k| load(&t.shift[k]));
    let spread = load(&t.carry);
    // The `dist` bytes before the first block, repeated.
    let mut carry = load(&core::array::from_fn(|j| buf[j % dist]));
    let mut i = dist;
    while i + 16 <= buf.len() {
        // SAFETY: `i + 16 <= buf.len()`.
        let p = buf.as_mut_ptr().add(i);
        let mut sum = _mm_loadu_si128(p.cast());
        for s in shift {
            sum = _mm_add_epi8(sum, _mm_shuffle_epi8(sum, s));
        }
        let out = _mm_add_epi8(sum, carry);
        _mm_storeu_si128(p.cast(), out);
        carry = _mm_shuffle_epi8(out, spread);
        i += 16;
    }
    i
}

/// [`delta_shuffle`] with NEON, for a distance that needs `STEPS` shifts.
///
/// SAFETY: nothing to uphold on this target.
#[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
#[target_feature(enable = "neon")]
unsafe fn delta_neon<const STEPS: usize>(buf: &mut [u8], dist: usize, t: &DeltaShuffles) -> usize {
    use core::arch::aarch64::*;
    let load = |a: &[u8; 16]| vld1q_u8(a.as_ptr());
    let shift: [uint8x16_t; STEPS] = core::array::from_fn(|k| load(&t.shift[k]));
    let spread = load(&t.carry);
    // The `dist` bytes before the first block, repeated.
    let mut carry = load(&core::array::from_fn(|j| buf[j % dist]));
    let mut i = dist;
    while i + 16 <= buf.len() {
        // SAFETY: `i + 16 <= buf.len()`.
        let p = buf.as_mut_ptr().add(i);
        let mut sum = vld1q_u8(p);
        for s in shift {
            // An index of 0x80 gives zero here too.
            sum = vaddq_u8(sum, vqtbl1q_u8(sum, s));
        }
        let out = vaddq_u8(sum, carry);
        vst1q_u8(p, out);
        carry = vqtbl1q_u8(out, spread);
        i += 16;
    }
    i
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
/// Done by [`x86_blocks`] where there is a vector scan, then [`x86_bytes`].
fn x86(buf: &mut [u8], now_pos: u32, mask_state: &mut u32, pos_state: &mut u32, bits: bool) -> usize {
    let size = buf.len();
    if size < 5 {
        return 0;
    }
    let mut prev_mask = *mask_state;
    let mut prev_pos = *pos_state;
    if now_pos.wrapping_sub(prev_pos) > 5 {
        prev_pos = now_pos.wrapping_sub(5);
    }
    // (A short buffer is not worth setting the vector scan up.)
    let i = match (size >= 256, bits) {
        (false, _) => 0,
        (true, false) => x86_blocks(buf, now_pos, &mut prev_mask, &mut prev_pos),
        // SAFETY: `bits` says that the processor has what this copy is compiled for.
        (true, true) => unsafe { x86_blocks_bits(buf, now_pos, &mut prev_mask, &mut prev_pos) },
    };
    let i = x86_bytes(buf, i, now_pos, &mut prev_mask, &mut prev_pos);
    *mask_state = prev_mask;
    *pos_state = prev_pos;
    i
}

/// The opcode byte at `buf[i]`, as in liblzma's `x86.c`. Returns where the scan goes on.
/// Needs `i + 4 < buf.len()`.
#[inline(always)]
fn x86_candidate(buf: &mut [u8], i: usize, now_pos: u32, prev_mask: &mut u32, prev_pos: &mut u32) -> usize {
    /// Which byte of the displacement an earlier skipped opcode makes ambiguous.
    const MASK_TO_BIT_NUMBER: [u32; 5] = [0, 1, 2, 2, 3];
    let here = now_pos.wrapping_add(i as u32);
    let offset = here.wrapping_sub(*prev_pos);
    *prev_pos = here;
    if offset > 5 {
        *prev_mask = 0;
    } else {
        for _ in 0..offset {
            *prev_mask = (*prev_mask & 0x77) << 1;
        }
    }
    let top = buf[i + 4];
    if is_00_or_ff(top) && (*prev_mask >> 1) <= 4 && (*prev_mask >> 1) != 3 {
        let mut src = u32::from_le_bytes([buf[i + 1], buf[i + 2], buf[i + 3], top]);
        let pc = here.wrapping_add(5);
        let dest = loop {
            let dest = src.wrapping_sub(pc);
            if *prev_mask == 0 {
                break dest;
            }
            let bit = MASK_TO_BIT_NUMBER[(*prev_mask >> 1) as usize] * 8;
            if !is_00_or_ff((dest >> (24 - bit)) as u8) {
                break dest;
            }
            src = dest ^ ((1u64 << (32 - bit)) - 1) as u32;
        };
        // 25 bits, sign-extended.
        let dest = (dest & 0x00FF_FFFF) | (0u32.wrapping_sub((dest >> 24) & 1) << 24);
        buf[i + 1..i + 5].copy_from_slice(&dest.to_le_bytes());
        *prev_mask = 0;
        i + 5
    } else {
        *prev_mask |= 1;
        if is_00_or_ff(top) {
            *prev_mask |= 0x10;
        }
        i + 1
    }
}

/// The filter from `buf[i]` on, a byte at a time. Returns how many bytes are final.
fn x86_bytes(buf: &mut [u8], mut i: usize, now_pos: u32, prev_mask: &mut u32, prev_pos: &mut u32) -> usize {
    // A candidate needs its four displacement bytes: the last one may start at `size - 5`.
    let scan_end = buf.len() - 4;
    loop {
        i = find_call_jmp(&buf[..scan_end], i);
        if i >= scan_end {
            break;
        }
        i = x86_candidate(buf, i, now_pos, prev_mask, prev_pos);
    }
    // `scan_end`, or up to four bytes more when the last candidate was converted.
    i
}

/// Bytes a vector scan indexes before visiting them, a multiple of 64.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
const SPAN: usize = 4096;

/// Byte comparisons on 16 bytes at a time, with SSE2 (which every x86-64 processor has).
#[cfg(target_arch = "x86_64")]
mod flags {
    use core::arch::x86_64::*;

    /// 16 bytes, each 00 or FF.
    pub type Flags = __m128i;

    /// FF for each of the 16 bytes at `p` with `byte & and == eq`.
    ///
    /// SAFETY: `p[..16]` must be readable.
    #[inline(always)]
    pub unsafe fn matching(p: *const u8, and: u8, eq: u8) -> Flags {
        _mm_cmpeq_epi8(_mm_and_si128(_mm_loadu_si128(p.cast()), _mm_set1_epi8(and as i8)), _mm_set1_epi8(eq as i8))
    }

    /// FF where both are FF.
    ///
    /// SAFETY: nothing to uphold.
    #[inline(always)]
    pub unsafe fn both(a: Flags, b: Flags) -> Flags {
        _mm_and_si128(a, b)
    }

    /// FF where one of the two is FF.
    ///
    /// SAFETY: nothing to uphold.
    #[inline(always)]
    pub unsafe fn either(a: Flags, b: Flags) -> Flags {
        _mm_or_si128(a, b)
    }

    /// One bit per byte of four vectors of flags, the first byte lowest.
    ///
    /// SAFETY: nothing to uphold.
    #[inline(always)]
    pub unsafe fn bits(f: [Flags; 4]) -> u64 {
        let part = |k: usize| _mm_movemask_epi8(f[k]) as u16 as u64;
        part(0) | part(1) << 16 | part(2) << 32 | part(3) << 48
    }
}

/// Byte comparisons on 16 bytes at a time, with NEON.
#[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
mod flags {
    use core::arch::aarch64::*;

    /// 16 bytes, each 00 or FF.
    pub type Flags = uint8x16_t;

    /// FF for each of the 16 bytes at `p` with `byte & and == eq`.
    ///
    /// SAFETY: `p[..16]` must be readable.
    #[inline(always)]
    pub unsafe fn matching(p: *const u8, and: u8, eq: u8) -> Flags {
        vceqq_u8(vandq_u8(vld1q_u8(p), vdupq_n_u8(and)), vdupq_n_u8(eq))
    }

    /// FF where both are FF.
    ///
    /// SAFETY: nothing to uphold.
    #[inline(always)]
    pub unsafe fn both(a: Flags, b: Flags) -> Flags {
        vandq_u8(a, b)
    }

    /// FF where one of the two is FF.
    ///
    /// SAFETY: nothing to uphold.
    #[inline(always)]
    pub unsafe fn either(a: Flags, b: Flags) -> Flags {
        vorrq_u8(a, b)
    }

    /// One bit per byte of four vectors of flags, the first byte lowest.
    ///
    /// SAFETY: nothing to uphold.
    #[inline(always)]
    pub unsafe fn bits(f: [Flags; 4]) -> u64 {
        const WEIGHTS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
        let weights = vld1q_u8(WEIGHTS.as_ptr());
        let low = vpaddq_u8(vandq_u8(f[0], weights), vandq_u8(f[1], weights));
        let high = vpaddq_u8(vandq_u8(f[2], weights), vandq_u8(f[3], weights));
        let sum = vpaddq_u8(low, high);
        vgetq_lane_u64::<0>(vreinterpretq_u64_u8(vpaddq_u8(sum, sum)))
    }
}

/// Bit `k` is set if byte `k` of the 64 bytes at `p` is E8 or E9.
///
/// SAFETY: `p[..64]` must be readable.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
#[inline(always)]
unsafe fn x86_opcodes(p: *const u8) -> u64 {
    flags::bits(core::array::from_fn(|k| flags::matching(p.add(16 * k), 0xFE, 0xE8)))
}

/// True if this x86-64 processor has POPCNT and BMI1, for the `..._bits` copies of the scans.
fn bit_instructions() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("popcnt") && std::arch::is_x86_feature_detected!("bmi1")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// [`x86_blocks`] for processors with POPCNT and BMI1.
///
/// SAFETY: the processor must have both ([`bit_instructions`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt,bmi1")]
unsafe fn x86_blocks_bits(buf: &mut [u8], now_pos: u32, prev_mask: &mut u32, prev_pos: &mut u32) -> usize {
    x86_blocks(buf, now_pos, prev_mask, prev_pos)
}

/// [`armthumb_blocks`] for processors with POPCNT and BMI1.
///
/// SAFETY: the processor must have both ([`bit_instructions`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt,bmi1")]
unsafe fn armthumb_blocks_bits(buf: &mut [u8], now_pos: u32) -> usize {
    armthumb_blocks(buf, now_pos)
}

/// [`riscv_blocks`] for processors with POPCNT and BMI1.
///
/// SAFETY: the processor must have both ([`bit_instructions`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt,bmi1")]
unsafe fn riscv_blocks_bits(buf: &mut [u8], now_pos: u32) -> usize {
    riscv_blocks(buf, now_pos)
}

/// Never called: [`bit_instructions`] is false on this target. (SAFETY: nothing to uphold.)
#[cfg(not(target_arch = "x86_64"))]
unsafe fn x86_blocks_bits(buf: &mut [u8], now_pos: u32, prev_mask: &mut u32, prev_pos: &mut u32) -> usize {
    x86_blocks(buf, now_pos, prev_mask, prev_pos)
}

/// Never called: [`bit_instructions`] is false on this target. (SAFETY: nothing to uphold.)
#[cfg(not(target_arch = "x86_64"))]
unsafe fn armthumb_blocks_bits(buf: &mut [u8], now_pos: u32) -> usize {
    armthumb_blocks(buf, now_pos)
}

/// Never called: [`bit_instructions`] is false on this target. (SAFETY: nothing to uphold.)
#[cfg(not(target_arch = "x86_64"))]
unsafe fn riscv_blocks_bits(buf: &mut [u8], now_pos: u32) -> usize {
    riscv_blocks(buf, now_pos)
}

/// Appends the positions of the set bits of `bits`, plus `block`, to `index[n..]` and
/// returns the new count. Always writes four entries, so it rarely branches.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
#[inline(always)]
fn push_positions(index: &mut [u16; SPAN + 4], n: usize, block: usize, mut bits: u64) -> usize {
    let count = bits.count_ones() as usize;
    let room = &mut index[n..n + count.max(4)];
    for slot in &mut room[..4] {
        *slot = (block + bits.trailing_zeros() as usize) as u16;
        bits &= bits.wrapping_sub(1);
    }
    if count > 4 {
        for slot in &mut room[4..] {
            *slot = (block + bits.trailing_zeros() as usize) as u16;
            bits &= bits.wrapping_sub(1);
        }
    }
    n + count
}

/// Lists in `index` the offsets of the bits `mask(block)` sets over `span` bytes (at most
/// [`SPAN`]). Returns how many there are.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
#[inline(always)]
fn list_positions(index: &mut [u16; SPAN + 4], span: usize, mask: impl Fn(usize) -> u64) -> usize {
    debug_assert!(span.is_multiple_of(64) && span <= SPAN);
    let mut n = 0;
    for block in (0..span).step_by(64) {
        n = push_positions(index, n, block, mask(block));
    }
    n
}

/// The filter over the whole 64-byte blocks at the start of `buf`: lists the opcode bytes
/// with vector compares, then visits them. Returns where [`x86_bytes`] must go on.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
#[inline(always)]
fn x86_blocks(buf: &mut [u8], now_pos: u32, prev_mask: &mut u32, prev_pos: &mut u32) -> usize {
    let scan_end = buf.len() - 4;
    // Where the scan goes on: after the last opcode byte seen, or after its displacement.
    let mut i = 0;
    let mut base = 0;
    let mut index = [0u16; SPAN + 4];
    while base + 64 <= scan_end {
        let span = (scan_end - base).min(SPAN) & !63;
        let start = buf[base..base + span].as_ptr();
        // SAFETY: `block + 64 <= span`, the length of the slice `start` points at.
        let n = list_positions(&mut index, span, |block| unsafe { x86_opcodes(start.add(block)) });
        for &offset in &index[..n] {
            let at = base + offset as usize;
            if at < i {
                // Inside a displacement that was just converted.
                continue;
            }
            let here = now_pos.wrapping_add(at as u32);
            if here.wrapping_sub(*prev_pos) <= 5 {
                i = x86_candidate(buf, at, now_pos, prev_mask, prev_pos);
                continue;
            }
            // `x86_candidate` with an empty memory, without a branch. `at + 4 < buf.len()`.
            let field: &mut [u8; 4] = (&mut buf[at + 1..at + 5]).try_into().expect("4 bytes");
            let src = u32::from_le_bytes(*field);
            let convert = is_00_or_ff(field[3]);
            let dest = src.wrapping_sub(here.wrapping_add(5));
            // 25 bits, sign-extended.
            let dest = (dest & 0x00FF_FFFF) | (0u32.wrapping_sub((dest >> 24) & 1) << 24);
            *field = std::hint::select_unpredictable(convert, dest, src).to_le_bytes();
            *prev_pos = here;
            *prev_mask = !convert as u32;
            i = at + 1 + 4 * convert as usize;
        }
        base += span;
    }
    i.max(base)
}

/// No vector form on this target: [`x86_bytes`] does everything.
#[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))))]
#[inline(always)]
fn x86_blocks(_buf: &mut [u8], _now_pos: u32, _prev_mask: &mut u32, _prev_pos: &mut u32) -> usize {
    0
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
/// Done by [`armthumb_blocks`] where there is a vector scan, then [`armthumb_pairs`].
fn armthumb(buf: &mut [u8], now_pos: u32, bits: bool) -> usize {
    // (A short buffer is not worth setting the vector scan up.)
    let i = match (buf.len() >= 256, bits) {
        (false, _) => 0,
        (true, false) => armthumb_blocks(buf, now_pos),
        // SAFETY: `bits` says that the processor has what this copy is compiled for.
        (true, true) => unsafe { armthumb_blocks_bits(buf, now_pos) },
    };
    armthumb_pairs(buf, i, now_pos)
}

/// True if a `BL` starts at `buf[i]`.
#[inline(always)]
fn armthumb_is_call(buf: &[u8], i: usize) -> bool {
    buf[i + 1] & 0xF8 == 0xF0 && buf[i + 3] & 0xF8 == 0xF8
}

/// Converts the `BL` at `buf[i..i + 4]`.
#[inline(always)]
fn armthumb_convert(buf: &mut [u8], i: usize, now_pos: u32) {
    let hi = u16::from_le_bytes([buf[i], buf[i + 1]]) as u32;
    let lo = u16::from_le_bytes([buf[i + 2], buf[i + 3]]) as u32;
    let src = (((hi & 0x7FF) << 11) | (lo & 0x7FF)) << 1;
    let dest = src.wrapping_sub(now_pos.wrapping_add(i as u32).wrapping_add(4)) >> 1;
    let hi = 0xF000 | ((dest >> 11) & 0x7FF);
    let lo = 0xF800 | (dest & 0x7FF);
    buf[i..i + 2].copy_from_slice(&(hi as u16).to_le_bytes());
    buf[i + 2..i + 4].copy_from_slice(&(lo as u16).to_le_bytes());
}

/// The filter from the even position `i` on, two bytes at a time. Returns how many bytes
/// are final.
fn armthumb_pairs(buf: &mut [u8], mut i: usize, now_pos: u32) -> usize {
    let size = buf.len();
    while i + 4 <= size {
        if armthumb_is_call(buf, i) {
            armthumb_convert(buf, i, now_pos);
            i += 2;
        }
        i += 2;
    }
    i
}

/// Bit `k`, for even `k` below 64, is set if a `BL` starts at byte `k` of `p`.
///
/// SAFETY: `p[..67]` must be readable.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
#[inline(always)]
unsafe fn armthumb_calls(p: *const u8) -> u64 {
    let calls = flags::bits(core::array::from_fn(|k| {
        flags::both(flags::matching(p.add(16 * k + 1), 0xF8, 0xF0), flags::matching(p.add(16 * k + 3), 0xF8, 0xF8))
    }));
    calls & 0x5555_5555_5555_5555
}

/// The filter over the whole 64-byte blocks at the start of `buf`, as [`x86_blocks`]; calls
/// never overlap, so the list stays exact. Returns where [`armthumb_pairs`] must go on.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
#[inline(always)]
fn armthumb_blocks(buf: &mut [u8], now_pos: u32) -> usize {
    let size = buf.len();
    // Where the scan goes on: the end of the last call converted, if that is past the blocks.
    let mut i = 0;
    let mut base = 0;
    let mut index = [0u16; SPAN + 4];
    // A call that starts in a block ends up to three bytes after it.
    while base + 64 + 3 <= size {
        let span = (size - 3 - base).min(SPAN) & !63;
        let start = buf[base..base + span + 3].as_ptr();
        // SAFETY: `block + 67 <= span + 3`, the length of the slice `start` points at.
        let n = list_positions(&mut index, span, |block| unsafe { armthumb_calls(start.add(block)) });
        for &offset in &index[..n] {
            i = base + offset as usize + 4;
            armthumb_convert(buf, i - 4, now_pos);
        }
        base += span;
    }
    i.max(base)
}

/// No vector form on this target: [`armthumb_pairs`] does everything.
#[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))))]
#[inline(always)]
fn armthumb_blocks(_buf: &mut [u8], _now_pos: u32) -> usize {
    0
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
/// Done by [`riscv_blocks`] where there is a vector scan, then [`riscv_pairs`].
fn riscv(buf: &mut [u8], now_pos: u32, bits: bool) -> usize {
    if buf.len() < 8 {
        return 0;
    }
    // (A short buffer is not worth setting the vector scan up.)
    let i = match (buf.len() >= 256, bits) {
        (false, _) => 0,
        (true, false) => riscv_blocks(buf, now_pos),
        // SAFETY: `bits` says that the processor has what this copy is compiled for.
        (true, true) => unsafe { riscv_blocks_bits(buf, now_pos) },
    };
    riscv_pairs(buf, i, now_pos)
}

/// Converts the instruction at the even position `i` if needed (`i + 8 <= buf.len()`).
/// Returns where the scan goes on.
#[inline(always)]
fn riscv_step(buf: &mut [u8], i: usize, now_pos: u32) -> usize {
    let b0 = buf[i] as u32;
    if b0 == 0xEF {
        let b1 = buf[i + 1] as u32;
        if b1 & 0x0D != 0 {
            return i + 2;
        }
        let (b2, b3) = (buf[i + 2] as u32, buf[i + 3] as u32);
        let pc = now_pos.wrapping_add(i as u32);
        let addr = (((b1 & 0xF0) << 13) | (b2 << 9) | (b3 << 1)).wrapping_sub(pc);
        // Back into the J-type order: imm[20|10:1|11|19:12].
        buf[i + 1] = ((b1 & 0x0F) | ((addr >> 8) & 0xF0)) as u8;
        buf[i + 2] = (((addr >> 16) & 0x0F) | ((addr >> 7) & 0x10) | ((addr << 4) & 0xE0)) as u8;
        buf[i + 3] = (((addr >> 4) & 0x7F) | ((addr >> 13) & 0x80)) as u8;
        i + 4
    } else if b0 & 0x7F == 0x17 {
        let auipc = le32(buf, i);
        let (inst, inst2);
        if auipc & 0xE80 != 0 {
            // rd is neither x0 nor x2: untouched by the encoder, unless it is the escaped
            // form of an original AUIPC with rd = x0 or x2 (the pairing test tells).
            let next = le32(buf, i + 4);
            if ((auipc << 8) ^ next.wrapping_sub(3)) & 0xF_8003 != 0 {
                return i + 6;
            }
            inst = 0x17 | (2 << 7) | (next << 12);
            inst2 = (auipc & 0xFFFF_F000).wrapping_add(next >> 20);
        } else {
            // rd = x0 or x2: a converted pair, if the fields are consistent. The register
            // of the pair is in bits 27..31, the absolute address in the next four bytes.
            let rs1 = auipc >> 27;
            if (auipc.wrapping_sub(0x3117) << 18) >= (rs1 & 0x1D) {
                return i + 4;
            }
            let addr = u32::from_be_bytes([buf[i + 4], buf[i + 5], buf[i + 6], buf[i + 7]])
                .wrapping_sub(now_pos.wrapping_add(i as u32));
            inst2 = (auipc >> 12) | (addr << 20);
            inst = 0x17 | (rs1 << 7) | (addr.wrapping_add(0x800) & 0xFFFF_F000);
        }
        buf[i..i + 4].copy_from_slice(&inst.to_le_bytes());
        buf[i + 4..i + 8].copy_from_slice(&inst2.to_le_bytes());
        i + 8
    } else {
        i + 2
    }
}

/// The filter from the even position `i` on (`buf` at least 8 bytes), an instruction at a
/// time. Returns how many bytes are final.
fn riscv_pairs(buf: &mut [u8], mut i: usize, now_pos: u32) -> usize {
    let last = buf.len() - 8;
    while i <= last {
        i = riscv_step(buf, i, now_pos);
    }
    i
}

/// Bit `k`, for even `k` below 64, is set if byte `k` of `p` is the first byte of a `JAL`
/// with rd = x1 or x5 (EF) or of an `AUIPC` (17 or 97).
///
/// SAFETY: `p[..64]` must be readable.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
#[inline(always)]
unsafe fn riscv_starts(p: *const u8) -> u64 {
    let starts = flags::bits(core::array::from_fn(|k| {
        flags::either(flags::matching(p.add(16 * k), 0xFF, 0xEF), flags::matching(p.add(16 * k), 0x7F, 0x17))
    }));
    starts & 0x5555_5555_5555_5555
}

/// The filter over the whole 64-byte blocks at the start of `buf`, as [`x86_blocks`].
/// Returns where [`riscv_pairs`] must go on.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little")))]
#[inline(always)]
fn riscv_blocks(buf: &mut [u8], now_pos: u32) -> usize {
    let size = buf.len();
    let mut i = 0;
    let mut base = 0;
    let mut index = [0u16; SPAN + 4];
    while base + 64 + 8 <= size {
        let span = (size - 8 - base).min(SPAN) & !63;
        let start = buf[base..base + span].as_ptr();
        // SAFETY: `block + 64 <= span`, the length of the slice `start` points at.
        let n = list_positions(&mut index, span, |block| unsafe { riscv_starts(start.add(block)) });
        for &offset in &index[..n] {
            let at = base + offset as usize;
            if at >= i {
                i = riscv_step(buf, at, now_pos);
            }
        }
        base += span;
    }
    i.max(base)
}

/// No vector form on this target: [`riscv_pairs`] does everything.
#[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))))]
#[inline(always)]
fn riscv_blocks(_buf: &mut [u8], _now_pos: u32) -> usize {
    0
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

    /// liblzma's `x86_code` (decoder side), byte by byte: what [`x86`] must do.
    fn x86_reference(buf: &mut [u8], now_pos: u32, mask_state: &mut u32, pos_state: &mut u32) -> usize {
        const MASK_TO_BIT_NUMBER: [u32; 5] = [0, 1, 2, 2, 3];
        let test = |b: u8| b == 0x00 || b == 0xFF;
        let size = buf.len();
        if size < 5 {
            return 0;
        }
        let (mut prev_mask, mut prev_pos) = (*mask_state, *pos_state);
        if now_pos.wrapping_sub(prev_pos) > 5 {
            prev_pos = now_pos.wrapping_sub(5);
        }
        let limit = size - 5;
        let mut pos = 0;
        while pos <= limit {
            if buf[pos] != 0xE8 && buf[pos] != 0xE9 {
                pos += 1;
                continue;
            }
            let offset = now_pos.wrapping_add(pos as u32).wrapping_sub(prev_pos);
            prev_pos = now_pos.wrapping_add(pos as u32);
            if offset > 5 {
                prev_mask = 0;
            } else {
                for _ in 0..offset {
                    prev_mask &= 0x77;
                    prev_mask <<= 1;
                }
            }
            let b = buf[pos + 4];
            if test(b) && (prev_mask >> 1) <= 4 && (prev_mask >> 1) != 3 {
                let mut src = u32::from_le_bytes([buf[pos + 1], buf[pos + 2], buf[pos + 3], b]);
                let mut dest;
                loop {
                    dest = src.wrapping_sub(now_pos.wrapping_add(pos as u32).wrapping_add(5));
                    if prev_mask == 0 {
                        break;
                    }
                    let i = MASK_TO_BIT_NUMBER[(prev_mask >> 1) as usize];
                    if !test((dest >> (24 - i * 8)) as u8) {
                        break;
                    }
                    src = dest ^ ((1u32 << (32 - i * 8)).wrapping_sub(1));
                }
                buf[pos + 4] = 0u8.wrapping_sub(((dest >> 24) & 1) as u8);
                buf[pos + 3] = (dest >> 16) as u8;
                buf[pos + 2] = (dest >> 8) as u8;
                buf[pos + 1] = dest as u8;
                pos += 5;
                prev_mask = 0;
            } else {
                pos += 1;
                prev_mask |= 1;
                if test(b) {
                    prev_mask |= 0x10;
                }
            }
        }
        *mask_state = prev_mask;
        *pos_state = prev_pos;
        pos
    }

    /// Test bytes for the x86 filter: random (`kind` 0), dense in E8, E9, 00 and FF (1),
    /// code-like (2) or a call every five bytes (3).
    fn x86_bytes_of(kind: u32, len: usize, x: &mut u64) -> Vec<u8> {
        let mut next = move || {
            *x ^= *x << 13;
            *x ^= *x >> 7;
            *x ^= *x << 17;
            *x
        };
        let mut v: Vec<u8> = (0..len).map(|_| (next() >> 24) as u8).collect();
        match kind {
            1 => {
                for b in &mut v {
                    let r = next() >> 20;
                    if r % 3 != 0 {
                        *b = [0xE8, 0xE9, 0x00, 0xFF, 0xE8, 0x00, 0x01, 0xFE][(r >> 8) as usize % 8];
                    }
                }
            }
            2 | 3 => {
                let mut i = 0;
                while i + 5 <= len {
                    let r = next() >> 16;
                    v[i] = 0xE8 | (r & 1) as u8;
                    v[i + 4] = if r & 2 == 0 { 0x00 } else { 0xFF };
                    i += if kind == 3 { 5 } else { 5 + (r >> 8) as usize % 40 };
                }
            }
            _ => {}
        }
        v
    }

    /// The x86 filter with its vector scan must match liblzma's byte loop, from any memory
    /// and for any split of the stream.
    #[test]
    fn x86_matches_the_byte_loop_of_liblzma() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rounds = 0u32;
        for kind in 0..4 {
            for len in (0..80).chain(250..400).chain([1000, 4095, 4096, 4099, 4100, 4163, 4164, 8200, 70_001]) {
                for round in 0..if len < 400 { 12 } else { 4 } {
                    let data = x86_bytes_of(kind, len, &mut x);
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let now_pos = match round % 4 {
                        0 => 0,
                        1 => 0xFFFF_FFF0,
                        2 => 0u32.wrapping_sub(len as u32 / 2),
                        _ => (x >> 32) as u32,
                    };
                    // Any memory the byte loop has after some bytes of the same stream.
                    let pre = ((x >> 8) as usize % 61).min(len);
                    let mut want = data.clone();
                    let mut state = (0u32, now_pos.wrapping_sub(5));
                    let skip = x86_reference(&mut want[..pre], now_pos, &mut state.0, &mut state.1);
                    let mut got = want.clone();
                    let now_pos = now_pos.wrapping_add(skip as u32);
                    let (mut want_state, mut got_state) = (state, state);
                    let want_n = x86_reference(&mut want[skip..], now_pos, &mut want_state.0, &mut want_state.1);
                    // Both copies of the vector scan, where the processor has the second.
                    let bits = round % 2 == 0 && bit_instructions();
                    let got_n = x86(&mut got[skip..], now_pos, &mut got_state.0, &mut got_state.1, bits);
                    assert_eq!((got_n, got_state), (want_n, want_state), "kind {kind} length {len} round {round}");
                    assert!(got == want, "kind {kind} length {len} round {round}");
                    rounds += 1;
                }
            }
            // A long stream cut into calls, as `FilterChain::push` does.
            for cut in [1usize, 7, 33, 100, 255, 256, 300, 700, 5000, 20_000] {
                let data = x86_bytes_of(kind, 40_000, &mut x);
                let mut want = data.clone();
                let (mut m, mut p) = (0u32, 0u32.wrapping_sub(5));
                let want_n = x86_reference(&mut want, 0, &mut m, &mut p);
                let mut got = data.clone();
                let (mut m, mut p) = (0u32, 0u32.wrapping_sub(5));
                let (mut done, mut fed) = (0usize, 0usize);
                while fed < got.len() {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    fed = (fed + 1 + (x >> 40) as usize % cut).min(got.len());
                    done += x86(&mut got[done..fed], done as u32, &mut m, &mut p, cut % 2 == 0 && bit_instructions());
                }
                assert_eq!(done, want_n, "kind {kind} cut {cut}");
                assert!(got == want, "kind {kind} cut {cut}");
            }
        }
        assert!(rounds > 10_000);
    }

    /// The Thumb filter as a plain loop over pairs of bytes (liblzma's `armthumb_code`).
    fn armthumb_reference(buf: &mut [u8], now_pos: u32) -> usize {
        let mut i = 0;
        while i + 4 <= buf.len() {
            if buf[i + 1] & 0xF8 == 0xF0 && buf[i + 3] & 0xF8 == 0xF8 {
                let src = ((((buf[i + 1] as u32) & 7) << 19) | ((buf[i] as u32) << 11) | (((buf[i + 3] as u32) & 7) << 8) | buf[i + 2] as u32) << 1;
                let dest = src.wrapping_sub(now_pos.wrapping_add(i as u32).wrapping_add(4)) >> 1;
                buf[i + 1] = 0xF0 | ((dest >> 19) & 7) as u8;
                buf[i] = (dest >> 11) as u8;
                buf[i + 3] = 0xF8 | ((dest >> 8) & 7) as u8;
                buf[i + 2] = dest as u8;
                i += 2;
            }
            i += 2;
        }
        i
    }

    /// The RISC-V filter as one loop over the instructions, without a list of positions.
    fn riscv_reference(buf: &mut [u8], now_pos: u32) -> usize {
        if buf.len() < 8 {
            return 0;
        }
        let mut i = 0;
        while i <= buf.len() - 8 {
            i = riscv_step(buf, i, now_pos);
        }
        i
    }

    /// The Thumb and RISC-V filters with their vector scans must match the plain loops.
    #[test]
    fn thumb_and_riscv_scans_match_the_plain_loops() {
        let mut x = 0x0123_4567_89AB_CDEFu64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x >> 16
        };
        for kind in 0..3 {
            for len in (0..80).chain(250..400).chain([1000, 4095, 4096, 4099, 4100, 4103, 4104, 4163, 4168, 8200, 70_001]) {
                for round in 0..if len < 400 { 6 } else { 3 } {
                    let mut thumb: Vec<u8> = (0..len).map(|_| next() as u8).collect();
                    let mut riscv = thumb.clone();
                    if kind > 0 {
                        // Dense in what the Thumb and RISC-V scans look for.
                        for (i, (t, r5)) in thumb.iter_mut().zip(riscv.iter_mut()).enumerate() {
                            let r = next();
                            if i % 2 == 1 && r % (kind + 1) == 0 {
                                *t = 0xF0 | (r >> 8) as u8 & 0x0F;
                            }
                            if i % 2 == 0 && r % (2 * kind) == 0 {
                                *r5 = [0xEF, 0x17, 0x97, 0xEF][(r >> 8) as usize % 4];
                            } else if i % 2 == 1 && r % 3 == 0 {
                                *r5 = [0x00, 0x01, 0x10, 0x31, 0x02, 0xF0][(r >> 8) as usize % 6];
                            }
                        }
                    }
                    let now_pos = [0u32, 0xFFFF_FF00, (next() as u32) & !1][round % 3];
                    let (mut want, mut got) = (thumb.clone(), thumb);
                    let bits = round % 2 == 0 && bit_instructions();
                    assert_eq!(armthumb(&mut got, now_pos, bits), armthumb_reference(&mut want, now_pos), "thumb, kind {kind} length {len}");
                    assert!(got == want, "thumb, kind {kind} length {len} round {round}");
                    let (mut want, mut got) = (riscv.clone(), riscv);
                    assert_eq!(super::riscv(&mut got, now_pos, bits), riscv_reference(&mut want, now_pos), "riscv, kind {kind} length {len}");
                    assert!(got == want, "riscv, kind {kind} length {len} round {round}");
                }
            }
        }
    }

    /// The vector form of the delta filter against the plain forms and the definition.
    #[test]
    fn delta_vector_form_matches_the_plain_forms() {
        let mut x = 0x1234_5678_9ABC_DEF1u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        };
        for dist in 1..=20usize {
            for len in (0..120).chain([1000, 4096, 65_551]) {
                let data: Vec<u8> = (0..len).map(|_| next()).collect();
                let mut hist = [0u8; 256];
                hist[..dist].fill_with(&mut next);
                // The definition, with the history in front.
                let mut want = hist[..dist].to_vec();
                want.extend_from_slice(&data);
                for i in dist..want.len() {
                    want[i] = want[i].wrapping_add(want[i - dist]);
                }
                for shuffle in [false, shuffle_available()] {
                    let (mut got, mut h) = (data.clone(), hist);
                    assert_eq!(delta(&mut got, dist, &mut h, shuffle), len);
                    assert!(got == want[dist..], "distance {dist} length {len} vector form {shuffle}");
                    assert!(h[..dist] == want[want.len() - dist..], "history, distance {dist} length {len}");
                }
            }
        }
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
