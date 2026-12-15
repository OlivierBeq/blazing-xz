//! Streaming decode: the container is parsed as it is read, so there is no pass over the file
//! before decoding and every input byte is read once. The input can be a slice (decoded in
//! place), a reader read on the calling thread, or a reader read ahead on its own thread.

use std::io::{self, Read};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender};

use crate::block::BlockDecoder;
use crate::check::{crc32, CheckKind, Checker};
use crate::filter::FilterChain;
use crate::container::{check_index, le32, parse_block_header, FOOTER_MAGIC, HEADER_MAGIC};
use crate::error::{Error, Result};
use crate::lzma::INPUT_PAD;
use crate::scan::{parse_header, MAX_HEADER};

/// Sequential compressed input with look-ahead.
pub trait Src {
    /// The bytes from the current position on: at least `n`, unless the input ends first.
    fn fill(&mut self, n: usize) -> Result<&[u8]>;
    /// Advances the position by `n` bytes (at most what `fill` returned).
    fn consume(&mut self, n: usize);
}

/// The whole input in memory: nothing is copied.
pub struct SliceSrc<'a>(pub &'a [u8]);

impl Src for SliceSrc<'_> {
    fn fill(&mut self, _n: usize) -> Result<&[u8]> {
        Ok(self.0)
    }
    fn consume(&mut self, n: usize) {
        self.0 = &self.0[n..];
    }
}

/// A reader, read on the calling thread through one buffer.
pub struct ReadSrc<R> {
    r: R,
    buf: Vec<u8>,
    start: usize,
    end: usize,
    eof: bool,
}

impl<R: Read> ReadSrc<R> {
    pub fn new(r: R, capacity: usize) -> Self {
        Self { r, buf: vec![0; capacity.max(1 << 17)], start: 0, end: 0, eof: false }
    }
}

