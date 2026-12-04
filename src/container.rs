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
#[cfg(test)]
mod tests {
    use super::*;

    fn vli(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while v >= 0x80 {
            out.push(v as u8 | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
        out
    }

    fn corrupt<T>(r: Result<T>) -> bool {
        matches!(r, Err(Error::Corrupt(_)))
    }

    #[test]
    fn vli_vectors() {
        let vectors: [(&[u8], u64); 9] = [
            (&[0x25], 37),
            (&[0x80, 0x56], 11008),
            (&[0x99, 0x92, 0x20], 526_617),
            (&[0x97, 0x83, 0x94, 0x47], 149_225_879),
            (&[0xA6, 0x92, 0x88, 0x89, 0x32], 13_440_780_582),
            (&[0xA9, 0x84, 0x99, 0x82, 0x94, 0x12], 623_848_604_201),
            (&[0x90, 0x80, 0x90, 0x80, 0x90, 0x80, 0x79], 532_167_923_073_040),
            (&[0x91, 0x87, 0xF2, 0xB2, 0xC2, 0xD2, 0x93, 0x63], 55_818_443_594_433_425),
            (&[0x81, 0x91, 0xA1, 0xB1, 0xC1, 0xD1, 0xE1, 0xF1, 0x01], 136_100_349_976_529_025),
        ];
        for (bytes, value) in vectors {
            let mut pos = 0;
            assert_eq!(read_vli(bytes, &mut pos).expect("vli"), value);
            assert_eq!(pos, bytes.len());
            assert_eq!(vli(value), bytes);
            // Bytes after it are not touched, and it can start anywhere.
            let mut padded = vec![0xFF];
            padded.extend_from_slice(bytes);
            padded.extend_from_slice(&[0xFF, 0xFF]);
            let mut pos = 1;
            assert_eq!(read_vli(&padded, &mut pos).expect("vli"), value);
            assert_eq!(pos, 1 + bytes.len());
            // Cut anywhere, it runs past its field.
            for cut in 0..bytes.len() {
                assert!(corrupt(read_vli(&bytes[..cut], &mut 0)), "{value} cut at {cut}");
            }
        }
        assert!(corrupt(read_vli(&[], &mut 0)));
        assert!(corrupt(read_vli(&[0x80, 0x80, 0x80], &mut 0)));
        // Not the shortest encoding; more than nine bytes; the largest value.
        assert!(corrupt(read_vli(&[0x80, 0x00], &mut 0)));
        assert!(corrupt(read_vli(&[0x81, 0x80, 0x00], &mut 0)));
        assert!(corrupt(read_vli(&[0xFF; 10], &mut 0)));
        assert!(corrupt(read_vli(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x80, 0x01], &mut 0)));
        assert_eq!(read_vli(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F], &mut 0).expect("vli"), u64::MAX >> 1);
        assert_eq!(read_vli(&[0x00], &mut 0).expect("vli"), 0);
    }

    /// A block header from its flags and what follows them, padded and with its CRC32.
    fn block_header(flags: u8, fields: &[u8]) -> Vec<u8> {
        let mut h = vec![0, flags];
        h.extend_from_slice(fields);
        while (h.len() + 4) % 4 != 0 {
            h.push(0);
        }
        h[0] = ((h.len() + 4) / 4 - 1) as u8;
        seal(&mut h);
        h
    }

    /// Appends the CRC32, or replaces it if `h` has one already (`fix`).
    fn seal(h: &mut Vec<u8>) {
        let crc = crc32(h);
        h.extend_from_slice(&crc.to_le_bytes());
    }

    fn fix(h: &mut Vec<u8>) {
        h.truncate(h.len() - 4);
        seal(h);
    }

    const LZMA2_8MIB: [u8; 3] = [0x21, 0x01, 0x16];
    const X86: [u8; 2] = [0x04, 0x00];

