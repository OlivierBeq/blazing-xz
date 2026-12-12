//! Sequential decoder for one block's LZMA2 chunk chain, on a flat sliding window.
//!
//! The window is a single buffer: history sits immediately before the write position, so the
//! chunk decoder never wraps. When the buffer fills, the last `dict_size` bytes go back to
//! the front: by moving their pages where the system can do that, by copying otherwise
//! (see `winbuf.rs`).
//!
//! A large window whose history is made of few distinct byte values also gets a shadow: a
//! copy in 4-bit codes, from which far match sources are read (see [`crate::lzma::shadow`]).
//! It is created and dropped per file, from statistics of the output.

use crate::error::{Error, Result};
use crate::lzma::shadow::{self, Code, Far, Hash};
use crate::lzma::{decode_chunk_in, decode_chunk_in_pieces, Model, Pieces, Span, INPUT_PAD};
use crate::scan::{ChunkHeader, ChunkKind};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use crate::winbuf::WinBuf;

/// Largest output of a single chunk.
const CHUNK_MAX: usize = 1 << 21;

/// Output bytes after which [`BlockDecoder::decode_in_pieces`] shows them to its sink while
/// the chunk is still being decoded.
const PIECE: usize = 256 << 10;

/// What looks at the output of [`BlockDecoder::decode_in_pieces`].
pub type Sink<'a> = &'a mut dyn FnMut(&[u8]);

/// Output bytes after which the statistics for a shadow are first looked at (again at eight
/// times this). A switch for the tests, as are the other statics below.
#[doc(hidden)]
pub static SHADOW_PROBE: AtomicUsize = AtomicUsize::new(8 << 20);
/// Dictionaries below this get no shadow: they fit the caches as they are.
const SHADOW_MIN_DICT: usize = 32 << 20;
/// How the window is held (see `winbuf.rs`): 0 = in a `Vec`, sliding by copying;
/// 1 = mapped directly where that is possible, sliding by moving pages; 2 = mapped, sliding
/// by copying.
#[doc(hidden)]
pub static WIN_MODE: AtomicU8 = AtomicU8::new(1);
/// Bytes of history the statistics are taken from.
const SHADOW_SAMPLE: usize = 1 << 20;

/// When far match sources are read from a packed shadow of the byte window (see
/// [`crate::lzma::shadow`]): 0 = decided per file, 1 = never, 2 = always, as soon as there is
/// history.
#[doc(hidden)]
pub static SHADOW_MODE: AtomicU8 = AtomicU8::new(0);
/// Distance from which a match is read from the shadow (for a chunk longer than this, from
/// the chunk's length). Chosen by measurement.
#[doc(hidden)]
pub static SHADOW_MIN_DIST: AtomicUsize = AtomicUsize::new(1 << 20);
/// Shadows created, matches read from a shadow, and matches it handed back to the byte window.
#[doc(hidden)]
pub static SHADOW_SWITCHES: AtomicUsize = AtomicUsize::new(0);
#[doc(hidden)]
pub static SHADOW_SERVED: AtomicUsize = AtomicUsize::new(0);
#[doc(hidden)]
pub static SHADOW_FALLBACKS: AtomicUsize = AtomicUsize::new(0);
/// The shadow is created if at most one byte in this many is outside its code...
const SHADOW_ESC_ENTER: usize = 64;
/// ...or, where the vector forms of packing and expansion are not available (see
/// [`shadow::simd_available`]), one in this many: the portable forms pay only when far
/// matches are long and nearly all inside the code.
const SHADOW_ESC_ENTER_PORTABLE: usize = 2048;
/// ...and looked at again every this many output bytes: it is dropped if more than one far
/// match in `SHADOW_MAX_FALLBACK` went back to the byte window, or if fewer than one byte in
/// `SHADOW_MIN_USE` came from it.
const SHADOW_REVIEW: u64 = 16 << 20;
const SHADOW_MAX_FALLBACK: u64 = 16;
const SHADOW_MIN_USE: u64 = 64;

