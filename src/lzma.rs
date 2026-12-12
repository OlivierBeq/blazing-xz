//! LZMA chunk decoder with an explicit model.
//!
//! Everything a chunk inherits is passed in: the probability model, `state`, the four rep
//! distances ([`Model`]) and the window (a flat buffer whose bytes before `start` are the
//! history). The same loop decodes LZMA2 chunks and pieces of LZMA1 streams.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::hint::select_unpredictable;

use crate::error::{Error, Result};

const STATES: usize = 12;
const POS_STATES: usize = 16;
const LIT_STATES: usize = 7;

const IS_MATCH: usize = 0;
const IS_REP: usize = IS_MATCH + STATES * POS_STATES;
const IS_REP0: usize = IS_REP + STATES;
const IS_REP1: usize = IS_REP0 + STATES;
const IS_REP2: usize = IS_REP1 + STATES;
const IS_REP0_LONG: usize = IS_REP2 + STATES;
const DIST_SLOT: usize = IS_REP0_LONG + STATES * POS_STATES;
const DIST_SPECIAL: usize = DIST_SLOT + 4 * 64;
const DIST_ALIGN: usize = DIST_SPECIAL + 115;
const MATCH_LEN: usize = DIST_ALIGN + 16;
const LEN_CHOICE2: usize = 1;
const LEN_LOW: usize = 2;
const LEN_MID: usize = LEN_LOW + POS_STATES * 8;
const LEN_HIGH: usize = LEN_MID + POS_STATES * 8;
const LEN_SIZE: usize = LEN_HIGH + 256;
const REP_LEN: usize = MATCH_LEN + LEN_SIZE;
/// Index of the first literal counter; the counters before it code matches.
pub const LITERAL: usize = REP_LEN + LEN_SIZE;
const LIT_CODER: usize = 0x300;

/// Unused counters after the last literal coder: the matched-literal loop preloads the two
/// candidate counters of the next step, and on its last step those addresses can lie up to
/// 0x100 past the coder. The values are never used.
const PRELOAD_PAD: usize = 0x100;

/// Readable bytes required after a chunk's payload so the range decoder can read without a
/// bounds check. One symbol needs at most 48 normalisations (a match with the longest
/// distance). When the caller cannot supply them, the payload is copied and zero-padded.
pub const INPUT_PAD: usize = 64;

/// State after a literal, by current state.
const AFTER_LITERAL: [u8; STATES] = [0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 4, 5];

const PROB_INIT: u16 = 1024;

/// Bit mask of tree kinds decoded with a branch on each bit instead of a select (1 literal,
/// 2 length, 4 distance slot, 8 distance low bits). A predicted branch takes the compare and
/// select off the bit-to-bit chain, so it wins where bits are predictable and loses badly
/// where they are not. Measured per kind: only lengths gain.
const BRANCHY: u32 = K_LEN;
/// Direct-bit counts up to this use the bit-by-bit loop, which is faster than a division for
/// few bits. 4 was the best of 0, 4, 6, 8, 10, 12 and "always" on the files measured.
const DIRECT_LOOP_MAX: u32 = 4;
/// Leading bits of a plain literal decoded with a branch: in text they are nearly constant.
const LIT_BRANCH_BITS: u32 = 2;
/// Matches at least this far back are not copied when they are decoded but kept pending
/// (see `decode_padded`). Their sources are usually outside the caches; nearer ones are in
/// cache, and copying those at once is faster.
const DEFER_MIN_DIST: usize = 1 << 20;
/// `NEXT[2 * p + bit]` is the counter `p` after decoding `bit`.
///
/// The select-based steps update their counter from this table instead of computing both
/// updates and selecting one: on recent Intel cores the shifts and conditional moves of the
/// arithmetic form compete for the same execution ports as the range coder's own, while a
/// load uses other ports.
static NEXT: [u16; 4096] = {
    let mut t = [0u16; 4096];
    let mut p = 0;
    while p < 2048 {
        t[2 * p] = (p + ((2048 - p) >> 5)) as u16;
        t[2 * p + 1] = (p - (p >> 5)) as u16;
        p += 1;
    }
    t
};

/// The counter `p` after decoding `one`, read from [`NEXT`]. Equal to the arithmetic update
/// for every `p < 2048`, the only values a counter of a valid model takes; the index is
/// masked so that a corrupt model cannot read outside the table.
/// With the feature `arith-update` it is computed instead.
#[inline(always)]
fn next_prob(p: u32, one: bool) -> u32 {
    if cfg!(feature = "arith-update") {
        return select_unpredictable(one, p.wrapping_sub(p >> 5), p.wrapping_add(2048u32.wrapping_sub(p) >> 5));
    }
    // SAFETY: the index is below 4096, the length of `NEXT`.
    unsafe { *NEXT.as_ptr().add((2 * p as usize + one as usize) & 4095) as u32 }
}

/// Levels of the length trees decoded by select although the trees are branchy (`BRANCHY`):
/// bits 0..3 are the levels of the low tree, 3..6 of the mid tree, 6..14 of the high tree,
/// root first. One mask for the match length coder and one for the rep length coder.
///
/// A branch per bit wins where the bit is predictable and loses where it is not (a
/// misprediction costs far more than a select). The levels below are those whose bits are
/// often mispredicted on real files, confirmed by timing; roots stay branches, as their
/// outcome is what makes the level below predictable. See docs/strategies.md.
pub(crate) const LEN_SEL_MATCH: u32 = 0b111_000;
pub(crate) const LEN_SEL_REP: u32 = 0b000_110;
/// Constants of the matched-literal steps, by match byte: for step `k` (0 is the top bit),
/// entry `k` is the offset of the next step's counters if this bit is decoded as 0 and the
/// literal still equals the match byte so far (0x100 plus the next match bit times 0x100
/// when this match bit is 0, else 0), entry `8 + k` the same for a decoded 1, and entry
/// `16 + k` is 0xFFFF when this match bit is 0. Loading them is cheaper than deriving them
/// with shifts, for the same reason as [`NEXT`].
static MATCHED: [[u16; 24]; 256] = {
    let mut t = [[0u16; 24]; 256];
    let mut mb = 0;
    while mb < 256 {
        let mut k = 0;
        while k < 8 {
            let bit = (mb >> (7 - k)) & 1;
            let next = ((mb << 1) >> (7 - k)) & 1;
            let ahead = (0x100 + (next << 8)) as u16;
            t[mb][k] = if bit == 0 { ahead } else { 0 };
            t[mb][8 + k] = if bit == 1 { ahead } else { 0 };
            t[mb][16 + k] = if bit == 0 { 0xFFFF } else { 0 };
            k += 1;
        }
        mb += 1;
    }
    t
};
const K_LIT: u32 = 1;
const K_LEN: u32 = 2;
const K_SLOT: u32 = 4;
const K_LOW: u32 = 8;
const TOP: u32 = 1 << 24;

/// Everything an LZMA chunk inherits except the window.
#[derive(Clone, PartialEq, Eq)]
pub struct Model {
    /// All probability counters, laid out as the constants above.
    pub probs: Box<[u16]>,
    pub state: u8,
    pub reps: [u32; 4],
    lc: u32,
    lp_mask: u32,
    pos_mask: u32,
}

impl Model {
    /// A freshly reset model for the given `lc/lp/pb` byte.
    pub fn new(props: u8) -> Result<Self> {
        if props > 4 * 45 + 4 * 9 + 8 {
            return Err(Error::Corrupt("LZMA properties byte out of range"));
        }
        let pb = (props / 45) as u32;
        let lp = (props % 45 / 9) as u32;
        let lc = (props % 9) as u32;
        if lc + lp > 4 {
            return Err(Error::Corrupt("lc + lp exceeds 4"));
        }
        Ok(Self {
            probs: vec![PROB_INIT; LITERAL + (LIT_CODER << (lc + lp)) + PRELOAD_PAD].into_boxed_slice(),
            state: 0,
            reps: [0; 4],
            lc,
            lp_mask: (1 << lp) - 1,
            pos_mask: (1 << pb) - 1,
        })
    }

    /// State reset: counters, `state` and reps back to their initial values.
    pub fn reset(&mut self) {
        self.probs.fill(PROB_INIT);
        self.state = 0;
        self.reps = [0; 4];
    }

    /// True for `lc = 3, lp = 0, pb = 2`.
    pub fn is_lc3_lp0_pb2(&self) -> bool {
        (self.lc, self.lp_mask, self.pos_mask) == (3, 0, 3)
    }
}