    #[test]
    fn block_header_fields() {
        // LZMA2 alone.
        let plain = block_header(0x00, &LZMA2_8MIB);
        let h = parse_block_header(&plain).expect("header");
        assert_eq!((h.len, h.declared_compressed, h.declared_uncompressed), (plain.len(), None, None));
        assert_eq!(h.dict_size, 8 << 20);
        assert!(h.pre_filters.is_empty());

        // With the compressed size, then with both sizes.
        let size = vli(4096);
        let h = parse_block_header(&block_header(0x40, &[&size[..], &LZMA2_8MIB].concat())).expect("header");
        assert_eq!((h.declared_compressed, h.declared_uncompressed), (Some(4096), None));
        let h = parse_block_header(&block_header(0x80, &[&size[..], &LZMA2_8MIB].concat())).expect("header");
        assert_eq!((h.declared_compressed, h.declared_uncompressed), (None, Some(4096)));
        let both = block_header(0xC0, &[&vli(4096)[..], &vli(1 << 40), &LZMA2_8MIB].concat());
        let h = parse_block_header(&both).expect("header");
        assert_eq!((h.declared_compressed, h.declared_uncompressed), (Some(4096), Some(1 << 40)));

        // Four filters, the most a block can have.
        let four = block_header(0x03, &[&X86[..], &X86, &X86, &LZMA2_8MIB].concat());
        let h = parse_block_header(&four).expect("header");
        assert_eq!(h.pre_filters, vec![(4, vec![]); 3]);
        assert_eq!(h.dict_size, 8 << 20);

        // Every dictionary size code, and the first one past them.
        for code in 0..=40u8 {
            let h = parse_block_header(&block_header(0, &[0x21, 0x01, code])).expect("header");
            let want = if code == 40 { u32::MAX } else { (2 | (code as u32 & 1)) << (code / 2 + 11) };
            assert_eq!(h.dict_size, want, "code {code}");
        }
        assert!(corrupt(parse_block_header(&block_header(0, &[0x21, 0x01, 41]))));
    }

    #[test]
    fn block_header_errors() {
        let unsupported = |h: &[u8]| matches!(parse_block_header(h), Err(Error::Unsupported(_)));
        let plain = block_header(0x00, &LZMA2_8MIB);

        // A wrong CRC32 (upstream subtracts 10 from the last byte), and every single bit.
        let mut bad = plain.clone();
        let last = bad.len() - 1;
        bad[last] = bad[last].wrapping_sub(10);
        assert!(corrupt(parse_block_header(&bad)));
        for bit in 8..plain.len() * 8 {
            let mut bad = plain.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(corrupt(parse_block_header(&bad)), "bit {bit}");
        }

        // Non-zero padding and reserved flags may be fields of a later format version.
        let mut padded = block_header(0x00, &[&LZMA2_8MIB[..], &[0; 4]].concat());
        assert!(parse_block_header(&padded).is_ok());
        let at = padded.len() - 5;
        padded[at] = 1;
        fix(&mut padded);
        assert!(unsupported(&padded));
        let mut flags = plain.clone();
        flags[1] = 0xFF;
        fix(&mut flags);
        assert!(unsupported(&flags));
        for bit in [0x04, 0x08, 0x10, 0x20] {
            let mut flags = plain.clone();
            flags[1] = bit;
            fix(&mut flags);
            assert!(unsupported(&flags), "flag {bit:#x}");
        }

        // The last filter must be LZMA2, and LZMA2 must be last.
        assert!(unsupported(&block_header(0x00, &X86)));
        assert!(unsupported(&block_header(0x01, &[&LZMA2_8MIB[..], &X86].concat())));
        // More filters announced than present: the next ID is read from the padding.
        assert!(parse_block_header(&block_header(0x01, &LZMA2_8MIB)).is_err());

        // A filter ID of 2^62 or more is not a valid ID at all.
        let huge = [&vli(1 << 62)[..], &[0x00], &LZMA2_8MIB].concat();
        assert!(corrupt(parse_block_header(&block_header(0x01, &huge))));
        let below = [&vli((1 << 62) - 1)[..], &[0x00], &LZMA2_8MIB].concat();
        assert_eq!(parse_block_header(&block_header(0x01, &below)).expect("header").pre_filters[0].0, (1 << 62) - 1);

        // LZMA2 properties: one byte exactly; a size that runs past the header.
        assert!(corrupt(parse_block_header(&block_header(0x00, &[0x21, 0x00]))));
        assert!(corrupt(parse_block_header(&block_header(0x00, &[0x21, 0x02, 0x16, 0x00]))));
        let mut cut = vec![1, 0x00, 0x21, 0x01];
        seal(&mut cut);
        assert!(corrupt(parse_block_header(&cut)));
        assert!(corrupt(parse_block_header(&block_header(0x00, &[0x21, 0x7F, 0x16]))));
        // A size field that does not end, or is not minimal.
        assert!(corrupt(parse_block_header(&block_header(0x40, &[&[0x80, 0x00][..], &LZMA2_8MIB].concat()))));
        assert!(corrupt(parse_block_header(&block_header(0x40, &[&[0xFF; 10][..], &LZMA2_8MIB].concat()))));
    }