/// Size of the window a decoder starts with, so that a small file does not pay for mapping
/// a large one. Output beyond it moves to the real window.
const FIRST_WINDOW: usize = 64 << 10;

/// The packed shadow of the byte window.
struct Shadowed {
    /// A ring of one nibble per window position, written up to the write position.
    sh: Vec<u8>,
    /// Ring position of window position 0.
    off: usize,
    code: Code,
    hash: Option<Hash>,
    simd: bool,
    /// Since the last review: what the shadow served, what it handed back to the byte
    /// window, and the output bytes.
    served: u64,
    fallbacks: u64,
    out: u64,
}

/// Output count at which a shadow is first considered for a dictionary of `dict` bytes.
fn first_probe(dict: usize) -> u64 {
    match SHADOW_MODE.load(Ordering::Relaxed) {
        2 => 1,
        0 if dict >= SHADOW_MIN_DICT => SHADOW_PROBE.load(Ordering::Relaxed) as u64,
        _ => u64::MAX,
    }
}

/// Decoder of one block's chunk chain.
pub struct BlockDecoder {
    shadow: Option<Box<Shadowed>>,
    /// Bound on the window and the shadow together.
    memlimit: u64,
    /// Next output count at which a shadow is considered (`u64::MAX`: no more).
    probe_at: u64,
    buf: WinBuf,
    /// Length of the real window; `buf` is shorter until the output outgrows [`FIRST_WINDOW`].
    full_len: usize,
    /// Write position in `buf`.
    pos: usize,
    /// Valid history bytes before `pos`.
    history: usize,
    dict_size: usize,
    /// Output bytes since the last dictionary reset.
    position: u64,
    model: Option<Model>,
    need_dict_reset: bool,
    need_props: bool,
}

impl BlockDecoder {
    /// `memlimit` bounds the window allocation.
    pub fn new(dict_size: u32, memlimit: u64) -> Result<Self> {
        Self::with_first_window(dict_size, memlimit, FIRST_WINDOW)
    }

    /// A decoder without a window, for [`decode_at_pieces`](Self::decode_at_pieces).
    /// `memlimit` is checked as in [`new`](Self::new).
    pub fn without_window(dict_size: u32, memlimit: u64) -> Result<Self> {
        Self::with_first_window(dict_size, memlimit, 0)
    }

    fn with_first_window(dict_size: u32, memlimit: u64, first: usize) -> Result<Self> {
        let dict = (dict_size as usize).max(4096);
        let slack = dict.clamp(4 * CHUNK_MAX, 64 << 20);
        let needed = dict as u64 + slack as u64;
        if needed > memlimit {
            return Err(Error::MemLimit { needed, limit: memlimit });
        }
        Ok(Self {
            shadow: None,
            memlimit,
            probe_at: first_probe(dict),
            // `span` replaces it by the real window when it is full.
            buf: WinBuf::new(first.min(dict + slack), 0),
            full_len: dict + slack,
            pos: 0,
            history: 0,
            dict_size: dict,
            position: 0,
            model: None,
            need_dict_reset: true,
            need_props: true,
        })
    }

    /// True if this decoder can decode a block with `dict_size` after a [`restart`](Self::restart).
    pub fn has_dict_size(&self, dict_size: u32) -> bool {
        self.dict_size == (dict_size as usize).max(4096)
    }

    /// Back to the state of a new decoder (the next chunk must reset the dictionary and carry
    /// properties), keeping the window allocation.
    pub fn restart(&mut self) {
        self.shadow = None;
        self.probe_at = first_probe(self.dict_size);
        self.pos = 0;
        self.history = 0;
        self.position = 0;
        self.need_dict_reset = true;
        self.need_props = true;
    }

