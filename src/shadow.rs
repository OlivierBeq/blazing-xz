//! A packed shadow of the byte window, for far match sources only.
//!
//! Next to the byte window lives a copy of the finished output at four bits per byte
//! ([`Code`](crate::lzma::shadow::Code): the 15 most frequent byte values and an escape), written in bulk after each
//! chunk. A match from far back (`min_dist` or more, which is also more than the chunk's
//! length, so its source lies before the chunk) is expanded from the shadow instead of copied
//! from the byte window; so are the two context bytes of a literal that follows it, and a
//! short rep from that far. If the source range holds an escape, that one match is copied
//! from the byte window instead. Far matches then need half as much memory in the caches, and
//! the caller can [`evict`](crate::lzma::shadow::evict) the window's bytes once they are that far back.
//!
//! The shadow is a ring of `n` positions (a power of two, at least the dictionary plus the
//! largest chunk), so it never slides: window position `i` is ring position
//! `r = (i + off) & (n - 1)`, where `off` grows by what the byte window slides, and ring
//! position `r` is the nibble at bit `4 * (r & 1)` of `sh[r >> 1]`. The first `MIRROR` bytes
//! are repeated after the ring, so that a read that starts inside the ring never wraps.

use super::*;

/// Code 15: the byte is not one of the 15 values of the code.
const ESC: u8 = 15;

/// The 4-bit code of one file.
pub struct Code {
    /// Byte value to code (15: not in the code).
    pub enc: [u8; 256],
    /// Code to byte value (entry 15 is unused).
    pub dec: [u8; 16],
    /// Two codes (one window byte) to their two bytes, low nibble first; bit 16 is set if
    /// either is an escape.
    pair: [u32; 256],
    /// As `pair`, without the flag: for expanding a chunk.
    exp: [u16; 256],
}

impl Code {
    /// The code for the 15 byte values in `top` (fewer are allowed).
    pub fn new(top: &[u8]) -> Self {
        assert!(top.len() <= 15);
        let mut enc = [ESC; 256];
        let mut dec = [0u8; 16];
        for (c, &b) in top.iter().enumerate() {
            enc[b as usize] = c as u8;
            dec[c] = b;
        }
        let mut pair = [0u32; 256];
        let mut exp = [0u16; 256];
        for w in 0..256usize {
            let (lo, hi) = (w & 15, w >> 4);
            exp[w] = u16::from_le_bytes([dec[lo], dec[hi]]);
            pair[w] = dec[lo] as u32 | (dec[hi] as u32) << 8 | ((lo == 15 || hi == 15) as u32) << 16;
        }
        Self { enc, dec, pair, exp }
    }
}

/// Bytes of the ring's start repeated after its end: more than the longest match takes
/// (137 bytes) plus the 16 bytes a step may read past it.
pub const MIRROR: usize = 256;

/// Bytes of a shadow for a dictionary of `dict` bytes and chunks of at most `chunk_max`.
pub fn ring_bytes(dict: usize, chunk_max: usize) -> usize {
    (dict + chunk_max + 4096).next_power_of_two() / 2 + MIRROR
}

const ONES: u64 = 0x1111_1111_1111_1111;

