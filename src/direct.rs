//! Decoding an `.xz` file in memory straight into one buffer of its final size, which serves
//! as the window. Damaged containers, delta or BCJ filters, `.lzma` and `.lz` go through the
//! streaming decoders instead.

use std::io;

use crate::block::BlockDecoder;
use crate::check::Checker;
use crate::container::{read_layout, Layout, HEADER_MAGIC};
use crate::error::{Error, Result};
use crate::scan::parse_header;

/// A vector of `len` zero bytes, or `None` if there is no memory for it.
fn zeroed(len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    let layout = std::alloc::Layout::array::<u8>(len).ok()?;
    // SAFETY: the layout has a size above zero.
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    if p.is_null() {
        return None;
    }
    // SAFETY: `p` holds `len` zeroed bytes from the global allocator with the layout of `[u8]`.
    Some(unsafe { Vec::from_raw_parts(p, len, len) })
}

/// An `.xz` file in memory whose every block can be decoded straight into the destination.
pub struct Direct<'a> {
    input: &'a [u8],
    layout: Layout,
    size: usize,
}

impl<'a> Direct<'a> {
    /// Reads the layout of `input`. `None` if it is not a valid `.xz` container, or if a block
    /// has a filter before LZMA2.
    pub fn new(input: &'a [u8]) -> Option<Self> {
        if !input.starts_with(&HEADER_MAGIC) {
            return None;
        }
        let layout = read_layout(input).ok()?;
        let mut size = 0usize;
        for b in &layout.blocks {
            if !b.pre_filters.is_empty() {
                return None;
            }
            size = size.checked_add(usize::try_from(b.uncompressed).ok()?)?;
        }
        Some(Self { input, layout, size })
    }

    /// Size of the output in bytes: the length the destination must have.
    pub fn size(&self) -> usize {
        self.size
    }

    /// How many parts the parallel decoder ([`crate::par`]) would decode independently, with
    /// a new part at a dictionary reset after at least `min_task_out` bytes.
    pub fn parts(&self, min_task_out: u64) -> usize {
        let mut parts = 0;
        for b in &self.layout.blocks {
            let (mut off, end) = (b.payload_off as usize, (b.payload_off + b.payload_len) as usize - 1);
            let mut part_out = 0u64;
            // The layout was read from these headers, so they parse.
            while let Some(Ok(Some(hdr))) = (off < end).then(|| parse_header(&self.input[off..end])) {
                if off == b.payload_off as usize || (hdr.kind.resets_dict() && part_out >= min_task_out) {
                    parts += 1;
                    part_out = 0;
                }
                part_out += hdr.unpacked as u64;
                off += hdr.header_len as usize + hdr.packed as usize;
            }
        }
        parts
    }

    /// Decodes into a new vector. `None` if there is no memory for it, so that the streaming
    /// decoder can report what is wrong with the sizes.
    pub fn to_vec(&self, memlimit: u64) -> Option<Result<Vec<u8>>> {
        let mut out = zeroed(self.size)?;
        // Filled once, front to back.
        crate::winbuf::prefer_huge_pages(out.as_ptr(), out.len());
        Some(self.decode(&mut out, memlimit, &mut |_| Ok(())).map(|()| out))
    }

    /// Decodes into `out`, whose length must be [`size`](Self::size). `progress` gets the
    /// output bytes decoded so far after each chunk. On error `out` holds unspecified bytes.
    pub fn decode(&self, out: &mut [u8], memlimit: u64, progress: &mut dyn FnMut(u64) -> io::Result<()>) -> Result<()> {
        if out.len() != self.size {
            return Err(Error::Io(io::Error::new(io::ErrorKind::InvalidInput, "the destination does not have the size of the output")));
        }
        // A block is one run of chunks with one check; its part of `out` is its window.
        let mut spare: Option<BlockDecoder> = None;
        let (mut start, mut done) = (0usize, 0u64);
        for b in &self.layout.blocks {
            let mut dec = match spare.take() {
                Some(mut d) if d.has_dict_size(b.dict_size) => {
                    d.restart();
                    d
                }
                other => {
                    drop(other);
                    BlockDecoder::without_window(b.dict_size, memlimit)?
                }
            };
            let size = b.uncompressed as usize;
            let dest = &mut out[start..start + size];
            let mut ck = Checker::new(b.check);
            // The chunks, up to the end marker.
            let (mut off, end) = (b.payload_off as usize, (b.payload_off + b.payload_len) as usize - 1);
            let mut pos = 0;
            while off < end {
                let hdr = parse_header(&self.input[off..end])?.ok_or(Error::Corrupt("end marker inside a block"))?;
                let (data, len) = (off + hdr.header_len as usize, hdr.unpacked as usize);
                if end - data < hdr.packed as usize {
                    return Err(Error::Truncated);
                }
                if dest.len() - pos < len {
                    return Err(Error::Corrupt("block output differs from its chunk headers"));
                }
                // The decoder reads a little past the payload; the check sees large chunks in pieces.
                let seen = dec.decode_at_pieces(&hdr, &self.input[data..], dest, pos, Some(&mut |piece: &[u8]| ck.update(piece)))?;
                ck.update(&dest[pos + seen..pos + len]);
                pos += len;
                off = data + hdr.packed as usize;
                done += len as u64;
                progress(done)?;
            }
            if pos != size {
                return Err(Error::Corrupt("block output differs from its chunk headers"));
            }
            let stored = self.input.get(b.check_off as usize..b.check_off as usize + b.check.size()).ok_or(Error::Truncated)?;
            if !ck.matches(stored) {
                return Err(Error::Corrupt("block check mismatch"));
            }
            start += size;
            spare = Some(dec);
        }
        Ok(())
    }
}