/// Asks the CPU to start loading the cache line at `p`. Never faults, whatever `p` is.
#[inline(always)]
fn prefetch(p: *const u8) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a prefetch is a hint; it does not access memory architecturally.
    unsafe {
        core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(p.cast());
    }
    #[cfg(all(target_arch = "x86", target_feature = "sse"))]
    // SAFETY: as above; the instruction is part of SSE, which this build requires.
    unsafe {
        core::arch::x86::_mm_prefetch::<{ core::arch::x86::_MM_HINT_T0 }>(p.cast());
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `prfm` is a hint that never faults; nothing is read or written through `p`.
    unsafe {
        core::arch::asm!("prfm pldl1keep, [{p}]", p = in(reg) p as usize, options(nomem, nostack, preserves_flags));
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", all(target_arch = "x86", target_feature = "sse"))))]
    let _ = p;
}

/// The range decoder, over a padded input.
///
/// With the feature `split-range` it also carries `hi = range >> 11`, so that the range after
/// a 1 bit is one multiply-subtract (see `mul_sub`). The values are the same.
struct Rc<'a> {
    range: u32,
    /// `range >> 11`, whenever a method returns.
    #[cfg(feature = "split-range")]
    hi: u32,
    code: u32,
    /// Next input byte. Always inside the padded input (see `normalize`).
    ptr: *const u8,
    /// End of the payload (start of the padding).
    end: *const u8,
    _inp: PhantomData<&'a [u8]>,
}

/// `range - hi * p`, the range after a 1 bit, as one `msub` on AArch64 (the compiler would
/// subtract the bound instead).
#[cfg(feature = "split-range")]
#[inline(always)]
fn mul_sub(range: u32, hi: u32, p: u32) -> u32 {
    #[cfg(target_arch = "aarch64")]
    {
        let r: u32;
        // SAFETY: one arithmetic instruction on registers.
        unsafe {
            core::arch::asm!(
                "msub {r:w}, {h:w}, {p:w}, {a:w}",
                h = in(reg) hi,
                p = in(reg) p,
                a = in(reg) range,
                r = lateout(reg) r,
                options(pure, nomem, nostack, preserves_flags),
            );
        }
        r
    }
    #[cfg(not(target_arch = "aarch64"))]
    range.wrapping_sub(hi.wrapping_mul(p))
}

/// For a bit with counter `p`: `(bound, rest, bound >> 11, rest >> 11)`, where `rest` is the
/// range after a 1 bit. In assembly on AArch64, as [`mul_sub`].
#[cfg(feature = "split-range")]
#[inline(always)]
fn both_arms(range: u32, hi: u32, p: u32) -> (u32, u32, u32, u32) {
    #[cfg(target_arch = "aarch64")]
    {
        let (bound, rest, bound_hi, rest_hi): (u32, u32, u32, u32);
        // SAFETY: arithmetic on registers only.
        unsafe {
            core::arch::asm!(
                "mul {b:w}, {h:w}, {p:w}",
                "msub {r:w}, {h:w}, {p:w}, {a:w}",
                "lsr {bh:w}, {b:w}, #11",
                "lsr {rh:w}, {r:w}, #11",
                h = in(reg) hi,
                p = in(reg) p,
                a = in(reg) range,
                // `bound` is written while the inputs are still needed; the others are not.
                b = out(reg) bound,
                r = lateout(reg) rest,
                bh = lateout(reg) bound_hi,
                rh = lateout(reg) rest_hi,
                options(pure, nomem, nostack, preserves_flags),
            );
        }
        (bound, rest, bound_hi, rest_hi)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let bound = hi.wrapping_mul(p);
        let rest = range.wrapping_sub(bound);
        (bound, rest, bound >> 11, rest >> 11)
    }
}

/// The arithmetic of one modelled bit, in the plain form (see [`Rc`]). The counter and the
/// normalisation are the caller's.
#[cfg(not(feature = "split-range"))]
impl Rc<'_> {
    /// The bound of a bit with counter `p`.
    #[inline(always)]
    fn bound(&self, p: u32) -> u32 {
        (self.range >> 11) * p
    }

    /// [`bound`](Self::bound) for a counter that is still in memory.
    #[inline(always)]
    fn bound_at(&self, p: &u16) -> u32 {
        (self.range >> 11) * (*p as u32)
    }

    /// Takes the bit as 0 (`code < bound`).
    #[inline(always)]
    fn zero(&mut self, bound: u32) {
        self.range = bound;
    }

    /// Takes the bit as 1 (`code >= bound`).
    #[inline(always)]
    fn one(&mut self, bound: u32, _p: u32) {
        self.range -= bound;
        self.code -= bound;
    }

    /// Decodes the bit without a branch on its value.
    #[inline(always)]
    fn select(&mut self, p: u32) -> bool {
        let bound = (self.range >> 11) * p;
        let one = self.code >= bound;
        self.range = select_unpredictable(one, self.range.wrapping_sub(bound), bound);
        self.code = select_unpredictable(one, self.code.wrapping_sub(bound), self.code);
        one
    }

    /// Called after `range` was written directly.
    #[inline(always)]
    fn sync(&mut self) {}
}

/// The arithmetic of one modelled bit, in the split form (see [`Rc`]).
#[cfg(feature = "split-range")]
impl Rc<'_> {
    /// The bound of a bit with counter `p`.
    #[inline(always)]
    fn bound(&self, p: u32) -> u32 {
        debug_assert!(self.hi == self.range >> 11);
        self.hi.wrapping_mul(p)
    }

    /// [`bound`](Self::bound) for a counter that is still in memory.
    #[inline(always)]
    fn bound_at(&self, p: &u16) -> u32 {
        self.bound(*p as u32)
    }

    /// Takes the bit as 0 (`code < bound`).
    #[inline(always)]
    fn zero(&mut self, bound: u32) {
        self.range = bound;
        self.hi = bound >> 11;
    }

    /// Takes the bit as 1 (`code >= bound`).
    #[inline(always)]
    fn one(&mut self, bound: u32, p: u32) {
        self.range = mul_sub(self.range, self.hi, p);
        self.hi = self.range >> 11;
        self.code = self.code.wrapping_sub(bound);
    }

    /// Decodes the bit without a branch on its value.
    #[inline(always)]
    fn select(&mut self, p: u32) -> bool {
        debug_assert!(self.hi == self.range >> 11);
        let (bound, rest, bound_hi, rest_hi) = both_arms(self.range, self.hi, p);
        let one = self.code >= bound;
        self.range = select_unpredictable(one, rest, bound);
        self.hi = select_unpredictable(one, rest_hi, bound_hi);
        self.code = select_unpredictable(one, self.code.wrapping_sub(bound), self.code);
        one
    }

    /// Called after `range` was written directly: brings `hi` up to date.
    #[inline(always)]
    fn sync(&mut self) {
        self.hi = self.range >> 11;
    }
}

impl<'a> Rc<'a> {
    /// A decoder in the given state whose next input byte is at `ptr`; `end` is the end of
    /// the payload.
    #[inline(always)]
    fn new(range: u32, code: u32, ptr: *const u8, end: *const u8) -> Self {
        Self {
            range,
            #[cfg(feature = "split-range")]
            hi: range >> 11,
            code,
            ptr,
            end,
            _inp: PhantomData,
        }
    }

    #[inline(always)]
    fn normalize(&mut self) {
        if self.range < TOP {
            // `(range << 8) >> 11`, without waiting for the shift below.
            #[cfg(feature = "split-range")]
            {
                self.hi = self.range >> 3;
            }
            self.range <<= 8;
            // SAFETY: the input is the chunk payload followed by `INPUT_PAD` readable bytes. The
            // main loop checks `ptr <= end` before every symbol, and one symbol reads fewer
            // than `INPUT_PAD` bytes, so `ptr` stays inside the input. Reading into the
            // padding still advances `ptr`, which the end-of-chunk check rejects.
            let b = unsafe { *self.ptr };
            self.code = (self.code << 8) | b as u32;
            self.ptr = unsafe { self.ptr.add(1) };
        }
    }

    /// Decodes one bit with a branch on its value. Used where the bit is usually predictable
    /// (symbol kind, length choice).
    #[inline(always)]
    fn bit(&mut self, probs: &mut [u16], idx: usize) -> u32 {
        self.normalize();
        debug_assert!(idx < probs.len());
        // SAFETY: every index passed in is built from constants and values bounded by the
        // model's own masks (`state < 12`, `pos_state < 16`, tree symbols below their limit,
        // literal context below `1 << (lc + lp)`), all inside the `probs` allocation.
        let p = unsafe { probs.get_unchecked_mut(idx) };
        let bound = self.bound_at(p);
        if self.code < bound {
            self.zero(bound);
            *p += (2048 - *p) >> 5;
            0
        } else {
            self.one(bound, *p as u32);
            *p -= *p >> 5;
            1
        }
    }

