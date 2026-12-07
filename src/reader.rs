//! A pull interface: [`Reader`] implements [`std::io::Read`] and [`std::io::BufRead`] over a
//! compressed file of any supported format (`.xz`, `.lzma`, `.lz`), detected from its first
//! bytes.
//!
//! The decoders of this crate push their output to a consumer. A `Reader` runs one of them
//! on a thread of its own and hands the output over in buffers, so the caller's thread only
//! copies (or, through `BufRead`, only looks). Threads used:
//! - the decode thread (always);
//! - a thread reading the input ahead of the decoder (always: it hides the latency of slow
//!   filesystems);
//! - with `threads != 1`, for `.xz` input, the worker threads of [`crate::par`]: streams,
//!   blocks and the segments between dictionary resets are decoded concurrently.

use std::io::{self, BufRead, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;

use crate::container::HEADER_MAGIC;
use crate::error::Error;
use crate::lzma1::{self, Legacy};
use crate::par::{decompress_parallel_sink, ParOptions, PieceSink};
use crate::pipe::{decompress_src, Src, ThreadSrc};

/// Output bytes gathered before a buffer is handed to the reading side.
const HAND_OVER: usize = 1 << 20;
/// Buffers that may wait between the decoder and the reading side.
const QUEUE: usize = 4;
/// Bytes of the head of the input needed to tell the formats apart.
const HEAD: usize = 13;

/// Settings of a [`Reader`].
#[derive(Debug, Clone, Copy)]
pub struct ReaderOptions {
    /// Decoding threads for `.xz` input: 1 decodes sequentially; more decode independent
    /// parts (streams, blocks, segments between dictionary resets) concurrently; 0 means one
    /// per CPU. A file that is a single block without dictionary resets has only one such
    /// part and gains nothing from more threads. `.lzma` and `.lz` are always sequential.
    pub threads: usize,
    /// Upper bound on one window allocation, in bytes. With several threads each has a window.
    pub memlimit_bytes: u64,
    /// Accept bytes after the last member of a `.lz` file, as the `lzip` and `xz` tools do,
    /// instead of failing as liblzma does. Off by default: a damaged member header would
    /// otherwise end the data without an error.
    pub lzip_trailing_data: bool,
}

impl Default for ReaderOptions {
    fn default() -> Self {
        Self { threads: 1, memlimit_bytes: u64::MAX, lzip_trailing_data: false }
    }
}

/// Container format of a compressed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `.xz`.
    Xz,
    /// Legacy `.lzma` (LZMA_Alone).
    Lzma,
    /// Lzip (`.lz`).
    Lzip,
}

/// The format of a file from its first bytes (13 are enough), if it is one this crate decodes.
pub fn detect_format(head: &[u8]) -> Option<Format> {
    if head.starts_with(&HEADER_MAGIC) {
        return Some(Format::Xz);
    }
    match lzma1::detect(head)? {
        Legacy::Alone => Some(Format::Lzma),
        Legacy::Lzip => Some(Format::Lzip),
    }
}

/// Counts the compressed bytes read.
struct Counting<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Decompressed bytes of a `.xz`, `.lzma` or `.lz` input, as a reader.
///
/// Errors arrive through `read` with the kinds of [`crate::Error`]'s conversion to
/// `io::Error`: `UnexpectedEof` for truncated input, `InvalidData` for corrupt or unrecognised
/// input, `OutOfMemory` when a dictionary exceeds the memory limit, `Unsupported` for valid
/// input this crate cannot decode. After an error, and after the end, `read` returns `Ok(0)`.
pub struct Reader {
    rx: Option<Receiver<io::Result<Vec<u8>>>>,
    /// Spent buffers go back to the decode thread.
    back: Sender<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
    compressed: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Reader {
    /// Opens `path`. Only opening the file can fail here; a bad file shows on the first read.
    pub fn open(path: impl AsRef<Path>, opts: ReaderOptions) -> io::Result<Self> {
        Ok(Self::new(std::fs::File::open(path)?, opts))
    }

    /// Decodes what `input` yields.
    pub fn new<R: Read + Send + 'static>(input: R, opts: ReaderOptions) -> Self {
        let compressed = Arc::new(AtomicU64::new(0));
        let input = Counting { inner: input, count: Arc::clone(&compressed) };
        let (tx, rx) = sync_channel::<io::Result<Vec<u8>>>(QUEUE);
        let (back, back_rx) = channel::<Vec<u8>>();
        let thread = std::thread::Builder::new()
            .name("bxz-decode".into())
            .spawn(move || {
                let mut out = Out { tx, back: back_rx, buf: Vec::new() };
                let res = decode(input, opts, &mut out).and_then(|()| out.flush());
                if let Err(e) = res {
                    // If the reading side is gone, nobody is left to tell.
                    let _ = out.tx.send(Err(e));
                }
            })
            .expect("spawn decode thread");
        Reader { rx: Some(rx), back, cur: Vec::new(), pos: 0, compressed, thread: Some(thread) }
    }