/// Evicts the cache lines that lie wholly inside `bytes` from every cache level, where the
/// CPU has an instruction for it that does not serialise (x86-64 with CLFLUSHOPT); elsewhere
/// it does nothing. The data is not changed.
///
/// With a shadow, the window's bytes are read again only as near match sources: once they
/// are farther back than the shadow's distance they are dead weight in the caches, where
/// they would displace the shadow until the caches' own replacement gets to them.
pub fn evict(bytes: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        // CPUID leaf 7, EBX bit 23: CLFLUSHOPT. Asked once: CPUID is slow in a virtual
        // machine.
        static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // SAFETY: every x86_64 processor has CPUID.
        #[allow(unused_unsafe)]
        let has = || unsafe { core::arch::x86_64::__cpuid_count(7, 0) }.ebx & (1 << 23) != 0;
        if !*HAS.get_or_init(has) {
            return;
        }
        let r = bytes.as_ptr_range();
        let mut p = (r.start as usize + 63) & !63;
        while p + 64 <= r.end as usize {
            // SAFETY: the line is inside `bytes`; the instruction changes no data.
            unsafe { core::arch::asm!("clflushopt byte ptr [{p}]", p = in(reg) p, options(nostack, preserves_flags)) };
            p += 64;
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = bytes;
}

/// A hash of byte values that is their code: `lo[b & 15] ^ hi[b >> 4]` for the 15 values of
/// the code, so that 32 bytes are packed with three table shuffles and a comparison.
pub struct Hash {
    lo: [u8; 16],
    hi: [u8; 16],
}

/// Finds a [`struct@Hash`] that maps the 15 byte values of `top` to the codes 0 to 14, each to its
/// own. Returns it with the values in the order of their codes, or `None` if the search
/// finds none (some sets have none, for example 3 high nibbles times 5 low nibbles).
pub fn find_hash(top: &[u8; 15]) -> Option<(Hash, [u8; 15])> {
    // Variables: 0..16 are the `lo` entries, 16..32 the `hi` entries. Only those a value uses
    // are assigned, in an order that completes values (cells) as early as possible.
    let mut used = [false; 32];
    for &v in top {
        used[(v & 15) as usize] = true;
        used[16 + (v >> 4) as usize] = true;
    }
    let mut order: Vec<usize> = Vec::new();
    let mut placed = [false; 32];
    while order.len() < used.iter().filter(|&&u| u).count() {
        let score = |var: usize| {
            let (mut done, mut all) = (0, 0);
            for &v in top {
                let (l, h) = ((v & 15) as usize, 16 + (v >> 4) as usize);
                if l == var || h == var {
                    all += 1;
                    done += (placed[l] || placed[h]) as usize;
                }
            }
            (done, all)
        };
        let next = (0..32).filter(|&v| used[v] && !placed[v]).max_by_key(|&v| score(v)).expect("a variable is left");
        placed[next] = true;
        order.push(next);
    }
    // The cells each variable completes when it is assigned.
    let mut completes: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut seen = [false; 32];
    for &var in &order {
        seen[var] = true;
        let mut cells = Vec::new();
        for &v in top {
            let (l, h) = ((v & 15) as usize, 16 + (v >> 4) as usize);
            if (l == var || h == var) && seen[l] && seen[h] {
                cells.push((l, h));
            }
        }
        completes.push(cells);
    }
    let mut val = [0u8; 32];
    // Depth-first search; `taken[d]` is the set of codes in use before variable `d`.
    let mut taken = vec![0u16; order.len() + 1];
    let mut tries = vec![0u8; order.len()];
    let mut d = 0usize;
    let mut nodes = 0u32;
    'search: loop {
        if d == order.len() {
            break;
        }
        // The first variable is 0: XOR-ing a constant into every entry changes no code.
        let limit = if d == 0 { 1 } else { 16 };
        while tries[d] < limit {
            let c = tries[d];
            tries[d] += 1;
            nodes += 1;
            if nodes > 2_000_000 {
                return None;
            }
            val[order[d]] = c;
            let mut t = taken[d];
            let mut ok = true;
            for &(l, h) in &completes[d] {
                let bit = 1u16 << (val[l] ^ val[h]);
                if t & bit != 0 {
                    ok = false;
                    break;
                }
                t |= bit;
            }
            if ok {
                taken[d + 1] = t;
                d += 1;
                if d < order.len() {
                    tries[d] = 0;
                }
                continue 'search;
            }
        }
        if d == 0 {
            return None;
        }
        d -= 1;
    }
    // Fifteen codes are in use; move the free one to 15, the escape.
    let free = (!taken[order.len()]).trailing_zeros() as u8;
    let mut hash = Hash { lo: [0; 16], hi: [0; 16] };
    for i in 0..16 {
        hash.lo[i] = val[i];
        hash.hi[i] = val[16 + i] ^ free ^ 15;
    }
    let mut by_code = [0u8; 15];
    for &v in top {
        let c = hash.lo[(v & 15) as usize] ^ hash.hi[(v >> 4) as usize];
        debug_assert!(c < 15);
        by_code[c as usize] = v;
    }
    Some((hash, by_code))
}

/// True if this CPU runs the vector forms of [`pack`] and of the expansion (AVX2 and SSSE3,
/// or NEON).
pub fn simd_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("ssse3")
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

