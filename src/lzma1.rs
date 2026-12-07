//! The legacy formats built on a bare LZMA1 stream: `.lzma` ("LZMA_Alone") and `.lz` (lzip).
//!
//! Both are decoded by the decode loop of [`crate::lzma`] (see
//! [`crate::lzma::decode_lzma1`]), in pieces that end wherever the source's buffer or the
//! output window does.
//!
//! What is accepted follows liblzma 5.8's `.lzma`, lzip and auto decoders, as used by
//! `xz -d`:
//!
//! * `.lzma`: 13-byte header (properties byte, dictionary size, uncompressed size; all ones
//!   means unknown). With an unknown size the stream must end with the end marker. With a
//!   known size it ends after that many bytes if the range coder is then finished (its
//!   `code` is zero after a normalisation); if it is not, the next symbol must be an end
//!   marker. An end marker before the size is reached, or a match that runs past it, is
//!   corrupt. Any byte after the end of the stream is an error ([`Error::Corrupt`]).
//!   [`decompress_legacy`] only requires a valid properties byte; the stricter test of the
//!   auto decoder (a plausible dictionary size, a size below 256 GiB) is in [`detect`].
//! * `.lz`: magic, version 0 or 1, coded dictionary size (4 KiB to 512 MiB), an LZMA1 stream
//!   with `lc = 3, lp = 0, pb = 2` that ends with the end marker, then CRC32 and size of the
//!   data and, in version 1, the size of the member; all three are verified. Members may be
//!   concatenated, each with its own dictionary. After the last member the input must end,
//!   possibly inside a new magic (one to three bytes of it, ignored as liblzma does).
//!   Anything else after a member is an error, as in liblzma (lzip itself ignores it), unless
//!   [`decompress_legacy_with`] is told to accept it. A full magic starts a member, which must
//!   be complete.
//!
//! Input that ends early is [`Error::Truncated`]. The memory limit is compared with the
//! size the window can grow to (dictionary plus working room); the window is allocated as the
//! output grows, so a small file with a large dictionary in its header stays small.

use std::io;

use crate::check::crc32_update;
use crate::error::{Error, Result};
use crate::lzma::{decode_lzma1, Lzma1, Model, Span, INPUT_PAD};
use crate::pipe::Src;

/// A legacy container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Legacy {
    /// `.lzma`.
    Alone,
    /// `.lz`.
    Lzip,
}

const LZIP_MAGIC: [u8; 4] = *b"LZIP";
const ALONE_HEADER: usize = 13;
/// Smallest dictionary liblzma allocates, whatever the header says.
const DICT_MIN: u64 = 4096;
/// Most bytes decoded between two calls of the consumer.
const PIECE: usize = 1 << 20;
/// Input asked of the source before each piece. Decoding stops [`INPUT_PAD`] bytes before the
/// end of what the source holds, so this is what a source has to move when it refills.
const WANT: usize = 4096 + INPUT_PAD;
const TOP: u32 = 1 << 24;

/// The dictionary size test of liblzma's auto decoder: `2^n` or `2^n + 2^(n-1)`, or all ones.
fn plausible_dict_size(dict: u32) -> bool {
    if dict == u32::MAX {
        return true;
    }
    let mut d = dict.wrapping_sub(1);
    d |= d >> 2;
    d |= d >> 3;
    d |= d >> 4;
    d |= d >> 8;
    d |= d >> 16;
    d.wrapping_add(1) == dict
}

/// Whether `props` is a properties byte [`Model::new`] accepts: at most 224, `lc + lp <= 4`.
fn props_valid(props: u8) -> bool {
    props <= 4 * 45 + 4 * 9 + 8 && props % 9 + props % 45 / 9 <= 4
}