    /// One step of a bit tree with the current node's counter already loaded in `pv`: loads
    /// both children before the bit is known, decodes the bit without branching on it, and
    /// selects the child. Taking the load off the bit-to-bit chain is what makes trees fast.
    /// `node` points at the tree's counter 0, so the children are one indexed load away from
    /// `sym`.
    ///
    /// SAFETY: `node + 2 * sym + 1` must be inside the model.
    #[inline(always)]
    unsafe fn step(&mut self, node: *mut u16, sym: &mut usize, pv: &mut u32, kind: u32) -> u32 {
        let kids = node.add(2 * *sym);
        let c0 = *kids as u32;
        let c1 = *kids.add(1) as u32;
        self.normalize();
        let p = *pv;
        if BRANCHY & kind != 0 {
            let bound = self.bound(p);
            let one = self.code >= bound;
            if one {
                self.one(bound, p);
                *node.add(*sym) = (p - (p >> 5)) as u16;
                *sym = 2 * *sym + 1;
                *pv = c1;
            } else {
                self.zero(bound);
                *node.add(*sym) = (p + ((2048 - p) >> 5)) as u16;
                *sym *= 2;
                *pv = c0;
            }
            return one as u32;
        }
        let one = self.select(p);
        *node.add(*sym) = next_prob(p, one) as u16;
        *sym = 2 * *sym + one as usize;
        *pv = select_unpredictable(one, c1, c0);
        one as u32
    }

    /// Plain literal at coder `base`, whose root counter value `root` is already loaded.
    ///
    /// The next literal's coder depends on the top `lc <= 4` bits of this byte, which are
    /// known after four steps. Its root counter is loaded then, so that a literal directly
    /// after this one does not wait for it. Returns the byte (with bit 8 set), the index of
    /// that coder and its root counter. `next_pos_ctx` is the position part of the next
    /// literal's context, already shifted by `lc`.
    ///
    /// SAFETY: `lc <= 4`, and `base + 0x200` and every literal coder must be inside `probs`.
    #[inline(always)]
    unsafe fn literal(
        &mut self,
        probs: *mut u16,
        base: usize,
        root: u32,
        next_pos_ctx: u32,
        lc: u32,
    ) -> (u32, usize, u32) {
        let node = probs.add(base);
        let mut sym = 1usize;
        let mut pv = root;
        for i in 0..4 {
            let kind = if i < LIT_BRANCH_BITS { K_LEN } else { K_LIT };
            self.step(node, &mut sym, &mut pv, kind);
        }
        // No step of this literal writes a root counter after this point, so loading the
        // next one here reads the same value as loading it after the literal.
        let hi = (sym & 15) as u32;
        let next_base = LITERAL + LIT_CODER * (next_pos_ctx + (hi >> (4 - lc))) as usize;
        let next_root = *probs.add(next_base + 1) as u32;
        for _ in 0..4 {
            self.step(node, &mut sym, &mut pv, K_LIT);
        }
        (sym as u32, next_base, next_root)
    }

    /// Bit tree with `1 << bits` leaves rooted at `base`; returns the symbol including its
    /// top bit. Child preloading reads up to `base + (2 << bits) - 1`, which every caller
    /// keeps inside `probs` (each tree is followed by further counters).
    #[inline(always)]
    fn tree(&mut self, probs: &mut [u16], base: usize, bits: u32, kind: u32) -> u32 {
        self.tree_sel(probs, base, bits, kind, 0)
    }

    /// As [`tree`](Self::tree); the levels whose bit is set in `sel` (bit 0: the root) are
    /// decoded by select whatever `kind` says.
    #[inline(always)]
    fn tree_sel(&mut self, probs: &mut [u16], base: usize, bits: u32, kind: u32, sel: u32) -> u32 {
        assert!(base + (2usize << bits) <= probs.len());
        let mut sym = 1usize;
        // SAFETY: nodes are below `1 << bits` and their children below `2 << bits`, inside
        // `probs` by the assertion above.
        unsafe {
            let node = probs.as_mut_ptr().add(base);
            let mut pv = *node.add(1) as u32;
            for i in 0..bits {
                let k = if (sel >> i) & 1 != 0 { 0 } else { kind };
                self.step(node, &mut sym, &mut pv, k);
            }
        }
        sym as u32
    }

    /// Reverse bit tree: adds the decoded bits, least significant first, to `dest`.
    #[inline(always)]
    fn tree_rev(
        &mut self,
        probs: &mut [u16],
        base: usize,
        bits: u32,
        dest: &mut u32,
    ) {
        assert!(base + (2usize << bits) <= probs.len());
        let mut sym = 1usize;
        // SAFETY: as in `tree`.
        unsafe {
            let node = probs.as_mut_ptr().add(base);
            let mut pv = *node.add(1) as u32;
            for i in 0..bits {
                let b = self.step(node, &mut sym, &mut pv, K_LOW);
                *dest += b << i;
            }
        }
    }

    /// Decodes `n` (1..=26) equiprobable bits one at a time, appending them to `dest`.
    #[inline(always)]
    fn direct_loop(&mut self, mut dest: u32, n: u32) -> u32 {
        for _ in 0..n {
            self.normalize();
            self.range >>= 1;
            let one = self.code >= self.range;
            self.code = select_unpredictable(one, self.code.wrapping_sub(self.range), self.code);
            dest = (dest << 1) | one as u32;
        }
        self.sync();
        dest
    }

    /// Decodes `n` (1..=26) equiprobable bits with one division instead of `n` dependent
    /// steps, appending them to `dest`. Same bits as [`direct_loop`](Self::direct_loop); the
    /// range coder is left as by the loop, or as by the loop and a normalisation (the caller
    /// must go on with a modelled bit, which normalises first: every direct-bit field of
    /// LZMA is followed by the four align bits).
    ///
    /// Each bit halves `range` and compares `code` with it, so the bits are the binary digits
    /// of a quotient `code / range`, except that some halvings drop a bit:
    ///
    /// * Once `range` has been below 2^24, every later halving is exact, because each
    ///   normalisation appends eight zero bits before they are shifted out.
    /// * Before that, `range >= 2^24` has arbitrary low bits, and the first `j` halvings
    ///   (until it drops below 2^24) truncate. With `R = range >> j` and `L` the low `j`
    ///   bits, threshold `i` is `R << (j - i)` plus `L >> i`.
    ///
    /// Let `m = n - j`, `t` the number of bytes the bit-by-bit decoder would read,
    /// `X = code << 8t | next t bytes`, and `D = R << (8t - m)` (the final range). The value
    /// `V` (its top `j` bits being `v`) satisfies `X - (eps(v) << 8t) = V * D + rest` with
    /// `0 <= rest < D`, where `eps(v) < 2^j` sums `L >> i` over the set bits of `v`, and
    /// `rest` is the new `code`. [`direct_division`](Self::direct_division) finds `V` and
    /// `rest` from one division; whenever its checks do not hold (corrupt input, or an
    /// estimate that is off by more than it corrects), the bit-by-bit path runs.
    #[inline(always)]
    fn direct(&mut self, dest: u32, n: u32) -> u32 {
        if n <= DIRECT_LOOP_MAX {
            return self.direct_loop(dest, n);
        }
        self.direct_division(dest, n)
    }

    /// The division form of [`direct`](Self::direct), for any `n` in 1..=26, followed by a
    /// normalisation: the state it leaves is the one after `direct_loop` and
    /// [`normalize`](Self::normalize). The next modelled bit normalises first anyway, so the
    /// extra normalisation changes nothing, and here it costs no branch.
    ///
    /// The division starts at once on `code` and `range`: `q = (code << 32 | next 4 bytes) /
    /// range` (the quotient fits 32 bits because `code < range`), and `v = q >> (32 - n)`
    /// estimates all `n` bits. Dividing by `range` including its low bits `L` stands in for
    /// the truncation `eps` above, so the estimate is the true value or one below it (more
    /// often as `n` grows), never above. While the division runs, `t`, `D`, `X` and the seven
    /// possible terms of `eps` are computed: the bit decoded `i`-th is bit `32 - i` of `q`
    /// and contributes `L >> i` (nothing from the eighth bit on, as `L < 2^8`). Then
    /// `rest = X - v * D - (eps << 8t)`.
    ///
    /// The estimate is accepted when `0 <= rest < D`. That is sufficient: a threshold is at
    /// least the sum of all later thresholds plus the final range, so if `v` and the true
    /// value first differed at some bit, `rest` would be negative (true bit 0) or at least `D`
    /// (true bit 1). Otherwise `v + 1` is tried, if that leaves the bits `eps` was computed
    /// from unchanged, and then the bit-by-bit path.
    #[inline(always)]
    fn direct_division(&mut self, dest: u32, n: u32) -> u32 {
        debug_assert!((1..=26).contains(&n));
        let (range, code) = (self.range, self.code);
        // Never true for a valid stream; guards the division.
        if code >= range || range < (1 << 16) {
            return self.direct_loop(dest, n);
        }
        // SAFETY: as in `normalize`, `ptr` is at most 48 bytes past the payload, and the
        // padding is 64 bytes.
        let next = u64::from_be_bytes(unsafe { self.ptr.cast::<[u8; 8]>().read_unaligned() });
        // At most 15, as `range >= 2^16`.
        let lz = range.leading_zeros();
        // `L`: the low bits of `range` that the first halvings drop. There are
        // `j = min(8 - lz, n)` of them, none once `range < 2^24`.
        let l = range & (0xFF >> lz) & ((1 << n) - 1);
        // `8t`, at most 40, with `t` the bytes read by the `n` bits and by the normalisation
        // after them: `range` ends with its top bit at `31 - lz - n + 8t >= 24`.
        let t8 = (n + lz) & 0x38;
        let x = ((code as u64) << t8) | ((next >> 1) >> (63 - t8));
        // `(range >> j) << (8t - (n - j))`: exact, as `range - l` ends in `j` zero bits.
        let d = (((range - l) as u64) << (t8 + 32 - n)) >> 32;
        let (mut v, mut rest) = direct_tail(range, code, (next >> 32) as u32, 32 - n, d, x, (l as u64) << t8, !0u64 << t8);
        if rest >= d {
            v += 1;
            rest = rest.wrapping_sub(d);
            if rest >= d || (v ^ (v - 1)) >> n.saturating_sub(7) != 0 {
                return self.direct_loop(dest, n);
            }
        }
        self.code = rest as u32;
        self.range = d as u32;
        self.sync();
        // SAFETY: `8t <= 40`, inside the 8 bytes just read.
        self.ptr = unsafe { self.ptr.add((t8 >> 3) as usize) };
        (dest << n) | v
    }