/// Packs `bytes` into the ring `sh` (see [`ring_bytes`]) from ring position `start` on,
/// wrapping at its end, and keeps the mirror. `bytes` must be shorter than the ring. `hash`
/// with `simd` selects the vector form (the caller has checked [`simd_available`]).
pub fn pack(sh: &mut [u8], code: &Code, hash: Option<&Hash>, simd: bool, start: usize, bytes: &[u8]) {
    let n = (sh.len() - MIRROR) * 2;
    assert!(n.is_power_of_two() && start < n && bytes.len() < n);
    let first = bytes.len().min(n - start);
    pack_linear(sh, code, hash, simd, start, &bytes[..first]);
    if first < bytes.len() {
        pack_linear(sh, code, hash, simd, 0, &bytes[first..]);
    }
    if first < bytes.len() || start >> 1 < MIRROR {
        sh.copy_within(..MIRROR, n / 2);
    }
}

/// Packs `bytes` into shadow positions `start..`, which do not wrap. The nibble before an odd
/// `start` is kept; the nibble after an odd end is cleared (the next call sets it).
fn pack_linear(sh: &mut [u8], code: &Code, hash: Option<&Hash>, simd: bool, start: usize, bytes: &[u8]) {
    let n = bytes.len();
    assert!(((start + n + 1) >> 1) <= sh.len());
    let mut i = 0;
    if n > 0 && start & 1 == 1 {
        let b = &mut sh[start >> 1];
        *b = (*b & 0x0F) | code.enc[bytes[0] as usize] << 4;
        i = 1;
    }
    let mut o = (start + i) >> 1;
    #[cfg(target_arch = "x86_64")]
    if let (Some(hash), true) = (hash, simd) {
        let blocks = (n - i) / 32;
        // SAFETY: the caller has checked the CPU features; `blocks * 32` bytes are read at
        // `i` and `blocks * 16` written at `o`, inside both slices by the assertion above.
        unsafe { pack_avx2(sh.as_mut_ptr().add(o), bytes.as_ptr().add(i), blocks, code, hash) };
        i += blocks * 32;
        o += blocks * 16;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
    if let (Some(hash), true) = (hash, simd) {
        let blocks = (n - i) / 32;
        // SAFETY: NEON is in the target; reads and writes stay inside both slices, as asserted above.
        unsafe { pack_neon(sh.as_mut_ptr().add(o), bytes.as_ptr().add(i), blocks, code, hash) };
        i += blocks * 32;
        o += blocks * 16;
    }
    #[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))))]
    let _ = (hash, simd);
    while i + 2 <= n {
        sh[o] = code.enc[bytes[i] as usize] | code.enc[bytes[i + 1] as usize] << 4;
        i += 2;
        o += 1;
    }
    if i < n {
        sh[o] = code.enc[bytes[i] as usize];
    }
}

/// `blocks` times: 32 bytes at `src` to their 32 codes, 16 bytes at `dst`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pack_avx2(mut dst: *mut u8, mut src: *const u8, blocks: usize, code: &Code, hash: &Hash) {
    use core::arch::x86_64::*;
    let tab = |t: &[u8; 16]| _mm256_broadcastsi128_si256(_mm_loadu_si128(t.as_ptr().cast()));
    let (tlo, thi, dec) = (tab(&hash.lo), tab(&hash.hi), tab(&code.dec));
    let m0f = _mm256_set1_epi8(0x0F);
    let mul = _mm256_set1_epi16(0x1001);
    for _ in 0..blocks {
        let b = _mm256_loadu_si256(src.cast());
        let lo = _mm256_and_si256(b, m0f);
        let hi = _mm256_and_si256(_mm256_srli_epi16::<4>(b), m0f);
        let h = _mm256_xor_si256(_mm256_shuffle_epi8(tlo, lo), _mm256_shuffle_epi8(thi, hi));
        // The hash is the code if the byte is the code's value for it; otherwise an escape.
        let eq = _mm256_cmpeq_epi8(_mm256_shuffle_epi8(dec, h), b);
        let c = _mm256_or_si256(h, _mm256_andnot_si256(eq, m0f));
        // Two codes to one byte: first + 16 * second.
        let w = _mm256_maddubs_epi16(c, mul);
        let p = _mm256_permute4x64_epi64::<0b1000>(_mm256_packus_epi16(w, w));
        _mm_storeu_si128(dst.cast(), _mm256_castsi256_si128(p));
        src = src.add(32);
        dst = dst.add(16);
    }
}

