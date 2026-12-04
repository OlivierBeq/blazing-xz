//! The `.xz` container: stream header and footer, block headers, index, stream padding.
//!
//! The file is walked forward. A block's payload length is found by hopping its LZMA2 chunk
//! headers ([`crate::scan`]), so blocks whose header omits the sizes are handled the same way
//! as blocks that state them.

use crate::check::{crc32, CheckKind};
use crate::error::{Error, Result};
use crate::input::{ReadAt, Window};
use crate::scan::ChunkWalker;

pub(crate) const HEADER_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0x00];
pub(crate) const FOOTER_MAGIC: [u8; 2] = *b"YZ";
const FILTER_LZMA2: u64 = 0x21;

/// One block of one stream.
#[derive(Debug, Clone)]
pub struct Block {
    /// Index of the stream this block belongs to.
    pub stream: usize,
    /// File offset of the block header.
    pub header_off: u64,
    /// File offset of the first LZMA2 chunk header.
    pub payload_off: u64,
    /// LZMA2 payload length in bytes, end marker included.
    pub payload_len: u64,
    /// Uncompressed size, summed from the chunk headers.
    pub uncompressed: u64,
    /// Number of LZMA2 chunks.
    pub chunks: u64,
    /// LZMA2 dictionary size in bytes.
    pub dict_size: u32,
    /// Filters before LZMA2 (BCJ, delta) as `(id, properties)`, in file order.
    pub pre_filters: Vec<(u64, Vec<u8>)>,
    /// Integrity check of the stream this block belongs to.
    pub check: CheckKind,
    /// File offset of the check value (after the block padding).
    pub check_off: u64,
}

/// The streams and blocks of an `.xz` file, as returned by [`read_layout`].
#[derive(Debug, Clone, Default)]
pub struct Layout {
    /// Number of streams.
    pub streams: usize,
    /// Every block of every stream, in file order.
    pub blocks: Vec<Block>,
}

impl Layout {
    /// Total size of the decompressed data, in bytes.
    pub fn uncompressed_size(&self) -> u64 {
        self.blocks.iter().map(|b| b.uncompressed).sum()
    }
}

fn read_vli(b: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for i in 0..9 {
        let byte = *b.get(*pos).ok_or(Error::Corrupt("variable-length integer runs past its field"))?;
        *pos += 1;
        v |= ((byte & 0x7F) as u64) << (7 * i);
        if byte & 0x80 == 0 {
            if byte == 0 && i != 0 {
                return Err(Error::Corrupt("non-minimal variable-length integer"));
            }
            return Ok(v);
        }
    }
    Err(Error::Corrupt("variable-length integer longer than 9 bytes"))
}

pub(crate) fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn lzma2_dict_size(props: &[u8]) -> Result<u32> {
    let [b] = props else { return Err(Error::Corrupt("LZMA2 filter properties must be one byte")) };
    match b {
        0..=39 => Ok((2 | (*b as u32 & 1)) << (*b as u32 / 2 + 11)),
        40 => Ok(u32::MAX),
        _ => Err(Error::Corrupt("LZMA2 dictionary size out of range")),
    }
}

pub(crate) struct BlockHeader {
    pub len: usize,
    pub declared_compressed: Option<u64>,
    pub declared_uncompressed: Option<u64>,
    pub dict_size: u32,
    pub pre_filters: Vec<(u64, Vec<u8>)>,
}

pub(crate) fn parse_block_header(h: &[u8]) -> Result<BlockHeader> {
    let len = h.len();
    if crc32(&h[..len - 4]) != le32(&h[len - 4..]) {
        return Err(Error::Corrupt("block header CRC32 mismatch"));
    }
    let body = &h[..len - 4];
    let flags = body[1];
    if flags & 0x3C != 0 {
        return Err(Error::Unsupported("reserved block header flags"));
    }
    let mut pos = 2;
    let declared_compressed = if flags & 0x40 != 0 { Some(read_vli(body, &mut pos)?) } else { None };
    let declared_uncompressed = if flags & 0x80 != 0 { Some(read_vli(body, &mut pos)?) } else { None };
    let n_filters = (flags & 3) as usize + 1;
    let mut filters = Vec::with_capacity(n_filters);
    for _ in 0..n_filters {
        let id = read_vli(body, &mut pos)?;
        if id >= 1 << 62 {
            return Err(Error::Corrupt("filter ID out of range"));
        }
        let size = read_vli(body, &mut pos)? as usize;
        let end = pos.checked_add(size).filter(|&e| e <= body.len());
        let end = end.ok_or(Error::Corrupt("filter properties run past the block header"))?;
        filters.push((id, body[pos..end].to_vec()));
        pos = end;
    }
    if body[pos..].iter().any(|&b| b != 0) {
        // A later version of the format could define a field there.
        return Err(Error::Unsupported("non-zero block header padding"));
    }
    let (last_id, last_props) = filters.pop().expect("at least one filter");
    if last_id != FILTER_LZMA2 {
        return Err(Error::Unsupported("last filter is not LZMA2"));
    }
    Ok(BlockHeader {
        len,
        declared_compressed,
        declared_uncompressed,
        dict_size: lzma2_dict_size(&last_props)?,
        pre_filters: filters,
    })
}