/// Format of a file from its first bytes (give it at least 13): `Some(Lzip)` for the lzip
/// magic, `Some(Alone)` if the bytes pass the same plausibility test liblzma's auto decoder
/// applies to `.lzma` headers (a valid properties byte, a dictionary size of `2^n` or
/// `2^n + 2^(n-1)` or all ones, and an uncompressed size that is unknown or below 256 GiB),
/// `None` otherwise (including the .xz magic, and fewer than 13 bytes that are not the lzip
/// magic).
pub fn detect(head: &[u8]) -> Option<Legacy> {
    if head.starts_with(&LZIP_MAGIC) {
        return Some(Legacy::Lzip);
    }
    if head.len() < ALONE_HEADER || !props_valid(head[0]) {
        return None;
    }
    let dict = u32::from_le_bytes(head[1..5].try_into().expect("4 bytes"));
    let size = u64::from_le_bytes(head[5..13].try_into().expect("8 bytes"));
    (plausible_dict_size(dict) && (size == u64::MAX || size < 1 << 38)).then_some(Legacy::Alone)
}

fn need<S: Src>(src: &mut S, n: usize) -> Result<&[u8]> {
    let b = src.fill(n)?;
    if b.len() < n {
        return Err(Error::Truncated);
    }
    Ok(b)
}

/// The sliding window: one flat buffer, history immediately before the write position, as
/// in [`crate::block::BlockDecoder`]. The buffer grows with the output up to `full` bytes;
/// when it is full, the last `dict` bytes move to the front.
struct Window {
    buf: Vec<u8>,
    /// Write position in `buf`.
    pos: usize,
    /// Valid history bytes before `pos`, at most `dict`.
    history: usize,
    dict: usize,
    /// Largest size of `buf`.
    full: usize,
    /// Bytes output by the current stream.
    position: u64,
}

impl Window {
    fn new() -> Self {
        Self { buf: Vec::new(), pos: 0, history: 0, dict: 0, full: 0, position: 0 }
    }

    /// Readies the window for a new stream with the given dictionary size.
    fn start(&mut self, dict: u64, memlimit: u64) -> Result<()> {
        // As liblzma: at least 4 KiB, rounded up to a multiple of 16.
        let dict = dict.max(DICT_MIN).next_multiple_of(16);
        let needed = dict + dict.clamp(PIECE as u64, 64 << 20);
        if needed > memlimit {
            return Err(Error::MemLimit { needed, limit: memlimit });
        }
        let Ok(full) = usize::try_from(needed) else {
            return Err(Error::MemLimit { needed, limit: usize::MAX as u64 });
        };
        self.dict = dict as usize;
        self.full = full;
        // A buffer left by an earlier member is kept as long as it is not too large.
        if self.buf.len() > full {
            self.buf.truncate(full);
        }
        self.pos = 0;
        self.history = 0;
        self.position = 0;
        Ok(())
    }

    /// Makes room for at least one more byte at `pos`.
    fn make_room(&mut self) -> Result<()> {
        if self.pos < self.buf.len() {
            return Ok(());
        }
        if self.buf.len() < self.full {
            let len = (self.buf.len() * 2).max(2 * PIECE).min(self.full);
            let more = len - self.buf.len();
            if self.buf.try_reserve_exact(more).is_err() {
                return Err(Error::Io(io::Error::new(io::ErrorKind::OutOfMemory, "cannot allocate the LZMA window")));
            }
            self.buf.resize(len, 0);
        } else {
            let keep = self.history;
            self.buf.copy_within(self.pos - keep..self.pos, 0);
            self.pos = keep;
        }
        Ok(())
    }

    fn commit(&mut self, len: usize) -> &[u8] {
        let start = self.pos;
        self.pos += len;
        self.history = (self.history + len).min(self.dict);
        self.position += len as u64;
        &self.buf[start..self.pos]
    }
}