    #[inline(always)]
    fn len(&mut self, probs: &mut [u16], coder: usize, pos_state: usize, sel: u32) -> (usize, usize) {
        // The second value is the distance-slot coder, `min(len - 2, 3)`, a constant for the
        // mid and high trees so that it does not wait for the last length bit.
        if self.bit(probs, coder) == 0 {
            let l = (self.tree_sel(probs, coder + LEN_LOW + pos_state * 8, 3, K_LEN, sel & 7) - 8) as usize;
            (2 + l, l.min(3))
        } else if self.bit(probs, coder + LEN_CHOICE2) == 0 {
            (10 + (self.tree_sel(probs, coder + LEN_MID + pos_state * 8, 3, K_LEN, (sel >> 3) & 7) - 8) as usize, 3)
        } else {
            (18 + (self.tree_sel(probs, coder + LEN_HIGH, 8, K_LEN, sel >> 6) - 256) as usize, 3)
        }
    }
}

/// The part of [`Rc::direct_division`] that waits for the division. With
/// `q = (code << 32 | lo) / range` (the caller guarantees `code < range`), returns
/// `v = q >> sh` and `x - v * d - sum over i in 1..=7 of ((l >> i) & hm if bit 32 - i of q)`.
///
/// On x86-64 this is written in assembly: the compiler cannot emit the 64-by-32-bit `div`
/// (it emits a slower 64-bit division), and it turns the selection of the seven terms into
/// vector code that lengthens the dependency chain. Here the terms are independent
/// test-and-select pairs, prepared while the division runs. Other targets use
/// [`direct_tail_portable`], which computes the same values.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn direct_tail(range: u32, code: u32, lo: u32, sh: u32, d: u64, x: u64, l: u64, hm: u64) -> (u32, u64) {
    #[cfg(target_arch = "x86_64")]
    {
        let (v, rest): (u32, u64);
        // One term: `dst = bit of q (in edx) ? (l >> i) & hm : 0`, through the temporary `b`.
        macro_rules! term {
            ($dst:literal, $dst32:literal, $i:literal, $bit:literal) => {
                concat!(
                    "mov {b}, {l}\n", "shr {b}, ", $i, "\n", "and {b}, {hm}\n",
                    "xor ", $dst32, ", ", $dst32, "\n", "test edx, ", $bit, "\n", "cmovnz ", $dst, ", {b}"
                )
            };
        }
        // SAFETY: `code < range`, so the divisor is not zero and the quotient fits 32 bits
        // (no divide error). The block reads and writes registers only.
        unsafe {
            core::arch::asm!(
                "div {r:e}",
                "mov edx, eax",
                "shr eax, cl",
                "imul {d}, rax",
                term!("{a}", "{a:e}", "1", "0x80000000"),
                term!("rcx", "ecx", "2", "0x40000000"),
                "add {a}, rcx",
                term!("rcx", "ecx", "3", "0x20000000"),
                term!("{c}", "{c:e}", "4", "0x10000000"),
                "add rcx, {c}",
                "add {a}, rcx",
                term!("rcx", "ecx", "5", "0x08000000"),
                term!("{c}", "{c:e}", "6", "0x04000000"),
                "add rcx, {c}",
                term!("{c}", "{c:e}", "7", "0x02000000"),
                "sub {x}, {c}",
                "sub {x}, rcx",
                "sub {x}, {a}",
                "sub {x}, {d}",
                r = in(reg) range,
                inout("eax") lo => v,
                inout("edx") code => _,
                inout("rcx") sh as u64 => _,
                d = inout(reg) d => _,
                x = inout(reg) x => rest,
                l = in(reg) l,
                hm = in(reg) hm,
                a = out(reg) _,
                b = out(reg) _,
                c = out(reg) _,
                options(pure, nomem, nostack),
            );
        }
        (v, rest)
    }
    #[cfg(not(target_arch = "x86_64"))]
    direct_tail_portable(range, code, lo, sh, d, x, l, hm)
}

/// The plain form of [`direct_tail`], used on targets other than x86-64 (and compared with
/// the assembly form in the tests).
#[cfg_attr(target_arch = "x86_64", allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn direct_tail_portable(range: u32, code: u32, lo: u32, sh: u32, d: u64, x: u64, l: u64, hm: u64) -> (u32, u64) {
    let q = ((((code as u64) << 32) | lo as u64) / range as u64) as u32;
    let v = q >> sh;
    let mut rest = x.wrapping_sub(v as u64 * d);
    for i in 1..=7 {
        let set = ((q >> (32 - i)) & 1) as u64;
        rest = rest.wrapping_sub((l >> i) & hm & set.wrapping_neg());
    }
    (v, rest)
}

/// Where the chunk sits in the window.
#[derive(Debug, Clone, Copy)]
pub struct Span {
    /// Index in the buffer of the chunk's first output byte.
    pub start: usize,
    /// Number of bytes the chunk outputs.
    pub len: usize,
    /// Valid history bytes immediately before `start` (already capped at the dictionary size).
    pub history: usize,
    /// Dictionary size: the largest distance a match may reach.
    pub dict_size: usize,
    /// Output position of `start` since the last dictionary reset (only its low bits matter).
    pub position: u32,
}

/// Decodes one LZMA chunk whose compressed payload is `input[..payload_len]`, writing exactly
/// `span.len` bytes at `buf[span.start..]`. If at least [`INPUT_PAD`] bytes follow the payload
/// (whatever they are), it is decoded in place; otherwise it is first copied and padded. On
/// success the model holds the exit state; on error the model and the output span are left in
/// an unspecified (but safe) state.
pub fn decode_chunk_in(
    model: &mut Model,
    input: &[u8],
    payload_len: usize,
    buf: &mut [u8],
    span: Span,
) -> Result<()> {
    let mut pos = span.start;
    decode_inner(model, input, payload_len.min(input.len()), buf, span, &mut pos, None)
}

/// Shows a chunk's output to `sink` while it is decoded, every `size` bytes or a little more,
/// while the bytes are still in cache.
pub struct Pieces<'a> {
    pub size: usize,
    /// Index in the window of the first output byte not given to `sink` yet.
    pub handed: usize,
    pub sink: &'a mut dyn FnMut(&[u8]),
}

/// As [`decode_chunk_in`], showing the output to `pieces.sink` in pieces. On a corrupt chunk
/// the sink may have seen wrong bytes.
pub fn decode_chunk_in_pieces(
    model: &mut Model,
    input: &[u8],
    payload_len: usize,
    buf: &mut [u8],
    span: Span,
    pieces: &mut Pieces<'_>,
) -> Result<()> {
    let mut pos = span.start;
    decode_inner(model, input, payload_len.min(input.len()), buf, span, &mut pos, Some(pieces))
}