/// Checks an index (starting at its indicator byte) against the blocks seen; `idx` may run
/// past the index. Returns the index length in bytes.
pub(crate) fn check_index(idx: &[u8], records: &[(u64, u64)]) -> Result<u64> {
    let mut pos = 1;
    if read_vli(idx, &mut pos)? != records.len() as u64 {
        return Err(Error::Corrupt("index record count differs from the number of blocks"));
    }
    for &(unpadded, uncompressed) in records {
        if read_vli(idx, &mut pos)? != unpadded || read_vli(idx, &mut pos)? != uncompressed {
            return Err(Error::Corrupt("index record differs from the block it describes"));
        }
    }
    while pos % 4 != 0 {
        if idx.get(pos) != Some(&0) {
            return Err(Error::Corrupt("non-zero index padding"));
        }
        pos += 1;
    }
    if idx.len() < pos + 4 {
        return Err(Error::Truncated);
    }
    if crc32(&idx[..pos]) != le32(&idx[pos..pos + 4]) {
        return Err(Error::Corrupt("index CRC32 mismatch"));
    }
    Ok((pos + 4) as u64)
}

/// Walks the headers, chunk headers and indexes of a whole `.xz` file, without decoding it,
/// and returns its streams and blocks. Every header and index is validated.
pub fn read_layout<I: ReadAt + ?Sized>(input: &I) -> Result<Layout> {
    let mut win = Window::new(input);
    let total = win.len();
    let mut layout = Layout::default();
    let mut off = 0u64;

    while off < total {
        // Stream padding between streams: zero bytes, a multiple of four.
        if layout.streams > 0 {
            let start = off;
            while off < total && win.slice(off, 1)?[0] == 0 {
                off += 1;
            }
            if !(off - start).is_multiple_of(4) {
                return Err(Error::Corrupt("stream padding is not a multiple of 4 bytes"));
            }
            if off == total {
                break;
            }
        }

        let h = win.slice(off, 12)?;
        if h[..6] != HEADER_MAGIC {
            return Err(Error::Corrupt("missing .xz stream header magic"));
        }
        let stream_flags = [h[6], h[7]];
        if crc32(&stream_flags) != le32(&h[8..12]) {
            return Err(Error::Corrupt("stream header CRC32 mismatch"));
        }
        if stream_flags[0] != 0 || stream_flags[1] & 0xF0 != 0 {
            return Err(Error::Unsupported("reserved stream flags"));
        }
        let check = CheckKind::from_id(stream_flags[1]);
        off += 12;

        let stream = layout.streams;
        let first_block = layout.blocks.len();
        let mut records: Vec<(u64, u64)> = Vec::new();

        loop {
            let size_byte = win.slice(off, 1)?[0];
            if size_byte == 0 {
                break; // index indicator
            }
            let header_len = (size_byte as usize + 1) * 4;
            let header = parse_block_header(win.slice(off, header_len)?)?;
            let payload_off = off + header.len as u64;

            let mut walker = ChunkWalker::new(payload_off);
            let mut chunks = 0u64;
            while walker.next(&mut win)?.is_some() {
                chunks += 1;
            }
            let payload_len = walker.offset() - payload_off;
            let uncompressed = walker.out_offset();
            if header.declared_compressed.is_some_and(|c| c != payload_len) {
                return Err(Error::Corrupt("block compressed size differs from its header"));
            }
            if header.declared_uncompressed.is_some_and(|u| u != uncompressed) {
                return Err(Error::Corrupt("block uncompressed size differs from its header"));
            }
            let pad = (4 - payload_len % 4) % 4;
            let check_off = payload_off + payload_len + pad;
            if win.slice(payload_off + payload_len, pad as usize)?.iter().any(|&b| b != 0) {
                return Err(Error::Corrupt("non-zero block padding"));
            }
            win.slice(check_off, check.size())?;
            records.push((header.len as u64 + payload_len + check.size() as u64, uncompressed));
            layout.blocks.push(Block {
                stream,
                header_off: off,
                payload_off,
                payload_len,
                uncompressed,
                chunks,
                dict_size: header.dict_size,
                pre_filters: header.pre_filters,
                check,
                check_off,
            });
            off = check_off + check.size() as u64;
        }

        // Index: indicator, record count, (unpadded size, uncompressed size) pairs, padding, CRC32.
        let index_off = off;
        let n_blocks = layout.blocks.len() - first_block;
        // Each record is at most 18 bytes; the count at most 9.
        let max_len = (1 + 9 + 18 * n_blocks as u64 + 3 + 4).min(total - index_off) as usize;
        let idx = win.slice(index_off, max_len)?.to_vec();
        let index_len = check_index(&idx, &records)?;
        off = index_off + index_len;

        let f = win.slice(off, 12)?;
        if f[10..12] != FOOTER_MAGIC {
            return Err(Error::Corrupt("missing .xz stream footer magic"));
        }
        if crc32(&f[4..10]) != le32(&f[..4]) {
            return Err(Error::Corrupt("stream footer CRC32 mismatch"));
        }
        if (le32(&f[4..8]) as u64 + 1) * 4 != index_len {
            return Err(Error::Corrupt("stream footer backward size differs from the index size"));
        }
        if f[8..10] != stream_flags {
            return Err(Error::Corrupt("stream footer flags differ from the header"));
        }
        off += 12;
        layout.streams += 1;
    }

    if layout.streams == 0 {
        return Err(Error::Truncated);
    }
    Ok(layout)
}

/// Adapted from upstream's `test_vli.c`, `test_block_header.c`, `test_index.c` and
/// `test_index_hash.c`: the decoding halves, with their vectors.
