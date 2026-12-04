//! LZMA2 chunk headers: every chunk states its compressed and uncompressed size, so a block
//! can be mapped by hopping from header to header without decoding anything.

use crate::error::{Error, Result};
use crate::input::{ReadAt, Window};

/// What a chunk needs from the chunks before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChunkKind {
    /// `0x01`: stored bytes, dictionary reset.
    StoredDictReset,
    /// `0x02`: stored bytes, nothing reset.
    Stored,
    /// `0x80..=0x9F`: LZMA, inherits model, state, reps and dictionary.
    Lzma,
    /// `0xA0..=0xBF`: LZMA, model/state/reps reset, inherits the dictionary.
    LzmaStateReset,
    /// `0xC0..=0xDF`: as `LzmaStateReset`, with new `lc/lp/pb`.
    LzmaPropsReset,
    /// `0xE0..=0xFF`: LZMA, everything reset.
    LzmaDictReset,
}

impl ChunkKind {
    pub fn is_lzma(self) -> bool {
        !matches!(self, ChunkKind::Stored | ChunkKind::StoredDictReset)
    }
    pub fn resets_dict(self) -> bool {
        matches!(self, ChunkKind::StoredDictReset | ChunkKind::LzmaDictReset)
    }
}

/// One parsed chunk header.
#[derive(Debug, Clone, Copy)]
pub struct ChunkHeader {
    pub kind: ChunkKind,
    /// Bytes this chunk adds to the output (1..=2 MiB for LZMA, 1..=64 KiB stored).
    pub unpacked: u32,
    /// Payload bytes following the header (for stored chunks this equals `unpacked`).
    pub packed: u32,
    /// The `lc/lp/pb` byte, present for `LzmaPropsReset` and `LzmaDictReset`.
    pub props: Option<u8>,
    /// Header length in bytes (3, 5 or 6).
    pub header_len: u8,
}

/// Longest possible chunk header.
pub const MAX_HEADER: usize = 6;

/// Parses a chunk header from the start of `b`. Returns `Ok(None)` for the end marker `0x00`.
/// `b` may be shorter than [`MAX_HEADER`] near the end of input; missing bytes are `Truncated`.
pub fn parse_header(b: &[u8]) -> Result<Option<ChunkHeader>> {
    let control = *b.first().ok_or(Error::Truncated)?;
    if control == 0 {
        return Ok(None);
    }
    let need = |n: usize| if b.len() < n { Err(Error::Truncated) } else { Ok(()) };
    if control < 0x80 {
        if control > 2 {
            return Err(Error::Corrupt("invalid LZMA2 control byte"));
        }
        need(3)?;
        let size = ((b[1] as u32) << 8 | b[2] as u32) + 1;
        let kind = if control == 1 { ChunkKind::StoredDictReset } else { ChunkKind::Stored };
        return Ok(Some(ChunkHeader { kind, unpacked: size, packed: size, props: None, header_len: 3 }));
    }
    need(5)?;
    let unpacked = (((control & 0x1F) as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32) + 1;
    let packed = ((b[3] as u32) << 8 | b[4] as u32) + 1;
    let (kind, props, header_len) = match control >> 5 {
        4 => (ChunkKind::Lzma, None, 5),
        5 => (ChunkKind::LzmaStateReset, None, 5),
        mode => {
            need(6)?;
            let kind = if mode == 6 { ChunkKind::LzmaPropsReset } else { ChunkKind::LzmaDictReset };
            (kind, Some(b[5]), 6)
        }
    };
    Ok(Some(ChunkHeader { kind, unpacked, packed, props, header_len }))
}

/// A chunk located in the file.
#[derive(Debug, Clone, Copy)]
pub struct Chunk {
    pub header: ChunkHeader,
    /// File offset of the chunk's payload (just after its header).
    pub payload_off: u64,
    /// Offset of the chunk's first output byte within its block.
    pub out_off: u64,
}

/// Walks the chunk headers of one block's LZMA2 payload.
pub struct ChunkWalker {
    off: u64,
    out_off: u64,
    done: bool,
}

impl ChunkWalker {
    /// `payload_off` is the file offset of the block's first chunk header.
    pub fn new(payload_off: u64) -> Self {
        Self { off: payload_off, out_off: 0, done: false }
    }

    /// File offset just past the last byte consumed so far (past the end marker once done).
    pub fn offset(&self) -> u64 {
        self.off
    }

    /// Output bytes covered by the chunks returned so far.
    pub fn out_offset(&self) -> u64 {
        self.out_off
    }

    /// Next chunk, or `None` after the end marker.
    pub fn next<I: ReadAt + ?Sized>(&mut self, win: &mut Window<'_, I>) -> Result<Option<Chunk>> {
        if self.done {
            return Ok(None);
        }
        let avail = (win.len().saturating_sub(self.off)).min(MAX_HEADER as u64) as usize;
        let hdr = parse_header(win.slice(self.off, avail)?)?;
        let Some(header) = hdr else {
            self.off += 1;
            self.done = true;
            return Ok(None);
        };
        let payload_off = self.off + header.header_len as u64;
        if payload_off + header.packed as u64 > win.len() {
            return Err(Error::Truncated);
        }
        let chunk = Chunk { header, payload_off, out_off: self.out_off };
        self.off = payload_off + header.packed as u64;
        self.out_off += header.unpacked as u64;
        Ok(Some(chunk))
    }
}