fn decode_inner(
    model: &mut Model,
    input: &[u8],
    payload_len: usize,
    buf: &mut [u8],
    span: Span,
    pos_out: &mut usize,
    pieces: Option<&mut Pieces<'_>>,
) -> Result<()> {
    if payload_len < 5 {
        return Err(Error::Corrupt("LZMA chunk shorter than the range coder header"));
    }
    if input[0] != 0 {
        return Err(Error::Corrupt("range coder does not start with a zero byte"));
    }
    let end = span.start + span.len;
    if end > buf.len() || span.history > span.start {
        return Err(Error::Corrupt("chunk span outside the window"));
    }
    if input.len() >= payload_len + INPUT_PAD {
        // The usual `lc/lp/pb` get a copy of the decoder with those values as constants.
        if (model.lc, model.lp_mask, model.pos_mask) == (3, 0, 3) {
            // A separate copy of the loop for pieces, so whole chunks keep one without stops.
            if pieces.is_some() {
                return decode_padded::<Chunk, true, NoFar, true>(model, input, payload_len, buf, span, pos_out, Chunk, NoFar, pieces);
            }
            return decode_padded::<Chunk, true, NoFar, false>(model, input, payload_len, buf, span, pos_out, Chunk, NoFar, None);
        }
        // Other settings are decoded whole, without calling the sink.
        return decode_padded::<Chunk, false, NoFar, false>(model, input, payload_len, buf, span, pos_out, Chunk, NoFar, None);
    }
    thread_local! {
        static PADDED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }
    PADDED.with(|cell| {
        let mut padded = cell.borrow_mut();
        padded.clear();
        padded.extend_from_slice(&input[..payload_len]);
        padded.resize(payload_len + INPUT_PAD, 0);
        decode_padded::<Chunk, false, NoFar, false>(model, &padded, payload_len, buf, span, pos_out, Chunk, NoFar, None)
    })
}

/// What [`decode_padded`] decodes: an LZMA2 chunk or a piece of an LZMA1 stream.
trait Stream {
    /// True for LZMA1.
    const L1: bool;
    /// The LZMA1 state. Only called where `L1` is true.
    fn l1(&mut self) -> &mut Lzma1;
}

/// One LZMA2 chunk.
struct Chunk;

impl Stream for Chunk {
    const L1: bool = false;
    #[inline(always)]
    fn l1(&mut self) -> &mut Lzma1 {
        unreachable!("LZMA1 state of an LZMA2 chunk")
    }
}

impl Stream for &mut Lzma1 {
    const L1: bool = true;
    #[inline(always)]
    fn l1(&mut self) -> &mut Lzma1 {
        self
    }
}

/// What an LZMA1 stream carries from one piece to the next besides the [`Model`] and the
/// window: an LZMA1 stream is a single range-coded stream, cut wherever the input or the
/// output buffer ends.
#[derive(Debug, Clone)]
pub struct Lzma1 {
    /// Range coder state between two symbols (not normalised).
    pub range: u32,
    pub code: u32,
    /// Out: input bytes the call read, also when it fails. More than the `limit` given means
    /// that bytes after the limit were used.
    pub consumed: usize,
    /// Out: bytes of the last match that did not fit in the output piece. The caller copies
    /// them from distance `model.reps[0] + 1` before the next call.
    pub pend: usize,
    /// Out: the end marker was decoded, and the range coder normalised after it.
    pub eos: bool,
}

impl Lzma1 {
    /// The state after the five bytes that start a stream (`init[0]` must be 0, which the
    /// caller checks).
    pub fn new(init: [u8; 5]) -> Self {
        Self { range: u32::MAX, code: u32::from_be_bytes([init[1], init[2], init[3], init[4]]), consumed: 0, pend: 0, eos: false }
    }
}

/// Decodes a piece of an LZMA1 stream: symbols are decoded from `inp` into
/// `buf[span.start..]` until `span.len` bytes are written, or a symbol would start after
/// `inp[limit]`, or the end marker is decoded (`st.eos`). `inp[..limit + INPUT_PAD]` must be
/// readable; a symbol that starts at or before `limit` reads on past it (fewer than
/// [`INPUT_PAD`] bytes), so at the true end of the input the caller pads, and
/// `st.consumed > limit` then means the stream is truncated. A match that does not fit is
/// cut (`st.pend`). The write position reached is left in `pos_out`, also on error, and
/// `st.consumed` is always valid.
///
/// Not generic on purpose, as [`crate::block::BlockDecoder::decode_in_plain`].
pub fn decode_lzma1(
    model: &mut Model,
    st: &mut Lzma1,
    inp: &[u8],
    limit: usize,
    buf: &mut [u8],
    span: Span,
    pos_out: &mut usize,
) -> Result<()> {
    *pos_out = span.start;
    st.consumed = 0;
    if span.start + span.len > buf.len() || span.history > span.start {
        return Err(Error::Corrupt("chunk span outside the window"));
    }
    assert!(inp.len() >= limit + INPUT_PAD && st.pend == 0 && !st.eos);
    if (model.lc, model.lp_mask, model.pos_mask) == (3, 0, 3) {
        return decode_padded::<&mut Lzma1, true, NoFar, false>(model, inp, limit, buf, span, pos_out, st, NoFar, None);
    }
    decode_padded::<&mut Lzma1, false, NoFar, false>(model, inp, limit, buf, span, pos_out, st, NoFar, None)
}

/// Matches at least this long are copied by [`copy_long`].
const LONG_COPY: usize = 64;

/// Copies a match of `len` bytes from `dist` back to `buf[p..]`. The caller has checked that
/// the match lies inside the window: `1 <= dist <= p` and `p + len <= buf.len()`. Up to 31
/// bytes after the match may be written too.
#[inline(always)]
fn copy_match(buf: &mut [u8], p: usize, dist: usize, len: usize) {
    if len >= LONG_COPY && dist >= 32 && p + len + 32 <= buf.len() {
        return copy_long(buf, p, dist, len);
    }
    if dist >= 8 && p + len + 8 <= buf.len() {
        // Copy in 8-byte steps, possibly writing up to 7 bytes past the match. Those bytes
        // are not output yet, and `dist >= 8` means a step never reads what it writes.
        let mut done = 0;
        while done < len {
            // SAFETY: the source `p - dist + done ..+ 8` ends at or before `p + done`
            // (dist >= 8), the destination ends at or before `p + len + 8 <= buf.len()`,
            // and `dist <= p` keeps the source start non-negative.
            unsafe {
                let base = buf.as_mut_ptr();
                let word = base.add(p - dist + done).cast::<u64>().read_unaligned();
                base.add(p + done).cast::<u64>().write_unaligned(word);
            }
            done += 8;
        }
    } else if dist >= len {
        buf.copy_within(p - dist..p - dist + len, p);
    } else {
        copy_overlap(buf, p, dist, len);
    }
}

/// [`copy_match`] for a long match from 32 bytes back or more, in 32-byte steps that may write
/// up to 31 bytes past the match.
#[inline(never)]
fn copy_long(buf: &mut [u8], p: usize, dist: usize, len: usize) {
    debug_assert!(dist >= 32 && dist <= p && p + len + 32 <= buf.len());
    let mut done = 0;
    while done < len {
        // SAFETY: `32 <= dist <= p` and `p + len + 32 <= buf.len()`, so both 32 bytes are inside `buf`.
        unsafe {
            let base = buf.as_mut_ptr();
            let block = base.add(p - dist + done).cast::<[u8; 32]>().read_unaligned();
            base.add(p + done).cast::<[u8; 32]>().write_unaligned(block);
        }
        done += 32;
    }
}

/// [`copy_match`] for a match that overlaps its own output (`dist < len`). For `dist < 8` the
/// repeated pattern is built once in a word and stored a word at a time.
#[inline(never)]
fn copy_overlap(buf: &mut [u8], p: usize, dist: usize, len: usize) {
    if dist < 8 && p + len + 8 <= buf.len() {
        debug_assert!(dist >= 1 && dist <= p);
        // SAFETY: `dist <= p` and `p + len + 8 <= buf.len()`: the load and stores are inside `buf`.
        unsafe {
            let base = buf.as_mut_ptr();
            let mut pattern = u64::from_le(base.add(p - dist).cast::<u64>().read_unaligned());
            // Double the `dist` bytes until they fill the word; the period stays `dist`.
            pattern &= !0u64 >> (64 - 8 * dist);
            let mut have = dist;
            while have < 8 {
                pattern |= pattern << (8 * have);
                have *= 2;
            }
            let step = 8 - 8 % dist;
            let mut done = 0;
            while done < len {
                base.add(p + done).cast::<u64>().write_unaligned(pattern.to_le());
                done += step;
            }
        }
        return;
    }
    for i in p..p + len {
        buf[i] = buf[i - dist];
    }
}

/// [`copy_match`] for a pending (far) match. Kept out of line on purpose: this copy waits
/// for memory anyway, and inlining it at its call sites slows the decoding of files that
/// never defer a match.
#[inline(never)]
fn copy_pending(buf: &mut [u8], p: usize, dist: usize, len: usize) {
    copy_match(buf, p, dist, len)
}