    /// Compressed bytes read from the input so far (it runs ahead of what `read` has returned
    /// by the read-ahead and the buffers in flight). For progress reporting from any thread.
    pub fn compressed_bytes_read(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.compressed)
    }

    /// Makes `cur[pos..]` non-empty unless the output has ended.
    fn refill(&mut self) -> io::Result<()> {
        while self.pos == self.cur.len() {
            let Some(rx) = self.rx.as_ref() else { return Ok(()) };
            match rx.recv() {
                Ok(Ok(v)) => {
                    let old = std::mem::replace(&mut self.cur, v);
                    self.pos = 0;
                    if old.capacity() != 0 {
                        let _ = self.back.send(old);
                    }
                }
                Ok(Err(e)) => {
                    self.rx = None;
                    return Err(e);
                }
                Err(_) => self.rx = None,
            }
        }
        Ok(())
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.refill()?;
        let n = buf.len().min(self.cur.len() - self.pos);
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl BufRead for Reader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.refill()?;
        Ok(&self.cur[self.pos..])
    }

    fn consume(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.cur.len());
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // The decode thread's next hand-over fails, which stops it.
        self.rx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The decode thread's side of the hand-over: gathers output into buffers of about
/// [`HAND_OVER`] bytes, reusing the buffers the reading side sends back.
struct Out {
    tx: SyncSender<io::Result<Vec<u8>>>,
    back: Receiver<Vec<u8>>,
    buf: Vec<u8>,
}

impl Out {
    fn push(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            if self.buf.capacity() == 0 {
                self.buf = self.back.try_recv().unwrap_or_default();
                self.buf.clear();
                self.buf.reserve(HAND_OVER.max(data.len().min(4 * HAND_OVER)));
            }
            let room = self.buf.capacity() - self.buf.len();
            let n = room.min(data.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.buf.len() == self.buf.capacity() {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let full = std::mem::take(&mut self.buf);
        self.tx.send(Ok(full)).map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the reader was dropped"))
    }
}

impl PieceSink for Out {
    fn bytes(&mut self, b: &[u8]) -> io::Result<()> {
        self.push(b)
    }

    fn owned(&mut self, buf: Vec<u8>) -> io::Result<Vec<u8>> {
        self.flush()?;
        self.tx
            .send(Ok(buf))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the reader was dropped"))?;
        // A spent buffer in exchange, so that neither side allocates in the steady state.
        Ok(self.back.try_recv().unwrap_or_default())
    }
}

fn decode<R: Read + Send + 'static>(mut input: R, opts: ReaderOptions, out: &mut Out) -> io::Result<()> {
    // The head decides the format; it is then put back in front of the rest.
    let mut head = [0u8; HEAD];
    let mut n = 0;
    while n < HEAD {
        match input.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let head = &head[..n];
    let Some(format) = detect_format(head) else {
        return Err(if n < HEAD && HEADER_MAGIC.starts_with(&head[..n.min(HEADER_MAGIC.len())]) {
            Error::Truncated.into()
        } else {
            Error::Corrupt("file format not recognized").into()
        });
    };
    let input = io::Cursor::new(head.to_vec()).chain(input);
    let threads = match opts.threads {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
        n => n,
    };
    if format == Format::Xz && threads > 1 {
        let par = ParOptions { threads, memlimit_bytes: opts.memlimit_bytes, ..ParOptions::default() };
        decompress_parallel_sink(input, par, out)?;
        return Ok(());
    }
    let consumer = &mut |b: &[u8]| out.push(b);
    match format {
        Format::Xz => {
            decompress_src(&mut read_ahead(input), opts.memlimit_bytes, consumer)?;
        }
        Format::Lzma => {
            lzma1::decompress_legacy(&mut read_ahead(input), Legacy::Alone, opts.memlimit_bytes, consumer)?;
        }
        Format::Lzip => {
            lzma1::decompress_legacy_with(
                &mut read_ahead(input),
                Legacy::Lzip,
                opts.memlimit_bytes,
                opts.lzip_trailing_data,
                consumer,
            )?;
        }
    }
    Ok(())
}

fn read_ahead<R: Read + Send + 'static>(input: R) -> impl Src {
    ThreadSrc::new(input, 1 << 20, 4)
}