/// `blocks` times: 32 bytes at `src` to their 32 codes, 16 bytes at `dst`, as the AVX2 form.
#[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
#[target_feature(enable = "neon")]
unsafe fn pack_neon(mut dst: *mut u8, mut src: *const u8, blocks: usize, code: &Code, hash: &Hash) {
    use core::arch::aarch64::*;
    let (tlo, thi, dec) = (vld1q_u8(hash.lo.as_ptr()), vld1q_u8(hash.hi.as_ptr()), vld1q_u8(code.dec.as_ptr()));
    let m0f = vdupq_n_u8(0x0F);
    // 16 bytes to their 16 codes.
    let codes = |b: uint8x16_t| {
        let h = veorq_u8(vqtbl1q_u8(tlo, vandq_u8(b, m0f)), vqtbl1q_u8(thi, vshrq_n_u8::<4>(b)));
        // The hash is the code if the byte is the code's value for it; otherwise an escape.
        let eq = vceqq_u8(vqtbl1q_u8(dec, h), b);
        vorrq_u8(h, vbicq_u8(m0f, eq))
    };
    for _ in 0..blocks {
        let (c0, c1) = (codes(vld1q_u8(src)), codes(vld1q_u8(src.add(16))));
        // Two codes to one byte: first + 16 * second.
        vst1q_u8(dst, vsliq_n_u8::<4>(vuzp1q_u8(c0, c1), vuzp2q_u8(c0, c1)));
        src = src.add(32);
        dst = dst.add(16);
    }
}

/// The shadow as a chunk decode sees it.
pub struct Far<'a> {
    /// The ring and its mirror; every position before the chunk, as far back as a match may
    /// reach, is written.
    sh: &'a [u8],
    /// Ring position of window position 0, and the ring's size in positions minus one.
    off: usize,
    mask: usize,
    code: &'a Code,
    /// Matches from this distance on are read from the shadow.
    min_dist: usize,
    /// The CPU has the vector expansion (only read where there is one).
    #[cfg_attr(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))), allow(dead_code))]
    simd: bool,
    /// Matches expanded from the shadow.
    pub served: u64,
    /// Matches at `min_dist` or more that were read from the byte window (an escape).
    pub fallbacks: u64,
}

impl<'a> Far<'a> {
    /// `sh` is a ring as [`pack`] writes it; `off` is the ring position of window position 0.
    pub fn new(sh: &'a [u8], off: usize, code: &'a Code, min_dist: usize, simd: bool) -> Self {
        assert!(sh.len() > MIRROR);
        let n = (sh.len() - MIRROR) * 2;
        assert!(n.is_power_of_two());
        Self { sh, off: off & (n - 1), mask: n - 1, code, min_dist, simd, served: 0, fallbacks: 0 }
    }