/// `inp` is the payload (`payload_len` bytes) followed by at least `INPUT_PAD` readable bytes.
/// `FIXED` promises `lc = 3, lp = 0, pb = 2`.
///
/// `X` selects what is decoded: [`Chunk`] is one LZMA2 chunk (its own range coder, exactly
/// `span.len` bytes of output from exactly `payload_len` bytes of input). `&mut Lzma1` is a
/// piece of an LZMA1 stream, see [`decode_lzma1`]. Everything LZMA1 needs is behind
/// `X::L1`, a constant, so none of it is compiled into the LZMA2 instantiations; and
/// [`Chunk`] has no size, so it is not passed either.
///
/// Kept out of line: inlined into its caller, the loop measured slower (the register
/// allocation of this large function depends on its surroundings).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn decode_padded<X: Stream, const FIXED: bool, F: FarSrc, const PIECED: bool>(
    model: &mut Model,
    inp: &[u8],
    payload_len: usize,
    buf: &mut [u8],
    span: Span,
    pos_out: &mut usize,
    mut x: X,
    mut far: F,
    mut pieces: Option<&mut Pieces<'_>>,
) -> Result<()> {
    let end = span.start + span.len;
    // Where the symbol loop stops to hand a piece over (the chunk's end without pieces).
    let mut soft_end = end;
    if PIECED && !X::L1 {
        if let Some(p) = pieces.as_deref() {
            soft_end = end.min(span.start + p.size);
        }
    }
    // With a shadow (`F::ON`): its first byte, and the distance from which sources are read
    // from it.
    let (sh_ptr, far_min, sh_off, sh_mask) = far.view();
    // Matches from this distance on are kept pending. With a shadow that is used from
    // nearer than `DEFER_MIN_DIST`, from there: only a pending match is read from it.
    let defer_min = if F::ON { DEFER_MIN_DIST.min(far_min) } else { DEFER_MIN_DIST };
    let mut rc = if X::L1 {
        // The range coder goes on where the last piece left it.
        assert!(inp.len() >= payload_len + INPUT_PAD);
        let st = x.l1();
        Rc::new(st.range, st.code, inp.as_ptr(), inp[payload_len..].as_ptr())
    } else {
        assert!(payload_len >= 5 && inp.len() >= payload_len + INPUT_PAD);
        Rc::new(u32::MAX, u32::from_be_bytes([inp[1], inp[2], inp[3], inp[4]]), inp[5..].as_ptr(), inp[payload_len..].as_ptr())
    };
    let probs = &mut model.probs[..];
    let (lc, lp_mask, pos_mask) = if FIXED { (3, 0, 3) } else { (model.lc, model.lp_mask, model.pos_mask) };
    // Every literal coder, and the preloads past the last one, are inside `probs`.
    assert!(lc <= 4 && LITERAL + (LIT_CODER << (lc + lp_mask.count_ones())) + PRELOAD_PAD <= probs.len());
    if model.state as usize >= STATES {
        return Err(Error::Corrupt("invalid LZMA state"));
    }
    let mut state = model.state as usize;
    let [mut rep0, mut rep1, mut rep2, mut rep3] = model.reps;
    let mut pos = span.start;
    // Index of the oldest byte a match may reach, ignoring the dictionary size.
    let lo = span.start - span.history;
    // The last byte output (0 at the very start), kept in a register so that consecutive
    // literals do not wait for a store to be read back.
    let mut prev = if span.history == 0 { 0 } else { buf[span.start - 1] as u32 };
    // The byte at distance `rep0 + 1` from `pos`: the match byte of a literal after a match.
    // Kept up to date by every match, rep and short rep, so valid whenever
    // `state >= LIT_STATES` (and the distance is).
    let mut mb = 0u32;
    if state >= LIT_STATES && (rep0 as usize) < (pos - lo).min(span.dict_size) {
        mb = buf[pos - rep0 as usize - 1] as u32;
    }
    // A far match is not copied when it is decoded: the last `pend_len` bytes before `pos`
    // are then still unwritten and come from `pend_dist` back (`pend_len == 0`: nothing is
    // pending). The copy is made when the next symbol is a literal or a short rep or, if it
    // is another match, after that match has been decoded and its source prefetched.
    // Decoding a match needs no window bytes, so a copy that waits for memory no longer
    // holds back the match after it, and the waits of consecutive far matches overlap.
    let mut pend_len = 0usize;
    let mut pend_dist = 0usize;
    macro_rules! fail {
        ($msg:literal) => {{
            // Pending bytes are not written, so they do not count as produced.
            *pos_out = pos - pend_len;
            if X::L1 {
                // The caller tells truncated input from corrupt input by this.
                x.l1().consumed = rc.ptr as usize - inp.as_ptr() as usize;
            }
            return Err(Error::Corrupt($msg));
        }};
    }

    // One turn per piece of the output (see `Pieces`); a single turn without pieces.
    loop {
        'symbol: while pos < soft_end {
            if rc.ptr > rc.end {
                if X::L1 {
                    // The piece of input is used up: stop between two symbols.
                    break 'symbol;
                }
                fail!("chunk compressed size differs from the data consumed");
            }
            let mut out = (pos - span.start) as u32;
            let mut position = span.position.wrapping_add(out);
            let mut pos_state = (position & pos_mask) as usize;

            if rc.bit(probs, IS_MATCH + state * POS_STATES + pos_state) == 0 {
                let ctx = ((position & lp_mask) << lc) + (prev >> (8 - lc));
                let mut base = LITERAL + LIT_CODER * ctx as usize;
                let next_pos_ctx = (position.wrapping_add(1) & lp_mask) << lc;
                // The first literal of a run. `next_base` and `next_root` are the coder and root
                // counter of a literal that may follow it.
                let (mut byte, mut next_base, mut next_root);
                if state < LIT_STATES {
                    // SAFETY: the assertion before the loop.
                    unsafe {
                        let root = *probs.get_unchecked(base + 1) as u32;
                        (byte, next_base, next_root) = rc.literal(probs.as_mut_ptr(), base, root, next_pos_ctx, lc);
                    }
                } else {
                    if pend_len != 0 {
                        // This literal needs the pending bytes: the last one is its context and
                        // the one after the source is its match byte (`pend_dist` is `rep0 + 1`).
                        let pair = if F::ON {
                            // Copy and pair from the shadow if the source is far.
                            far.flush(buf, pos - pend_len, pend_dist, pend_len)
                        } else {
                            copy_pending(buf, pos - pend_len, pend_dist, pend_len);
                            // SAFETY: as for the load after a copy below.
                            u16::from_le(unsafe { buf.as_ptr().add(pos - pend_dist - 1).cast::<u16>().read_unaligned() }) as u32
                        };
                        pend_len = 0;
                        prev = pair & 0xFF;
                        mb = pair >> 8;
                        let ctx = ((position & lp_mask) << lc) + (prev >> (8 - lc));
                        base = LITERAL + LIT_CODER * ctx as usize;
                    }
                    if rep0 as usize >= (pos - lo).min(span.dict_size) {
                        fail!("match distance beyond the dictionary");
                    }
                    let match_byte = mb as usize;
                    // Matched literal: while the decoded bits equal the match byte's bits
                    // (`matching` is 0xFFFF), the counter is chosen by the next match bit; after
                    // the first difference it is a plain literal tree. Both possible next
                    // counters are loaded before the current bit is known. Their indices are
                    // `2 * sym (+ 1)` plus a term that is zero once the match is broken and is
                    // otherwise known from the match byte alone (read from `MATCHED`), so they
                    // are one AND and one ADD away from the previous bit: the loads must not
                    // delay the next step.
                    //
                    // SAFETY (all accesses below): a counter that is used has index
                    // `base + 0x100 + match bit + sym` or `base + sym` with `sym <= 0xFF`, below
                    // `base + 0x300`. The preloads of the last step use `sym <= 0x1FF`, so they
                    // stay below `base + 0x400`, inside `probs` by the assertion before the loop.
                    let mut sym = 1usize;
                    unsafe {
                        let node = probs.as_mut_ptr().add(base);
                        let mut matching = 0xFFFFusize;
                        let mut idx = 0x101 + ((match_byte >> 7) << 8);
                        let mut pv = *node.add(idx) as u32;
                        // SAFETY: `match_byte` is a byte, and a row has 24 entries.
                        let row = MATCHED.as_ptr().add(match_byte & 0xFF).cast::<u16>();
                        for k in 0..8usize {
                            let i0 = 2 * sym + (matching & *row.add(k) as usize);
                            let i1 = 2 * sym + 1 + (matching & *row.add(8 + k) as usize);
                            // 0xFFFF if this bit of the match byte is 0.
                            let zero = *row.add(16 + k) as usize;
                            let c0 = *node.add(i0) as u32;
                            let c1 = *node.add(i1) as u32;
                            rc.normalize();
                            let one = rc.select(pv);
                            *node.add(idx) = next_prob(pv, one) as u16;
                            sym = 2 * sym + one as usize;
                            matching = select_unpredictable(one, matching & !zero, matching & zero);
                            idx = select_unpredictable(one, i1, i0);
                            pv = select_unpredictable(one, c1, c0);
                        }
                    }
                    byte = sym as u32;
                    next_base = LITERAL + LIT_CODER * (next_pos_ctx + ((byte & 0xFF) >> (8 - lc))) as usize;
                    // SAFETY: the assertion before the loop.
                    next_root = unsafe { *probs.get_unchecked(next_base + 1) } as u32;
                }
                // The rest of the run: every further literal is a plain one (the state after a
                // literal is below `LIT_STATES`) whose root counter is loaded already.
                loop {
                    // SAFETY: `pos < end <= buf.len()`.
                    unsafe { *buf.get_unchecked_mut(pos) = byte as u8 };
                    // `prev` is not updated: a run ends in a match or the end of the chunk, and
                    // every match sets it.
                    pos += 1;
                    state = AFTER_LITERAL[state] as usize;
                    if pos >= end {
                        break 'symbol;
                    }
                    if rc.ptr > rc.end {
                        if X::L1 {
                            break 'symbol;
                        }
                        fail!("chunk compressed size differs from the data consumed");
                    }
                    out = (pos - span.start) as u32;
                    position = span.position.wrapping_add(out);
                    pos_state = (position & pos_mask) as usize;
                    if rc.bit(probs, IS_MATCH + state * POS_STATES + pos_state) != 0 {
                        break;
                    }
                    let next_pos_ctx = (position.wrapping_add(1) & lp_mask) << lc;
                    // SAFETY: the assertion before the loop.
                    (byte, next_base, next_root) = unsafe { rc.literal(probs.as_mut_ptr(), next_base, next_root, next_pos_ctx, lc) };
                }
            }

            let len;
            if rc.bit(probs, IS_REP + state) == 0 {
                rep3 = rep2;
                rep2 = rep1;
                rep1 = rep0;
                let dist_state;
                (len, dist_state) = rc.len(probs, MATCH_LEN, pos_state, LEN_SEL_MATCH);
                state = if state < LIT_STATES { 7 } else { 10 };
                let slot = rc.tree(probs, DIST_SLOT + dist_state * 64, 6, K_SLOT) - 64;
                if slot < 4 {
                    rep0 = slot;
                } else {
                    let limit = (slot >> 1) - 1;
                    rep0 = 2 + (slot & 1);
                    if slot < 14 {
                        rep0 <<= limit;
                        let base = DIST_SPECIAL + rep0 as usize - slot as usize - 1;
                        rc.tree_rev(probs, base, limit, &mut rep0);
                    } else {
                        rep0 = rc.direct(rep0, limit - 4) << 4;
                        // The distance is now known up to its low four bits, which take a
                        // while longer to decode. Far match sources are often not in cache, and
                        // the symbol after the match usually needs the copied bytes, so start
                        // fetching now: the line where the source starts and the line with the
                        // byte after its end.
                        if F::ON {
                            // The same two lines, in the shadow if the source will be read
                            // there (16 positions are 8 bytes; the shadow is a ring).
                            let q = pos.wrapping_sub(rep0 as usize + 16);
                            let in_shadow = rep0 as usize >= far_min;
                            let r = q.wrapping_add(sh_off) & sh_mask;
                            let first = select_unpredictable(in_shadow, sh_ptr.wrapping_add(r >> 1), buf.as_ptr().wrapping_add(q));
                            prefetch(first);
                            prefetch(first.wrapping_add(select_unpredictable(in_shadow, (16 + len) >> 1, 15 + len)));
                        } else {
                            let first = buf.as_ptr().wrapping_add(pos).wrapping_sub(rep0 as usize + 16);
                            prefetch(first);
                            prefetch(first.wrapping_add(15 + len));
                        }
                        rc.tree_rev(probs, DIST_ALIGN, 4, &mut rep0);
                        if X::L1 && rep0 == u32::MAX {
                            // End marker. No valid distance is this large, and only this branch
                            // can produce it. Nothing is output; the model is not used again.
                            x.l1().eos = true;
                            break 'symbol;
                        }
                    }
                }
            } else {
                if rc.bit(probs, IS_REP0 + state) == 0 {
                    if rc.bit(probs, IS_REP0_LONG + state * POS_STATES + pos_state) == 0 {
                        // Short rep: one byte from distance rep0.
                        if pend_len != 0 {
                            if F::ON {
                                far.flush(buf, pos - pend_len, pend_dist, pend_len);
                            } else {
                                copy_pending(buf, pos - pend_len, pend_dist, pend_len);
                            }
                            pend_len = 0;
                        }
                        if rep0 as usize >= (pos - lo).min(span.dict_size) {
                            fail!("match distance beyond the dictionary");
                        }
                        if F::ON && rep0 as usize + 1 >= far_min {
                            // A far source: the byte and the one after it from the shadow.
                            let pair = far.short_rep(buf, pos, rep0 as usize + 1);
                            prev = pair & 0xFF;
                            mb = pair >> 8;
                            pos += 1;
                        } else {
                            let b = buf[pos - rep0 as usize - 1];
                            buf[pos] = b;
                            prev = b as u32;
                            pos += 1;
                            mb = buf[pos - rep0 as usize - 1] as u32;
                        }
                        state = if state < LIT_STATES { 9 } else { 11 };
                        continue;
                    }
                } else {
                    let dist;
                    if rc.bit(probs, IS_REP1 + state) == 0 {
                        dist = rep1;
                    } else {
                        if rc.bit(probs, IS_REP2 + state) == 0 {
                            dist = rep2;
                        } else {
                            dist = rep3;
                            rep3 = rep2;
                        }
                        rep2 = rep1;
                    }
                    rep1 = rep0;
                    rep0 = dist;
                }
                state = if state < LIT_STATES { 8 } else { 11 };
                len = rc.len(probs, REP_LEN, pos_state, LEN_SEL_REP).0;
            }

            if rep0 as usize >= (pos - lo).min(span.dict_size) {
                fail!("match distance beyond the dictionary");
            }
            let mut len = len;
            if len > end - pos {
                if !X::L1 {
                    fail!("match runs past the end of the chunk");
                }
                // The match straddles the end of the piece: the part that fits is copied here,
                // the caller copies the rest (from distance `rep0`) before the next piece.
                x.l1().pend = len - (end - pos);
                len = end - pos;
            }
            let dist = rep0 as usize + 1;
            if pend_len != 0 {
                // The previous match is still pending and this one is decoded: copy it now.
                if F::ON {
                    far.flush(buf, pos - pend_len, pend_dist, pend_len);
                } else {
                    copy_pending(buf, pos - pend_len, pend_dist, pend_len);
                }
                pend_len = 0;
            }
            if dist >= defer_min {
                // `prev` and `mb` are read when the copy is made, if a literal needs them.
                pend_len = len;
                pend_dist = dist;
                pos += len;
                continue;
            }
            copy_match(buf, pos, dist, len);
            pos += len;
            // The last byte copied equals the byte `dist` before it, and the byte after that one
            // is the match byte of a literal that may follow: one load from the source gives
            // both, without waiting for the copy's stores to be read back.
            // SAFETY: the copy began at `pos - len`, where `dist <= pos - len - lo`, so
            // `pos - dist - 1 >= len - 1 >= 0`; the second byte is at `pos - dist < pos`.
            let pair = u16::from_le(unsafe { buf.as_ptr().add(pos - dist - 1).cast::<u16>().read_unaligned() }) as u32;
            prev = pair & 0xFF;
            mb = pair >> 8;
        }

        // Every pending copy is made at the end of a piece and of the chunk.
        if pend_len != 0 {
            let pair = if F::ON {
                far.flush(buf, pos - pend_len, pend_dist, pend_len)
            } else {
                copy_pending(buf, pos - pend_len, pend_dist, pend_len);
                // SAFETY: as for the load after a copy in the loop.
                u16::from_le(unsafe { buf.as_ptr().add(pos - pend_dist - 1).cast::<u16>().read_unaligned() }) as u32
            };
            pend_len = 0;
            prev = pair & 0xFF;
            mb = pair >> 8;
        }
        if !PIECED || X::L1 || pos >= end {
            break;
        }
        // The end of a piece: its bytes are final.
        let Some(p) = pieces.as_deref_mut() else { break };
        (p.sink)(&buf[p.handed..pos]);
        p.handed = pos;
        soft_end = end.min(pos + p.size);
    }
    *pos_out = pos;
    if X::L1 {
        let st = x.l1();
        if st.eos {
            // The byte the encoder flushed last may still be unread.
            rc.normalize();
        }
        st.range = rc.range;
        st.code = rc.code;
        st.consumed = rc.ptr as usize - inp.as_ptr() as usize;
        model.state = state as u8;
        model.reps = [rep0, rep1, rep2, rep3];
        return Ok(());
    }
    rc.normalize();
    if rc.ptr != rc.end {
        return Err(Error::Corrupt("chunk compressed size differs from the data consumed"));
    }
    if rc.code != 0 {
        return Err(Error::Corrupt("range coder not finished at the end of the chunk"));
    }
    model.state = state as u8;
    model.reps = [rep0, rep1, rep2, rep3];
    Ok(())
}