    fn index(records: &[(u64, u64)]) -> Vec<u8> {
        let mut idx = vec![0];
        idx.extend(vli(records.len() as u64));
        for &(unpadded, uncompressed) in records {
            idx.extend(vli(unpadded));
            idx.extend(vli(uncompressed));
        }
        while idx.len() % 4 != 0 {
            idx.push(0);
        }
        seal(&mut idx);
        idx
    }

    #[test]
    fn index_against_the_blocks_seen() {
        // `test_lzma_index_decoder`: four records.
        let records: Vec<(u64, u64)> = (1..=4).map(|i| (0x1000 * i, 0x100 * i)).collect();
        let idx = index(&records);
        assert_eq!(idx.len(), 24);
        assert_eq!(check_index(&idx, &records).expect("index"), 24);
        // Bytes after the index are not its business (`test_lzma_index_buffer_decode`).
        let mut longer = idx.clone();
        longer.extend_from_slice(&[0xAB; 16]);
        assert_eq!(check_index(&longer, &records).expect("index"), 24);
        // One byte short.
        assert!(matches!(check_index(&idx[..23], &records), Err(Error::Truncated)));
        // The indicator, a byte in the middle, the padding, the CRC32: upstream's four, and
        // then every bit of the index.
        for at in [0, idx.len() / 2, idx.len() - 5, idx.len() - 1] {
            let mut bad = idx.clone();
            bad[at] ^= 1;
            assert!(check_index(&bad, &records).is_err(), "byte {at}");
        }
        for bit in 0..idx.len() * 8 {
            let mut bad = idx.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(check_index(&bad, &records).is_err(), "bit {bit}");
        }
        // Non-zero padding with a CRC32 that matches it.
        let mut bad = idx.clone();
        let at = bad.len() - 5;
        assert_eq!(bad[at], 0);
        bad[at] = 1;
        fix(&mut bad);
        assert!(corrupt(check_index(&bad, &records)));

        // `test_lzma_index_hash_decode`: an index is right only for exactly the blocks seen.
        let unpadded = [5u64, 1000, 4000, 8000, 16000, 32000];
        let uncompressed = [1u64, 500, 8000, 20, 1, 500];
        let all: Vec<(u64, u64)> = unpadded.into_iter().zip(uncompressed).collect();
        for n in [0, 1, 2, 3, 5, 6] {
            let idx = index(&all[..n]);
            assert_eq!(check_index(&idx, &all[..n]).expect("index"), idx.len() as u64, "{n} records");
            // One block more or fewer than the index lists.
            if n < 6 {
                assert!(corrupt(check_index(&idx, &all[..n + 1])), "{n} records, {} blocks", n + 1);
            }
            if n > 0 {
                assert!(corrupt(check_index(&idx, &all[..n - 1])), "{n} records, {} blocks", n - 1);
            }
            // Either size of any record off by one, in the index or in the blocks.
            for i in 0..n {
                for which in 0..2 {
                    let mut other = all[..n].to_vec();
                    if which == 0 {
                        other[i].0 += 1;
                    } else {
                        other[i].1 += 1;
                    }
                    assert!(corrupt(check_index(&idx, &other)), "{n} records, block {i}");
                    assert!(corrupt(check_index(&index(&other), &all[..n])), "{n} records, record {i}");
                }
            }
        }

        // `test_lzma_index_hash_size` and `test_decode_empty_and_append`: sizes of small indexes.
        assert_eq!(index(&[]), [0, 0, 0, 0, 0x1C, 0xDF, 0x44, 0x21]);
        assert_eq!(index(&[]).len(), 8);
        assert_eq!(index(&[(5, 1)]).len(), 8);
        assert_eq!(index(&[(5, 1), (5, 1)]).len(), 12);
        assert_eq!(index(&[(5, 1), (5, 1), (0x10000, 0x10000)]).len(), 16);
        // A record count far beyond the bytes present (as in `bad-0-index-1.xz`).
        let mut huge = vec![0];
        huge.extend(vli(u64::MAX >> 1));
        huge.extend_from_slice(&[0; 16]);
        assert!(corrupt(check_index(&huge, &[])));
    }
}