/// Decodes one LZMA1 stream, from the five bytes that start its range coder to its end.
/// `size` is the uncompressed size if the container gives it. Returns the bytes output and
/// the input bytes read.
fn decode_stream<S: Src>(
    src: &mut S,
    win: &mut Window,
    model: &mut Model,
    size: Option<u64>,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<(u64, u64)> {
    let b = src.fill(5)?;
    if b.first().is_some_and(|&x| x != 0) {
        return Err(Error::Corrupt("range coder does not start with a zero byte"));
    }
    if b.len() < 5 {
        return Err(Error::Truncated);
    }
    let mut st = Lzma1::new(b[..5].try_into().expect("5 bytes"));
    src.consume(5);
    let mut read = 5u64;
    let mut remaining = size;
    // The end of the input, copied here to be followed by the padding the decoder needs.
    let mut tail = [0u8; WANT + INPUT_PAD];
    // The size in the header is reached but the range coder is not finished.
    let mut expect_marker = false;
    loop {
        if remaining == Some(0) {
            if st.pend != 0 {
                return Err(Error::Corrupt("match runs past the uncompressed size"));
            }
            if st.range < TOP {
                let b = need(src, 1)?[0];
                st.range <<= 8;
                st.code = (st.code << 8) | b as u32;
                src.consume(1);
                read += 1;
            }
            if st.code == 0 {
                break;
            }
            expect_marker = true;
        }
        win.make_room()?;
        let mut room = (win.buf.len() - win.pos).min(PIECE);
        if let Some(r) = remaining {
            // With the size reached, room for one byte lets the decoder take one symbol.
            room = room.min(r.max(1).min(usize::MAX as u64) as usize);
        }
        if st.pend != 0 {
            // The rest of a match cut by the end of the last piece. Its distance was valid
            // there and the history has not shrunk.
            let n = st.pend.min(room);
            let dist = model.reps[0] as usize + 1;
            debug_assert!(dist <= win.history);
            for i in win.pos..win.pos + n {
                win.buf[i] = win.buf[i - dist];
            }
            st.pend -= n;
            if let Some(r) = &mut remaining {
                *r -= n as u64;
            }
            sink(win.commit(n))?;
            continue;
        }
        let span = Span { start: win.pos, len: room, history: win.history, dict_size: win.dict, position: win.position as u32 };
        let mut pos = win.pos;
        let b = src.fill(WANT)?;
        let avail = b.len();
        let res = if avail >= WANT {
            // More input may follow: stop while the padding is still real input.
            decode_lzma1(model, &mut st, b, avail - INPUT_PAD, &mut win.buf, span, &mut pos)
        } else {
            tail[..avail].copy_from_slice(b);
            tail[avail..avail + INPUT_PAD].fill(0);
            decode_lzma1(model, &mut st, &tail[..avail + INPUT_PAD], avail, &mut win.buf, span, &mut pos)
        };
        if st.consumed > avail {
            // Bytes after the end of the input were used, whatever came of them.
            return Err(Error::Truncated);
        }
        res?;
        src.consume(st.consumed);
        read += st.consumed as u64;
        let n = pos - span.start;
        if expect_marker && (n != 0 || !st.eos) {
            return Err(Error::Corrupt("data continues past the uncompressed size"));
        }
        if let Some(r) = &mut remaining {
            *r -= n as u64;
        }
        if n != 0 {
            sink(win.commit(n))?;
        }
        if st.eos {
            if remaining.is_some_and(|r| r != 0) {
                return Err(Error::Corrupt("end marker before the uncompressed size is reached"));
            }
            if st.code != 0 {
                return Err(Error::Corrupt("range coder not finished at the end marker"));
            }
            break;
        }
    }
    Ok((win.position, read))
}

fn decode_alone<S: Src>(src: &mut S, memlimit: u64, consumer: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> Result<u64> {
    let h = src.fill(ALONE_HEADER)?;
    let Some(&props) = h.first() else {
        return Err(Error::Truncated);
    };
    let mut model = Model::new(props)?;
    if h.len() < ALONE_HEADER {
        return Err(Error::Truncated);
    }
    let dict = u32::from_le_bytes(h[1..5].try_into().expect("4 bytes")) as u64;
    let size = u64::from_le_bytes(h[5..13].try_into().expect("8 bytes"));
    src.consume(ALONE_HEADER);
    let size = (size != u64::MAX).then_some(size);
    let mut win = Window::new();
    // No match can reach further back than the output is long.
    win.start(size.map_or(dict, |s| dict.min(s)), memlimit)?;
    let (total, _) = decode_stream(src, &mut win, &mut model, size, consumer)?;
    if !src.fill(1)?.is_empty() {
        return Err(Error::Corrupt("data after the end of the .lzma stream"));
    }
    Ok(total)
}

fn decode_lzip<S: Src>(
    src: &mut S,
    memlimit: u64,
    allow_trailing: bool,
    consumer: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64> {
    let mut win = Window::new();
    let mut model = Model::new(0x5D)?;
    let mut total = 0u64;
    let mut first = true;
    loop {
        let b = src.fill(4)?;
        let k = b.len().min(4);
        if b[..k] != LZIP_MAGIC[..k] {
            if allow_trailing && !first {
                // Whatever follows the last member is left unread, as the `xz` tool does.
                break;
            }
            return Err(Error::Corrupt(if first { "missing lzip magic" } else { "data after the last lzip member" }));
        }
        if k < 4 {
            if first {
                return Err(Error::Truncated);
            }
            // The input ends, possibly inside a magic: ignored, as liblzma does.
            src.consume(k);
            break;
        }
        let h = need(src, 6)?;
        let (version, coded) = (h[4], h[5]);
        if version > 1 {
            return Err(Error::Unsupported("lzip format version"));
        }
        // The base-2 logarithm in the low five bits, less 0/16 to 7/16 of it.
        let (log, frac) = ((coded & 0x1F) as u32, (coded >> 5) as u64);
        if !(12..=29).contains(&log) || (log == 12 && frac != 0) {
            return Err(Error::Corrupt("invalid lzip dictionary size"));
        }
        let dict = (1u64 << log) - (frac << (log - 4));
        src.consume(6);
        win.start(dict, memlimit)?;
        model.reset();
        let mut crc = 0u32;
        let (data_size, packed) = decode_stream(src, &mut win, &mut model, None, &mut |piece| {
            crc = crc32_update(crc, piece);
            consumer(piece)
        })?;
        let trailer = if version == 0 { 12 } else { 20 };
        let t = need(src, trailer)?;
        if u32::from_le_bytes(t[..4].try_into().expect("4 bytes")) != crc {
            return Err(Error::Corrupt("lzip CRC32 mismatch"));
        }
        if u64::from_le_bytes(t[4..12].try_into().expect("8 bytes")) != data_size {
            return Err(Error::Corrupt("lzip data size differs from the trailer"));
        }
        if version == 1 && u64::from_le_bytes(t[12..20].try_into().expect("8 bytes")) != 6 + packed + trailer as u64 {
            return Err(Error::Corrupt("lzip member size differs from the trailer"));
        }
        src.consume(trailer);
        total += data_size;
        first = false;
    }
    Ok(total)
}

/// Decodes the whole input (every lzip member), calling `consumer` with consecutive pieces of
/// output (pieces of up to about 1 MiB, borrowed from the window). Returns the bytes output.
///
/// See the module documentation for what is accepted. The consumer gets each piece as soon
/// as it is decoded: the bytes of a `.lz` member reach it before the member's trailer is
/// verified, and `.lzma` has no check at all, so on error what was delivered is not reliable.
pub fn decompress_legacy<S: Src>(
    src: &mut S,
    kind: Legacy,
    memlimit: u64,
    consumer: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64> {
    decompress_legacy_with(src, kind, memlimit, false, consumer)
}

/// As [`decompress_legacy`]; with `lzip_trailing_data`, bytes after the last lzip member that
/// do not begin with the complete lzip magic end the decode successfully instead of being an
/// error (what the `xz` and `lzip` tools do). Such bytes are not read. Beware that a later
/// member whose magic is damaged is then silently dropped. No effect on `.lzma`.
pub fn decompress_legacy_with<S: Src>(
    src: &mut S,
    kind: Legacy,
    memlimit: u64,
    lzip_trailing_data: bool,
    consumer: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64> {
    match kind {
        Legacy::Alone => decode_alone(src, memlimit, consumer),
        Legacy::Lzip => decode_lzip(src, memlimit, lzip_trailing_data, consumer),
    }
}