    /// Makes the pending match of `len` bytes at `buf[p..]` from `dist` back, and returns the
    /// byte copied last and the byte after the source, as `last | after << 8`.
    ///
    /// The caller (`decode_padded`) has checked the match against the window, and
    /// `decode_chunk_far` that `min_dist` exceeds the chunk's length.
    #[inline(always)]
    pub(super) fn flush(&mut self, buf: &mut [u8], p: usize, dist: usize, len: usize) -> u32 {
        #[cfg(target_arch = "x86_64")]
        if self.simd {
            // SAFETY: `simd` is set only when the CPU has SSSE3.
            return unsafe { self.flush_ssse3(buf, p, dist, len) };
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
        if self.simd {
            // SAFETY: NEON is part of this build's target.
            return unsafe { self.flush_neon(buf, p, dist, len) };
        }
        self.flush_table(buf, p, dist, len)
    }

    /// A short rep: copies the byte `dist` back (`dist >= min_dist`) to `buf[pos]` and returns
    /// it with the byte after it, as `byte | after << 8`.
    #[inline(always)]
    pub(super) fn short_rep(&mut self, buf: &mut [u8], pos: usize, dist: usize) -> u32 {
        let q = (pos - dist).wrapping_add(self.off) & self.mask;
        debug_assert!(pos < buf.len());
        // SAFETY: `q` is inside the ring and the mirror follows; `pos` is inside the chunk.
        unsafe {
            let w = u16::from_le(self.sh.as_ptr().add(q >> 1).cast::<u16>().read_unaligned()) >> ((q & 1) * 4);
            let mut e = *self.code.pair.get_unchecked((w & 0xFF) as usize);
            if e >> 16 != 0 {
                e = Self::short_rep_bytes(buf, pos - dist);
            }
            *buf.get_unchecked_mut(pos) = e as u8;
            e
        }
    }

    /// The pair of a short rep whose source holds an escape, from the byte window.
    #[cold]
    #[inline(never)]
    fn short_rep_bytes(buf: &[u8], q: usize) -> u32 {
        buf[q] as u32 | (buf[q + 1] as u32) << 8
    }

    /// The copy from the byte window, and the pair from there. Out of line: it is the rare
    /// path, and inlined it makes the expansion save and restore six registers.
    #[inline(never)]
    fn from_bytes(buf: &mut [u8], p: usize, dist: usize, len: usize) -> u32 {
        copy_match(buf, p, dist, len);
        // SAFETY: as for the load after a copy in `decode_padded`.
        u16::from_le(unsafe { buf.as_ptr().add(p + len - dist - 1).cast::<u16>().read_unaligned() }) as u32
    }

    /// Whether the match can be read from the shadow at all: far enough, room for the
    /// 16-byte stores of the expansion, and no longer than the mirror allows (no match is).
    #[inline(always)]
    fn eligible(&self, buf: &[u8], p: usize, dist: usize, len: usize) -> bool {
        debug_assert!(dist <= p && len >= 1);
        dist >= self.min_dist && p + len + 16 <= buf.len() && len <= 2 * MIRROR - 64
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "ssse3")]
    #[inline(never)]
    unsafe fn flush_ssse3(&mut self, buf: &mut [u8], p: usize, dist: usize, len: usize) -> u32 {
        use core::arch::x86_64::*;
        if self.eligible(buf, p, dist, len) {
            // 14 codes (7 shadow bytes) per step, so that the nibble offset of the source
            // stays the same. A step loads 16 codes from the source byte, of which at least
            // 15 are at or after the source position, and stores 16 bytes; what it stores
            // past the match is not output yet. The last step also looks at the code after
            // the match: the match byte of a literal that may follow.
            let s = (p - dist).wrapping_add(self.off) & self.mask;
            let ss = ((s & 1) * 4) as u32;
            let mut sp = self.sh.as_ptr().add(s >> 1);
            let mut dp = buf.as_mut_ptr().add(p);
            let mut left = len;
            let dec = _mm_loadu_si128(self.code.dec.as_ptr().cast());
            let m0f = _mm_set1_epi8(0x0F);
            loop {
                let raw = u64::from_le(sp.cast::<u64>().read_unaligned());
                let x = raw >> ss;
                // Bit 4i is set if code i is the escape.
                let t = x & (x >> 1);
                let t = t & (t >> 2) & ONES;
                let v = _mm_cvtsi64_si128(x as i64);
                let codes = _mm_unpacklo_epi8(_mm_and_si128(v, m0f), _mm_and_si128(_mm_srli_epi16::<4>(v), m0f));
                _mm_storeu_si128(dp.cast(), _mm_shuffle_epi8(dec, codes));
                if left <= 14 {
                    if t & ((2u64 << (4 * left)) - 1) != 0 {
                        break;
                    }
                    self.served += 1;
                    // The last code of the match and the one after it: one shift from the
                    // load (the shift is at most 4 + 52, so both codes are in the word).
                    let two = (raw >> (ss + 4 * (left as u32 - 1))) & 0xFF;
                    return *self.code.exp.get_unchecked(two as usize) as u32;
                }
                if t & ((1u64 << 56) - 1) != 0 {
                    break;
                }
                left -= 14;
                sp = sp.add(7);
                dp = dp.add(14);
            }
            self.fallbacks += 1;
        }
        Self::from_bytes(buf, p, dist, len)
    }

    /// The SSSE3 form with NEON: the same steps, stores and results.
    #[cfg(all(target_arch = "aarch64", target_feature = "neon", target_endian = "little"))]
    #[target_feature(enable = "neon")]
    #[inline(never)]
    unsafe fn flush_neon(&mut self, buf: &mut [u8], p: usize, dist: usize, len: usize) -> u32 {
        use core::arch::aarch64::*;
        if self.eligible(buf, p, dist, len) {
            // SAFETY (all accesses below): as in `flush_table`.
            let s = (p - dist).wrapping_add(self.off) & self.mask;
            let ss = ((s & 1) * 4) as u32;
            let mut sp = self.sh.as_ptr().add(s >> 1);
            let mut dp = buf.as_mut_ptr().add(p);
            let mut left = len;
            let dec = vld1q_u8(self.code.dec.as_ptr());
            let m0f = vdupq_n_u8(0x0F);
            loop {
                let raw = u64::from_le(sp.cast::<u64>().read_unaligned());
                let x = raw >> ss;
                // Bit 4i is set if code i is the escape.
                let t = x & (x >> 1);
                let t = t & (t >> 2) & ONES;
                // The 16 codes of the word, one per byte.
                let v = vreinterpretq_u8_u64(vdupq_n_u64(x));
                let codes = vzip1q_u8(vandq_u8(v, m0f), vshrq_n_u8::<4>(v));
                vst1q_u8(dp, vqtbl1q_u8(dec, codes));
                if left <= 14 {
                    if t & ((2u64 << (4 * left)) - 1) != 0 {
                        break;
                    }
                    self.served += 1;
                    // The last code of the match and the one after it: one shift from the
                    // load (the shift is at most 4 + 52, so both codes are in the word).
                    let two = (raw >> (ss + 4 * (left as u32 - 1))) & 0xFF;
                    return *self.code.exp.get_unchecked(two as usize) as u32;
                }
                if t & ((1u64 << 56) - 1) != 0 {
                    break;
                }
                left -= 14;
                sp = sp.add(7);
                dp = dp.add(14);
            }
            self.fallbacks += 1;
        }
        Self::from_bytes(buf, p, dist, len)
    }