    /// Where the next chunk of `len` bytes will be decoded.
    fn span(&mut self, len: usize) -> Span {
        if self.pos + len > self.buf.len() && self.buf.len() < self.full_len {
            // The first window is full: the history moves to the same positions of the real one.
            let mut full = WinBuf::new(self.full_len, WIN_MODE.load(Ordering::Relaxed));
            let from = self.pos - self.history;
            full[from..self.pos].copy_from_slice(&self.buf[from..self.pos]);
            self.buf = full;
        }
        if self.pos + len > self.buf.len() {
            // The history goes back to the front, or nearly: a window that moves its pages
            // moves whole units of them, and leaves the rest of the distance.
            let keep = self.history;
            let shift = self.buf.slide(self.pos - keep, self.pos);
            if let Some(s) = self.shadow.as_mut() {
                // The shadow is a ring and stays where it is.
                s.off = s.off.wrapping_add(shift);
            }
            self.pos -= shift;
        }
        Span {
            start: self.pos,
            len,
            history: self.history,
            dict_size: self.dict_size,
            position: self.position as u32,
        }
    }

    fn commit(&mut self, len: usize) -> &[u8] {
        let start = self.pos;
        self.pos += len;
        self.history = (self.history + len).min(self.dict_size);
        self.position += len as u64;
        &self.buf[start..self.pos]
    }