impl<R: Read> Src for ReadSrc<R> {
    fn fill(&mut self, n: usize) -> Result<&[u8]> {
        if self.end - self.start < n && !self.eof {
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
            if n > self.buf.len() {
                self.buf.resize(n, 0);
            }
            while self.end < n {
                match self.r.read(&mut self.buf[self.end..]) {
                    Ok(0) => {
                        self.eof = true;
                        break;
                    }
                    Ok(k) => self.end += k,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(&self.buf[self.start..self.end])
    }
    fn consume(&mut self, n: usize) {
        self.start += n;
    }
}

/// Room kept before each block read by the reader thread, for the unconsumed end of the
/// block before it (less than one chunk), so a chunk that straddles two blocks is contiguous
/// after one small copy.
const HEAD: usize = 1 << 17;

/// A reader, read ahead on its own thread in blocks that are handed over, not copied.
pub struct ThreadSrc {
    rx: Receiver<io::Result<(Vec<u8>, usize)>>,
    back: Sender<Vec<u8>>,
    cur: Vec<u8>,
    start: usize,
    end: usize,
    eof: bool,
    full: usize,
}

impl ThreadSrc {
    /// Reads `r` in blocks of `block` bytes, at most `ahead` blocks before the decoder.
    pub fn new<R: Read + Send + 'static>(mut r: R, block: usize, ahead: usize) -> Self {
        let block = block.max(HEAD);
        let full = HEAD + block;
        let (tx, rx) = sync_channel::<io::Result<(Vec<u8>, usize)>>(ahead.max(1));
        let (back, back_rx) = channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("bxz-read".into())
            .spawn(move || loop {
                let mut v = back_rx.try_recv().unwrap_or_else(|_| vec![0; full]);
                let mut n = 0;
                while n < block {
                    match r.read(&mut v[HEAD + n..]) {
                        Ok(0) => break,
                        Ok(k) => n += k,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    }
                }
                if tx.send(Ok((v, n))).is_err() || n < block {
                    return;
                }
            })
            .expect("spawn reader thread");
        Self { rx, back, cur: Vec::new(), start: 0, end: 0, eof: false, full }
    }
}

impl Src for ThreadSrc {
    fn fill(&mut self, n: usize) -> Result<&[u8]> {
        while self.end - self.start < n && !self.eof {
            match self.rx.recv() {
                Ok(Ok((mut v, len))) => {
                    let rem = self.end - self.start;
                    if rem <= HEAD {
                        v[HEAD - rem..HEAD].copy_from_slice(&self.cur[self.start..self.end]);
                        let old = std::mem::replace(&mut self.cur, v);
                        if old.len() == self.full {
                            let _ = self.back.send(old);
                        }
                        self.start = HEAD - rem;
                        self.end = HEAD + len;
                    } else {
                        let mut joined = Vec::with_capacity(rem + len);
                        joined.extend_from_slice(&self.cur[self.start..self.end]);
                        joined.extend_from_slice(&v[HEAD..HEAD + len]);
                        let _ = self.back.send(v);
                        self.cur = joined;
                        self.start = 0;
                        self.end = rem + len;
                    }
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => self.eof = true,
            }
        }
        Ok(&self.cur[self.start..self.end])
    }
    fn consume(&mut self, n: usize) {
        self.start += n;
    }
}

/// Most bytes one chunk needs contiguous: header, payload, and the decoder's read-ahead.
const WANT: usize = MAX_HEADER + (1 << 16) + INPUT_PAD;

fn need<S: Src>(src: &mut S, n: usize) -> Result<&[u8]> {
    let b = src.fill(n)?;
    if b.len() < n {
        return Err(Error::Truncated);
    }
    Ok(b)
}

/// Decodes every stream and block of `src` on the calling thread, calling `consumer` with
/// each chunk's bytes. Delta and BCJ filters are applied, and CRC32, CRC64 and SHA-256 block
/// checks are verified.
pub fn decompress_src<S: Src>(
    src: &mut S,
    memlimit: u64,
    consumer: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64> {
    let mut total = 0u64;
    let mut streams = 0usize;
    // The previous block's decoder, reused when the dictionary size matches.
    let mut spare: Option<BlockDecoder> = None;
    loop {
        if streams > 0 {
            // Stream padding: zero bytes, a multiple of four.
            let mut pad = 0u64;
            loop {
                let b = src.fill(4096)?;
                let z = b.iter().take_while(|&&x| x == 0).count();
                let all = z == b.len();
                pad += z as u64;
                src.consume(z);
                if !all || z == 0 {
                    break;
                }
            }
            if !pad.is_multiple_of(4) {
                return Err(Error::Corrupt("stream padding is not a multiple of 4 bytes"));
            }
            if src.fill(1)?.is_empty() {
                break;
            }
        }
        let h = need(src, 12)?;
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
        src.consume(12);

        let mut records: Vec<(u64, u64)> = Vec::new();
        loop {
            let size_byte = need(src, 1)?[0];
            if size_byte == 0 {
                break; // index indicator
            }
            let header_len = (size_byte as usize + 1) * 4;
            let header = parse_block_header(&need(src, header_len)?[..header_len])?;
            src.consume(header_len);
            let mut chain = FilterChain::new(&header.pre_filters)?;
            let filtered = !chain.is_empty();
            let mut dec = match spare.take() {
                Some(mut d) if d.has_dict_size(header.dict_size) => {
                    d.restart();
                    d
                }
                other => {
                    // Free the old window before mapping the new one.
                    drop(other);
                    BlockDecoder::new(header.dict_size, memlimit)?
                }
            };
            let mut ck = Checker::new(check);
            let (mut payload_len, mut uncompressed) = (0u64, 0u64);
            loop {
                let b = src.fill(WANT)?;
                let Some(hdr) = parse_header(b)? else {
                    src.consume(1);
                    payload_len += 1;
                    break;
                };
                let (hl, packed) = (hdr.header_len as usize, hdr.packed as usize);
                if b.len() < hl + packed {
                    return Err(Error::Truncated);
                }
                if filtered {
                    let bytes = dec.decode_in_plain(&hdr, &b[hl..])?;
                    // The check is of the block's final output, after the filters.
                    chain.push(bytes, &mut |b| {
                        ck.update(b);
                        consumer(b)
                    })?;
                } else {
                    // Check in pieces while still in cache; the consumer gets only whole chunks.
                    let (bytes, checked) = dec.decode_in_pieces(&hdr, &b[hl..], &mut |piece| ck.update(piece))?;
                    ck.update(&bytes[checked..]);
                    consumer(bytes)?;
                }
                src.consume(hl + packed);
                payload_len += (hl + packed) as u64;
                uncompressed += hdr.unpacked as u64;
                total += hdr.unpacked as u64;
            }
            if filtered {
                chain.finish(&mut |b| {
                    ck.update(b);
                    consumer(b)
                })?;
            }
            if header.declared_compressed.is_some_and(|c| c != payload_len) {
                return Err(Error::Corrupt("block compressed size differs from its header"));
            }
            if header.declared_uncompressed.is_some_and(|u| u != uncompressed) {
                return Err(Error::Corrupt("block uncompressed size differs from its header"));
            }
            let pad = ((4 - payload_len % 4) % 4) as usize;
            let tail = pad + check.size();
            let b = need(src, tail)?;
            if b[..pad].iter().any(|&x| x != 0) {
                return Err(Error::Corrupt("non-zero block padding"));
            }
            if !ck.matches(&b[pad..tail]) {
                return Err(Error::Corrupt("block check mismatch"));
            }
            src.consume(tail);
            records.push((header.len as u64 + payload_len + check.size() as u64, uncompressed));
            spare = Some(dec);
        }

        // Index: each record is at most 18 bytes; the count at most 9.
        let max_len = 1 + 9 + 18 * records.len() + 3 + 4;
        let index_len = check_index(src.fill(max_len)?, &records)?;
        src.consume(index_len as usize);
        let f = need(src, 12)?;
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
        src.consume(12);
        streams += 1;
    }
    if streams == 0 {
        return Err(Error::Truncated);
    }
    Ok(total)
}