    /// The portable form: two codes at a time through the code's table.
    #[inline(never)]
    fn flush_table(&mut self, buf: &mut [u8], p: usize, dist: usize, len: usize) -> u32 {
        if self.eligible(buf, p, dist, len) {
            let s = (p - dist).wrapping_add(self.off) & self.mask;
            let ss = ((s & 1) * 4) as u32;
            // SAFETY: `eligible`: the shadow bytes read start inside the ring and end at most
            // 16 bytes after the byte of the code after the match, inside the mirror; the
            // stores end at most 16 bytes after the match, inside `buf`.
            unsafe {
                let mut sp = self.sh.as_ptr().add(s >> 1);
                let mut dp = buf.as_mut_ptr().add(p);
                let mut left = len;
                loop {
                    let x = u64::from_le(sp.cast::<u64>().read_unaligned()) >> ss;
                    let t = x & (x >> 1);
                    let t = t & (t >> 2) & ONES;
                    for k in 0..7 {
                        let two = *self.code.exp.get_unchecked(((x >> (8 * k)) & 0xFF) as usize);
                        dp.add(2 * k).cast::<u16>().write_unaligned(two.to_le());
                    }
                    if left <= 14 {
                        if t & ((2u64 << (4 * left)) - 1) != 0 {
                            break;
                        }
                        self.served += 1;
                        return *self.code.exp.get_unchecked(((x >> (4 * (left - 1))) & 0xFF) as usize) as u32;
                    }
                    if t & ((1u64 << 56) - 1) != 0 {
                        break;
                    }
                    left -= 14;
                    sp = sp.add(7);
                    dp = dp.add(14);
                }
            }
            self.fallbacks += 1;
        }
        Self::from_bytes(buf, p, dist, len)
    }
}

/// Where `decode_padded` reads far match sources.
pub(super) trait FarSrc {
    /// True if there is a shadow.
    const ON: bool;
    /// See [`Far::flush`]. Only called where `ON` is true.
    fn flush(&mut self, buf: &mut [u8], p: usize, dist: usize, len: usize) -> u32;
    /// See [`Far::short_rep`]. Only called where `ON` is true.
    fn short_rep(&mut self, buf: &mut [u8], pos: usize, dist: usize) -> u32;
    /// The shadow's first byte, the distance from which it is used, the ring position of
    /// window position 0 and the ring mask.
    fn view(&self) -> (*const u8, usize, usize, usize);
}

/// No shadow: everything comes from the byte window.
pub(super) struct NoFar;

impl FarSrc for NoFar {
    const ON: bool = false;
    #[inline(always)]
    fn flush(&mut self, _buf: &mut [u8], _p: usize, _dist: usize, _len: usize) -> u32 {
        unreachable!("no shadow")
    }
    #[inline(always)]
    fn short_rep(&mut self, _buf: &mut [u8], _pos: usize, _dist: usize) -> u32 {
        unreachable!("no shadow")
    }
    #[inline(always)]
    fn view(&self) -> (*const u8, usize, usize, usize) {
        (std::ptr::null(), usize::MAX, 0, 0)
    }
}