/// A packed shadow of the byte window for far match sources.
#[path = "shadow.rs"]
pub mod shadow;
use shadow::{FarSrc, NoFar};

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};

    /// The update table must equal the arithmetic update for every counter value.
    #[test]
    fn counter_table_matches_the_arithmetic() {
        for p in 0..2048u32 {
            assert_eq!(next_prob(p, false), p + ((2048 - p) >> 5));
            assert_eq!(next_prob(p, true), p - (p >> 5));
        }
        // Values no valid model holds stay inside the table.
        for p in [2048u32, 4095, 65535] {
            let _ = (next_prob(p, false), next_prob(p, true));
        }
        // The table itself, whichever form `next_prob` uses.
        for p in 0..2048usize {
            assert_eq!((NEXT[2 * p] as usize, NEXT[2 * p + 1] as usize), (p + ((2048 - p) >> 5), p - (p >> 5)));
        }
    }

    /// Every form of the match copy must give what a byte-by-byte copy gives.
    #[test]
    fn copies_match_the_byte_loop() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(3);
        for room in [0usize, 3, 8, 31, 32, 40] {
            for dist in 1..=40usize {
                for len in 1..=300usize {
                    let p = 48 + len % 5;
                    let mut got = vec![0u8; p + len + room];
                    rng.fill(&mut got[..]);
                    let mut want = got.clone();
                    for i in p..p + len {
                        want[i] = want[i - dist];
                    }
                    copy_match(&mut got, p, dist, len);
                    assert_eq!(got[..p + len], want[..p + len], "dist {dist} len {len} room {room}");
                }
            }
        }
    }

    /// The division form of direct-bit decoding must agree with the bit-by-bit form in the
    /// bits, the range, the code and the bytes consumed, from every state a valid stream can
    /// be in (`code < range` throughout).
    #[test]
    fn direct_bits_by_division_match_the_loop() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let mut checked = 0;
        for case in 0..400_000u32 {
            let mut inp = [0u8; 16 + INPUT_PAD];
            rng.fill(&mut inp[..16]);
            // Ranges the decoder can hold: normalised, or one step below (not yet normalised).
            let range: u32 = match case % 4 {
                0 => rng.random_range(1 << 16..1 << 24),
                1 => rng.random_range(1 << 24..=u32::MAX),
                2 => (rng.random_range(1u32 << 16..1 << 24)) << 8,
                _ => rng.random_range(1 << 24..1 << 25),
            };
            let code = if case % 7 == 0 { range - 1 - rng.random_range(0..range.min(300)) } else { rng.random_range(0..range) };
            let n = rng.random_range(1..=26);
            let new = |inp: &[u8]| Rc::new(range, code, inp.as_ptr(), inp[16..].as_ptr());

            // Reference: the plain loop, also checking that `code < range` holds throughout.
            let mut a = new(&inp);
            let mut bits = 0u32;
            let mut valid = true;
            for _ in 0..n {
                a.normalize();
                a.range >>= 1;
                let one = a.code >= a.range;
                if one {
                    a.code -= a.range;
                }
                valid &= a.code < a.range;
                bits = (bits << 1) | one as u32;
            }
            if !valid {
                continue;
            }
            // The division form also normalises, unless it falls back on the loop: compare
            // the two states after a normalisation.
            a.normalize();
            checked += 1;
            let mut b = new(&inp);
            let got = b.direct_division(1, n);
            b.normalize();
            assert_eq!(got, (1 << n) | bits, "bits, case {case}: range {range:#x} code {code:#x} n {n}");
            assert_eq!((b.range, b.code, b.ptr), (a.range, a.code, a.ptr), "state, case {case}: range {range:#x} code {code:#x} n {n}");
        }
        assert!(checked > 390_000);
    }

    /// In the split form, `hi` must be `range >> 11` between two operations.
    fn consistent(rc: &Rc) -> bool {
        rc.bound(1) == rc.range >> 11
    }

    /// Every operation of the range decoder must leave the state that the format's arithmetic,
    /// written out here, leaves: the bit, the range, the code and the bytes consumed.
    #[test]
    fn bit_steps_match_the_plain_arithmetic() {
        const LEN: usize = 1 << 14;
        let mut rng = rand::rngs::StdRng::seed_from_u64(13);
        let mut inp = vec![0u8; LEN + INPUT_PAD];
        let mut steps = 0u32;
        for round in 0..3000u32 {
            rng.fill(&mut inp[..LEN]);
            // As at the start of a chunk, or any state a decoder can be in between two symbols.
            let mut range: u32 = match round % 3 {
                0 => u32::MAX,
                1 => rng.random_range(1 << 24..=u32::MAX),
                _ => rng.random_range(1 << 16..1 << 24),
            };
            let mut code = rng.random_range(0..range);
            let mut at = 0usize;
            let mut rc = Rc::new(range, code, inp.as_ptr(), inp[LEN..].as_ptr());
            let normalize = |range: &mut u32, code: &mut u32, at: &mut usize| {
                if *range < TOP {
                    *range <<= 8;
                    *code = (*code << 8) | inp[*at] as u32;
                    *at += 1;
                }
            };
            for _ in 0..1500 {
                // Counters as a model holds them (31 to 2017), and the values at the edges.
                let p: u32 = match rng.random_range(0..16) {
                    0 => [0, 1, 31, 2017, 2047, 2048][rng.random_range(0..6)],
                    1..=8 => rng.random_range(31..=2017),
                    _ => rng.random_range(900..1200),
                };
                let kind = rng.random_range(0..10);
                if kind < 8 {
                    normalize(&mut range, &mut code, &mut at);
                    let bound = (range >> 11) * p;
                    let want = code >= bound;
                    if want {
                        range -= bound;
                        code -= bound;
                    } else {
                        range = bound;
                    }
                    rc.normalize();
                    let got = if kind < 4 {
                        rc.select(p)
                    } else {
                        let b = rc.bound(p);
                        assert_eq!(b, bound);
                        if rc.code < b {
                            rc.zero(b);
                            false
                        } else {
                            rc.one(b, p);
                            true
                        }
                    };
                    assert_eq!(got, want, "bit, round {round}");
                } else {
                    // Direct bits: by the loop, or by the division, which also normalises.
                    let n = if kind == 8 { rng.random_range(1..=4) } else { rng.random_range(1..=26) };
                    let mut bits = 1u32;
                    for _ in 0..n {
                        normalize(&mut range, &mut code, &mut at);
                        range >>= 1;
                        let one = code >= range;
                        if one {
                            code -= range;
                        }
                        bits = (bits << 1) | one as u32;
                    }
                    let got = if kind == 8 { rc.direct_loop(1, n) } else { rc.direct_division(1, n) };
                    assert_eq!(got, bits, "direct bits, round {round}");
                    assert!(consistent(&rc), "round {round}");
                    normalize(&mut range, &mut code, &mut at);
                    rc.normalize();
                }
                assert!(consistent(&rc), "round {round}");
                assert_eq!((rc.range, rc.code, rc.ptr as usize - inp.as_ptr() as usize), (range, code, at), "state, round {round}");
                steps += 1;
                // Decoding keeps `code < range`; a range of 0 cannot be left.
                assert!(code < range);
            }
            assert!(at < LEN);
        }
        assert_eq!(steps, 4_500_000);
    }

    /// A prefetch must be harmless whatever the address.
    #[test]
    fn prefetch_takes_any_address() {
        let x = [0u8; 64];
        for p in [std::ptr::null(), x.as_ptr(), usize::MAX as *const u8, 0x10 as *const u8, (1u64 << 47) as usize as *const u8] {
            prefetch(p);
            prefetch(p.wrapping_sub(1 << 30));
        }
        assert_eq!(x, [0u8; 64]);
    }

    /// On x86-64, the assembly form of the division tail must give the same values as the
    /// portable form used on other targets.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn division_tail_matches_the_portable_form() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(11);
        for _ in 0..1_000_000 {
            let range: u32 = rng.random_range(1 << 16..=u32::MAX);
            let code = rng.random_range(0..range);
            let (lo, sh) = (rng.random::<u32>(), rng.random_range(6..32));
            let (d, x, l) = (rng.random::<u64>() >> 8, rng.random::<u64>(), rng.random::<u64>() & 0xFF);
            let hm = !0u64 << rng.random_range(0..41);
            assert_eq!(
                direct_tail(range, code, lo, sh, d, x, l, hm),
                direct_tail_portable(range, code, lo, sh, d, x, l, hm),
                "range {range:#x} code {code:#x} lo {lo:#x} sh {sh}"
            );
        }
    }
}