    /// Applies the resets a chunk header asks for, and checks that the chunk may come next.
    fn prepare(&mut self, h: &ChunkHeader) -> Result<()> {
        if h.kind.resets_dict() {
            self.history = 0;
            self.position = 0;
            self.need_dict_reset = false;
            if h.kind == ChunkKind::StoredDictReset {
                self.need_props = true;
            }
        } else if self.need_dict_reset {
            return Err(Error::Corrupt("first LZMA2 chunk does not reset the dictionary"));
        }
        match (h.kind, h.props) {
            (ChunkKind::LzmaPropsReset | ChunkKind::LzmaDictReset, Some(p)) => {
                self.model = Some(Model::new(p)?);
                self.need_props = false;
            }
            (ChunkKind::Lzma | ChunkKind::LzmaStateReset, _) => {
                if self.need_props {
                    return Err(Error::Corrupt("LZMA chunk before any properties"));
                }
                if h.kind == ChunkKind::LzmaStateReset {
                    self.model.as_mut().expect("props seen").reset();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Decodes one chunk and returns the bytes it produced. The chunk's payload is
    /// `input[..h.packed]`; with [`INPUT_PAD`] or more bytes after it, the chunk is decoded
    /// without first copying it.
    ///
    /// Not generic on purpose: the hot loop is then compiled once, with this crate's profile
    /// settings, instead of in each calling crate (one built with a lower `opt-level` would
    /// get a slow copy).
    pub fn decode_in_plain(&mut self, h: &ChunkHeader, input: &[u8]) -> Result<&[u8]> {
        if self.position >= self.probe_at && self.shadow.is_none() {
            self.consider_shadow();
        }
        if self.shadow.is_some() {
            return self.decode_in_shadow(h, input, None).map(|(bytes, _)| bytes);
        }
        self.decode_in_bytes(h, input, None).map(|(bytes, _)| bytes)
    }

    /// As [`decode_in_plain`](Self::decode_in_plain), but a large chunk's output is also shown
    /// to `sink` in pieces while it is decoded. Returns the bytes and how many `sink` has seen.
    pub fn decode_in_pieces(&mut self, h: &ChunkHeader, input: &[u8], sink: Sink<'_>) -> Result<(&[u8], usize)> {
        if self.position >= self.probe_at && self.shadow.is_none() {
            self.consider_shadow();
        }
        if self.shadow.is_some() {
            return self.decode_in_shadow(h, input, Some(sink));
        }
        self.decode_in_bytes(h, input, Some(sink))
    }

    /// The byte-window decode with a shadow: far match sources are read from the shadow, and
    /// the chunk's output is added to it.
    #[inline(never)]
    fn decode_in_shadow(&mut self, h: &ChunkHeader, input: &[u8], sink: Option<Sink<'_>>) -> Result<(&[u8], usize)> {
        let packed = h.packed as usize;
        if input.len() < packed {
            return Err(Error::Truncated);
        }
        self.prepare(h)?;
        let len = h.unpacked as usize;
        let span = self.span(len);
        let s = self.shadow.as_mut().expect("shadow");
        let seen = Self::chunk_with_shadow(s, &mut self.model, h, input, &mut self.buf, span, sink)?;
        self.review_shadow();
        Ok((self.commit(len), seen))
    }

    /// One chunk decoded at `span` of `buf` with its shadow `s`. Returns the bytes `sink` has
    /// seen. The caller has checked that `input` holds the payload.
    #[inline(always)]
    fn chunk_with_shadow(
        s: &mut Shadowed,
        model: &mut Option<Model>,
        h: &ChunkHeader,
        input: &[u8],
        buf: &mut [u8],
        span: Span,
        sink: Option<Sink<'_>>,
    ) -> Result<usize> {
        let (packed, len) = (h.packed as usize, span.len);
        // In pieces only if there are at least two.
        let mut pieces = match sink {
            Some(sink) if len > PIECE + PIECE / 2 => Some(Pieces { size: PIECE, handed: span.start, sink }),
            _ => None,
        };
        if h.kind.is_lzma() {
            let model = model.as_mut().expect("props seen");
            // The shadow loop is built for `lc = 3, lp = 0, pb = 2` and padded input; any
            // other chunk reads the byte window only.
            if model.is_lc3_lp0_pb2() && input.len() >= packed + INPUT_PAD {
                let mut far = Far::new(&s.sh, s.off, &s.code, SHADOW_MIN_DIST.load(Ordering::Relaxed), s.simd);
                let res = shadow::decode_chunk_far(model, input, packed, buf, span, &mut far, pieces.as_mut());
                s.served += far.served;
                s.fallbacks += far.fallbacks;
                SHADOW_SERVED.fetch_add(far.served as usize, Ordering::Relaxed);
                SHADOW_FALLBACKS.fetch_add(far.fallbacks as usize, Ordering::Relaxed);
                res?;
            } else if let Some(p) = pieces.as_mut() {
                decode_chunk_in_pieces(model, input, packed, buf, span, p)?;
            } else {
                decode_chunk_in(model, input, packed, buf, span)?;
            }
        } else {
            buf[span.start..span.start + len].copy_from_slice(&input[..packed]);
        }
        let ring = (s.sh.len() - shadow::MIRROR) * 2;
        shadow::pack(&mut s.sh, &s.code, s.hash.as_ref(), s.simd, span.start.wrapping_add(s.off) & (ring - 1), &buf[span.start..span.start + len]);
        s.out += len as u64;
        // Window bytes beyond the shadow's distance are read from the shadow from now on:
        // evict from the caches what this chunk pushed past that distance.
        let dead = SHADOW_MIN_DIST.load(Ordering::Relaxed).max(len + 1) + 4096;
        let end = (span.start + len).saturating_sub(dead);
        let from = end.saturating_sub(len + 128).max(span.start - span.history);
        if from < end {
            shadow::evict(&buf[from..end]);
        }
        // What `sink` has seen (of an uncompressed chunk: nothing).
        Ok(pieces.map_or(0, |p| p.handed - span.start))
    }

    /// Drops the shadow if it does not pay, once enough output has gone by.
    #[inline(always)]
    fn review_shadow(&mut self) {
        let Some(s) = self.shadow.as_mut() else { return };
        if s.out >= SHADOW_REVIEW {
            let pays = s.fallbacks * SHADOW_MAX_FALLBACK <= s.served && s.served * SHADOW_MIN_USE >= s.out;
            (s.served, s.fallbacks, s.out) = (0, 0, 0);
            if !pays && SHADOW_MODE.load(Ordering::Relaxed) == 0 {
                // For good: the statistics are not looked at again.
                self.shadow = None;
                self.probe_at = u64::MAX;
            }
        }
    }

    /// The byte-window decode of [`decode_in_plain`](Self::decode_in_plain). Out of line so
    /// that the hot loop compiled into it does not share a function with the shadow path.
    #[inline(never)]
    fn decode_in_bytes(&mut self, h: &ChunkHeader, input: &[u8], sink: Option<Sink<'_>>) -> Result<(&[u8], usize)> {
        self.shadow = None;
        let packed = h.packed as usize;
        if input.len() < packed {
            return Err(Error::Truncated);
        }
        self.prepare(h)?;
        let len = h.unpacked as usize;
        let span = self.span(len);
        let seen = Self::chunk_in_bytes(&mut self.model, h, input, &mut self.buf, span, sink)?;
        Ok((self.commit(len), seen))
    }

    /// One chunk decoded at `span` of `buf`, without shadow. Returns the bytes `sink` has
    /// seen. The caller has checked that `input` holds the payload.
    #[inline(always)]
    fn chunk_in_bytes(model: &mut Option<Model>, h: &ChunkHeader, input: &[u8], buf: &mut [u8], span: Span, sink: Option<Sink<'_>>) -> Result<usize> {
        let (packed, len) = (h.packed as usize, span.len);
        // Bytes of the chunk that `sink` has seen.
        let mut seen = 0;
        if h.kind.is_lzma() {
            let model = model.as_mut().expect("props seen");
            match sink {
                // In pieces only if there are at least two.
                Some(sink) if len > PIECE + PIECE / 2 => {
                    let mut pieces = Pieces { size: PIECE, handed: span.start, sink };
                    decode_chunk_in_pieces(model, input, packed, buf, span, &mut pieces)?;
                    seen = pieces.handed - span.start;
                }
                _ => decode_chunk_in(model, input, packed, buf, span)?,
            }
        } else {
            buf[span.start..span.start + len].copy_from_slice(&input[..packed]);
        }
        Ok(seen)
    }

    /// Looks at the last bytes of history and, if 15 byte values cover nearly all of them,
    /// gives the window a shadow in 4-bit codes of those values.
    fn consider_shadow(&mut self) {
        let start = self.pos - self.history;
        self.shadow = Self::shadow_of(&mut self.probe_at, self.dict_size, (self.buf.len() as u64, self.memlimit), &self.buf[start..self.pos], start);
    }

    /// The shadow of `hist`, at position `start` of its buffer, if one is wanted. `mem` is the
    /// memory the buffer counts for, and the limit.
    fn shadow_of(probe_at: &mut u64, dict_size: usize, mem: (u64, u64), hist: &[u8], start: usize) -> Option<Box<Shadowed>> {
        let mode = SHADOW_MODE.load(Ordering::Relaxed);
        let forced = mode == 2;
        *probe_at = if forced || *probe_at > SHADOW_PROBE.load(Ordering::Relaxed) as u64 { u64::MAX } else { *probe_at * 8 };
        let sample = &hist[hist.len() - hist.len().min(SHADOW_SAMPLE)..];
        let small = sample.len() < SHADOW_SAMPLE.min(SHADOW_PROBE.load(Ordering::Relaxed));
        if small && !forced {
            // Too little history (a dictionary reset just before): no basis for a code.
            return None;
        }
        let mut counts = [0usize; 256];
        for &b in sample {
            counts[b as usize] += 1;
        }
        let mut order: Vec<u8> = (0..=255).collect();
        order.sort_by_key(|&b| std::cmp::Reverse(counts[b as usize]));
        let covered: usize = order[..15].iter().map(|&b| counts[b as usize]).sum();
        let top: [u8; 15] = order[..15].try_into().expect("15 values");
        let enter = if shadow::simd_available() { SHADOW_ESC_ENTER } else { SHADOW_ESC_ENTER_PORTABLE };
        if forced || (dict_size >= SHADOW_MIN_DICT && (sample.len() - covered) * enter <= sample.len()) {
            return Self::make_shadow(&top, dict_size, mem, hist, start);
        }
        None
    }

    /// Creates the shadow of the history `hist` (see [`shadow_of`](Self::shadow_of)) with the
    /// code for the byte values `top`. With the vector forms, in automatic mode, only if
    /// those values have a hash, which packing a chunk fast needs.
    fn make_shadow(top: &[u8; 15], dict_size: usize, mem: (u64, u64), hist: &[u8], start: usize) -> Option<Box<Shadowed>> {
        let force = SHADOW_MODE.load(Ordering::Relaxed) == 2;
        let bytes = shadow::ring_bytes(dict_size, CHUNK_MAX);
        if mem.0 + bytes as u64 > mem.1 {
            return None;
        }
        let simd = shadow::simd_available();
        let (hash, by_code) = match shadow::find_hash(top) {
            Some((h, c)) => (Some(h), c),
            None if force || !simd => (None, *top),
            None => return None,
        };
        let sh = vec![0; bytes];
        crate::winbuf::prefer_huge_pages(sh.as_ptr(), sh.len());
        let mut s = Box::new(Shadowed {
            sh,
            off: 0,
            code: Code::new(&by_code),
            hash,
            simd,
            served: 0,
            fallbacks: 0,
            out: 0,
        });
        // Buffer position 0 is ring position 0 (until a window slides).
        let ring = (s.sh.len() - shadow::MIRROR) * 2;
        shadow::pack(&mut s.sh, &s.code, s.hash.as_ref(), s.simd, start & (ring - 1), hist);
        SHADOW_SWITCHES.fetch_add(1, Ordering::Relaxed);
        Some(s)
    }

    /// Decodes one chunk into `out[pos..]`, where `out[..pos]` holds everything decoded since
    /// this decoder was created or [`restart`](Self::restart)ed: the caller's buffer is the
    /// window, the decoder's own is not used. `input` is as for [`decode_in_plain`](Self::decode_in_plain).
    pub fn decode_at(&mut self, h: &ChunkHeader, input: &[u8], out: &mut [u8], pos: usize) -> Result<()> {
        let packed = h.packed as usize;
        let len = h.unpacked as usize;
        if input.len() < packed {
            return Err(Error::Truncated);
        }
        if out.len().saturating_sub(pos) < len {
            return Err(Error::Corrupt("chunk span outside the window"));
        }
        self.shadow = None;
        self.prepare(h)?;
        let span = Span {
            start: pos,
            len,
            history: self.history.min(pos),
            dict_size: self.dict_size,
            position: self.position as u32,
        };
        if h.kind.is_lzma() {
            let model = self.model.as_mut().expect("props seen");
            decode_chunk_in(model, input, packed, out, span)?;
        } else {
            out[pos..pos + len].copy_from_slice(&input[..packed]);
        }
        self.history = (self.history + len).min(self.dict_size);
        self.position += len as u64;
        Ok(())
    }

    /// As [`decode_at`](Self::decode_at), with a shadow of `out` when it pays and `sink` as in
    /// [`decode_in_pieces`](Self::decode_in_pieces). Returns how many bytes `sink` has seen.
    /// Up to 31 bytes of `out` after the chunk may be written.
    pub fn decode_at_pieces(&mut self, h: &ChunkHeader, input: &[u8], out: &mut [u8], pos: usize, sink: Option<Sink<'_>>) -> Result<usize> {
        let packed = h.packed as usize;
        let len = h.unpacked as usize;
        if input.len() < packed {
            return Err(Error::Truncated);
        }
        if out.len().saturating_sub(pos) < len {
            return Err(Error::Corrupt("chunk span outside the window"));
        }
        if self.position >= self.probe_at && self.shadow.is_none() {
            // What a match may still reach; memory is counted as for the real window.
            let start = pos - self.history.min(pos);
            self.shadow = Self::shadow_of(&mut self.probe_at, self.dict_size, (self.full_len as u64, self.memlimit), &out[start..pos], start);
        }
        self.prepare(h)?;
        let span = Span {
            start: pos,
            len,
            history: self.history.min(pos),
            dict_size: self.dict_size,
            position: self.position as u32,
        };
        let seen = match self.shadow.as_mut() {
            Some(s) => {
                let seen = Self::chunk_with_shadow(s, &mut self.model, h, input, out, span, sink)?;
                self.review_shadow();
                seen
            }
            None => Self::chunk_in_bytes(&mut self.model, h, input, out, span, sink)?,
        };
        self.history = (self.history + len).min(self.dict_size);
        self.position += len as u64;
        Ok(seen)
    }
}