impl FarSrc for &mut Far<'_> {
    const ON: bool = true;
    #[inline(always)]
    fn flush(&mut self, buf: &mut [u8], p: usize, dist: usize, len: usize) -> u32 {
        Far::flush(self, buf, p, dist, len)
    }
    #[inline(always)]
    fn short_rep(&mut self, buf: &mut [u8], pos: usize, dist: usize) -> u32 {
        Far::short_rep(self, buf, pos, dist)
    }
    #[inline(always)]
    fn view(&self) -> (*const u8, usize, usize, usize) {
        (self.sh.as_ptr(), self.min_dist, self.off, self.mask)
    }
}

/// Decodes one LZMA2 chunk as `decode_chunk_in` (or `decode_chunk_in_pieces`) does, reading
/// far match sources from the shadow. The model must be `lc = 3, lp = 0, pb = 2`, `input` must
/// hold `INPUT_PAD` bytes after the payload, and the shadow must hold the window positions
/// before `span.start` as far back as the dictionary reaches.
pub fn decode_chunk_far(
    model: &mut Model,
    input: &[u8],
    payload_len: usize,
    buf: &mut [u8],
    span: Span,
    far: &mut Far<'_>,
    pieces: Option<&mut Pieces<'_>>,
) -> Result<()> {
    assert!(model.is_lc3_lp0_pb2() && input.len() >= payload_len + INPUT_PAD);
    if payload_len < 5 {
        return Err(Error::Corrupt("LZMA chunk shorter than the range coder header"));
    }
    if input[0] != 0 {
        return Err(Error::Corrupt("range coder does not start with a zero byte"));
    }
    if span.start + span.len > buf.len() || span.history > span.start {
        return Err(Error::Corrupt("chunk span outside the window"));
    }
    // The ring holds the history and the chunk.
    assert!(span.dict_size + span.len < far.mask);
    // A source at `min_dist` or more must lie before the chunk, where the shadow is written.
    // (Below `DEFER_MIN_DIST` the loop then keeps matches pending from `min_dist` on.)
    let asked = far.min_dist;
    far.min_dist = asked.max(span.len + 1);
    let mut pos = span.start;
    let res = if pieces.is_some() {
        decode_padded::<Chunk, true, &mut Far<'_>, true>(model, input, payload_len, buf, span, &mut pos, Chunk, far, pieces)
    } else {
        decode_padded::<Chunk, true, &mut Far<'_>, false>(model, input, payload_len, buf, span, &mut pos, Chunk, far, None)
    };
    far.min_dist = asked;
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};

    #[test]
    fn hash_gives_each_value_its_code() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(5);
        let mut found = 0;
        for case in 0..2000 {
            let mut top = [0u8; 15];
            if case == 0 {
                top.copy_from_slice(b"0123456789\t.-\r\n");
            } else {
                let mut all: Vec<u8> = (0..=255).collect();
                for i in 0..15 {
                    let j = rng.random_range(i..256);
                    all.swap(i, j);
                    // Half of the cases: values from a few rows, as text has.
                    top[i] = if case % 2 == 0 { all[i] } else { 0x20 + (all[i] & 0x3F) };
                }
                let mut s = top.to_vec();
                s.sort_unstable();
                s.dedup();
                if s.len() < 15 {
                    continue;
                }
            }
            let Some((hash, by_code)) = find_hash(&top) else { continue };
            found += 1;
            let code = Code::new(&by_code);
            for b in 0..=255u8 {
                let h = hash.lo[(b & 15) as usize] ^ hash.hi[(b >> 4) as usize];
                if top.contains(&b) {
                    assert!(h < 15 && code.dec[h as usize] == b && code.enc[b as usize] == h);
                } else {
                    assert!(code.enc[b as usize] == 15);
                }
            }
        }
        assert!(found > 500, "found {found}");
        // A set with no hash: 3 high nibbles times 5 low nibbles.
        let mut grid = [0u8; 15];
        for (i, g) in grid.iter_mut().enumerate() {
            *g = ((i / 5) << 4 | (i % 5)) as u8;
        }
        assert!(find_hash(&grid).is_none());
    }

    /// The vector forms of packing and expansion must give the same results as the portable
    /// forms, for any code, escape rate, ring position and match.
    #[test]
    fn vector_forms_match_the_portable_forms() {
        if !simd_available() {
            return;
        }
        let mut rng = rand::rngs::StdRng::seed_from_u64(21);
        let n = 1 << 14;
        let mut cases = 0;
        while cases < 24 {
            // Fifteen distinct byte values, from anywhere or mostly those of a table of numbers.
            let mut all: Vec<u8> = (0..=255).collect();
            for i in 0..15 {
                let j = rng.random_range(i..256);
                all.swap(i, j);
            }
            let mut top = [0u8; 15];
            top.copy_from_slice(&all[..15]);
            if cases % 2 == 0 {
                top.copy_from_slice(b"0123456789\t.-\r\n");
                top[rng.random_range(0..15)] = b'A' + (cases as u8);
            }
            let Some((hash, by_code)) = find_hash(&top) else { continue };
            cases += 1;
            let code = Code::new(&by_code);
            // Bytes outside the code: none, or one byte in 3 to 500, of any value.
            let rate = [0u32, 3, 20, 60, 500][cases % 5];
            let data: Vec<u8> = (0..n).map(|_| if rate != 0 && rng.random_range(0..rate) == 0 { rng.random() } else { top[rng.random_range(0..15)] }).collect();
            let off = rng.random_range(0..n);
            let (mut a, mut b) = (vec![0xA5u8; n / 2 + MIRROR], vec![0xA5u8; n / 2 + MIRROR]);
            let mut at = 0;
            while at < n - 1 {
                let len = rng.random_range(0..700).min(n - 1 - at);
                pack(&mut a, &code, Some(&hash), true, (at + off) & (n - 1), &data[at..at + len]);
                pack(&mut b, &code, Some(&hash), false, (at + off) & (n - 1), &data[at..at + len]);
                at += len;
                assert!(a == b, "case {cases}: shadow after {at} bytes");
            }
            let mut fa = Far::new(&a, off, &code, 16, true);
            let mut fb = Far::new(&b, off, &code, 16, false);
            let (mut ba, mut bb) = (data.clone(), data.clone());
            ba.resize(n + 600, 0);
            bb.resize(n + 600, 0);
            for _ in 0..20000 {
                let len = rng.random_range(1..=273usize);
                let s = rng.random_range(0..n - 300);
                let (pa, pb) = (fa.flush(&mut ba, n, n - s, len), fb.flush(&mut bb, n, n - s, len));
                assert_eq!(pa, pb, "case {cases}: pair");
                assert_eq!(ba[n..n + len], bb[n..n + len], "case {cases}: bytes");
                assert_eq!((fa.served, fa.fallbacks), (fb.served, fb.fallbacks), "case {cases}: source");
            }
            assert!(fa.served + fa.fallbacks == 20000);
        }
    }

    #[test]
    fn pack_and_flush_agree_with_the_bytes() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(9);
        let top = *b"0123456789\t.-\r\n";
        let (hash, by_code) = find_hash(&top).expect("hash");
        let code = Code::new(&by_code);
        let n = 1 << 16;
        // One byte in 60 is outside the code.
        let data: Vec<u8> = (0..n).map(|_| if rng.random_range(0..60) == 0 { b'A' + rng.random_range(0..26) } else { top[rng.random_range(0..15)] }).collect();
        for simd in [false, simd_available()] {
            // A ring of `n` positions that starts anywhere, packed in pieces of odd and even
            // lengths.
            let off = rng.random_range(0..n);
            let mut sh = vec![0xFFu8; n / 2 + MIRROR];
            let mut at = 0;
            while at < n - 1 {
                let len = rng.random_range(0..300).min(n - 1 - at);
                pack(&mut sh, &code, Some(&hash), simd, (at + off) & (n - 1), &data[at..at + len]);
                at += len;
            }
            for i in 0..n - 1 {
                let r = (i + off) & (n - 1);
                assert_eq!((sh[r >> 1] >> ((r & 1) * 4)) & 15, code.enc[data[i] as usize], "position {i}");
            }
            assert_eq!(sh[..MIRROR], sh[n / 2..]);
            let mut far = Far::new(&sh, off, &code, 16, simd);
            let mut buf = data.clone();
            buf.resize(n + 600, 0);
            for _ in 0..40000 {
                let len = rng.random_range(1..=273usize);
                let s = rng.random_range(0..n - 300);
                let dist = n - s;
                let pair = far.flush(&mut buf, n, dist, len);
                assert_eq!(&buf[n..n + len], &data[s..s + len]);
                assert_eq!(pair, data[s + len - 1] as u32 | (data[s + len] as u32) << 8);
                let pair = far.short_rep(&mut buf, n, dist);
                assert_eq!(pair, data[s] as u32 | (data[s + 1] as u32) << 8);
                assert_eq!(buf[n], data[s]);
            }
            assert!(far.served > 2000 && far.fallbacks > 2000);
        }
    }
}
