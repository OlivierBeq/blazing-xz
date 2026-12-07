//! Parallel decoding of `.xz` at streams, blocks and dictionary resets, with exact output.
//!
//! A chunk that resets the dictionary (`0x01`, `0xE0..=0xFF`, and the first chunk of every
//! block) inherits nothing, so the chunks from one such restart point up to the next can be
//! decoded independently. This module cuts the input there into *tasks*, decodes up to
//! `threads` tasks at once, and hands the output to the consumer in file order. A file with a
//! single restart point (one block, no reset inside it) is one task, decoded at sequential
//! speed.
//!
//! Three kinds of threads:
//! - the reader (spawned) reads the file once, front to back, parses the container, hops the
//!   chunk headers and passes the compressed chunks of each task to its worker in pieces;
//! - `threads` workers each decode one task at a time with their own window and queue the
//!   output in pieces, each with its checksum;
//! - the calling thread takes the tasks in order, combines the piece checksums into the
//!   block check, calls the consumer, and verifies each block.
//!
//! A task whose end the reader finds within [`WHOLE_IN`] compressed bytes and `queue_bytes` of
//! output is handed over whole: its worker decodes it straight into one buffer of the task's
//! size, which serves as its window, so the output is written once. Longer tasks are
//! streamed: the worker decodes through a sliding window and queues the output in pieces.
//! Memory is bounded either way: a streamed task's input queue holds at most [`IN_QUEUE`]
//! pieces, any task's output at most `queue_bytes`, and at most `threads + 3` tasks exist at
//! a time.

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::{Condvar, Mutex};

use crate::block::BlockDecoder;
use crate::check::{crc32, crc32_update, crc64_update, CheckKind, Checker};
use crate::filter::FilterChain;
use crate::container::{check_index, le32, parse_block_header, FOOTER_MAGIC, HEADER_MAGIC};
use crate::error::{Error, Result};
use crate::lzma::INPUT_PAD;
use crate::pipe::{ReadSrc, Src};
use crate::scan::{parse_header, MAX_HEADER};

/// Compressed bytes per input piece (a piece ends at the first chunk boundary past this).
const IN_PIECE: usize = 256 << 10;
/// Pieces a task's input queue holds before the reader waits.
pub const IN_QUEUE: usize = 16;
/// Capacity of an output piece: a piece is sent when the next chunk would not fit.
const OUT_PIECE: usize = 4 << 20;
/// Compressed bytes the reader holds back while looking for the end of a task.
pub const WHOLE_IN: usize = 32 << 20;

/// Settings of [`decompress_parallel`].
#[derive(Debug, Clone, Copy)]
pub struct ParOptions {
    /// Decoding threads (the reader thread and the calling thread come on top; both are
    /// mostly idle).
    pub threads: usize,
    /// Upper bound on one window allocation, in bytes (each worker has its own window).
    pub memlimit_bytes: u64,
    /// Decoded bytes a task may queue before its worker waits for the consumer.
    pub queue_bytes: usize,
    /// Restart points closer than this many output bytes to the start of their task do not
    /// start a new task (keeps tasks from being too small to be worth a hand-over).
    pub min_task_out: u64,
}

impl Default for ParOptions {
    fn default() -> Self {
        Self { threads: 4, memlimit_bytes: u64::MAX, queue_bytes: 128 << 20, min_task_out: 4 << 20 }
    }
}

/// What [`decompress_parallel`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParStats {
    /// Decompressed bytes passed to the consumer.
    pub bytes: u64,
    /// Independently decodable tasks the input was cut into.
    pub tasks: u64,
    /// Blocks in the input.
    pub blocks: u64,
    /// Streams in the input.
    pub streams: u64,
}

struct Piece {
    /// The output is `buf[..len]`.
    buf: Vec<u8>,
    len: usize,
    /// Checksum of the output alone, of the block's check kind (0 for kinds not computed).
    crc: u64,
    /// `buf` is a whole task's buffer (it goes back to the pool of those).
    whole: bool,
}

enum Work {
    /// Chunks arrive in pieces, each followed by `INPUT_PAD` zero bytes.
    Stream(Receiver<Vec<u8>>),
    /// All chunks of the task, followed by `INPUT_PAD` zero bytes, and their output size.
    Whole { data: Vec<u8>, unpacked: usize },
}

struct Task {
    dict_size: u32,
    check: CheckKind,
    work: Work,
    out: SyncSender<Result<Piece>>,
}

enum Order {
    /// A block begins; its filters before LZMA2, in file order.
    BlockStart { pre_filters: Vec<(u64, Vec<u8>)>, check: CheckKind },
    Task { check: CheckKind, pieces: Receiver<Result<Piece>> },
    BlockEnd { check: CheckKind, stored: Vec<u8>, uncompressed: u64 },
    End { tasks: u64, blocks: u64, streams: u64 },
}

// ---- checksum of a concatenation -------------------------------------------------------

const POLY32: u64 = 0xEDB8_8320;
const POLY64: u64 = 0xC96C_5795_D787_0F42;

/// Product of two polynomials modulo the CRC polynomial, in the reflected representation
/// (`1 << (width - 1)` is 1).
fn gf_mul(mut a: u64, mut b: u64, poly: u64, width: u32) -> u64 {
    let top = 1u64 << (width - 1);
    let mut p = 0;
    while a != 0 {
        if a & top != 0 {
            p ^= b;
        }
        a = (a << 1) & (top | (top - 1));
        b = if b & 1 != 0 { (b >> 1) ^ poly } else { b >> 1 };
    }
    p
}

/// `x^(8 * bytes)` modulo the CRC polynomial.
fn gf_x8n(mut bytes: u64, poly: u64, width: u32) -> u64 {
    let mut r = 1u64 << (width - 1);
    let mut sq = 1u64 << (width - 9); // x^8
    while bytes != 0 {
        if bytes & 1 != 0 {
            r = gf_mul(r, sq, poly, width);
        }
        sq = gf_mul(sq, sq, poly, width);
        bytes >>= 1;
    }
    r
}

/// CRC32 of `A ++ B` from the CRC32 of `A`, the CRC32 of `B` and the length of `B`.
pub fn crc32_combine(a: u32, b: u32, len_b: u64) -> u32 {
    (gf_mul(gf_x8n(len_b, POLY32, 32), a as u64, POLY32, 32) as u32) ^ b
}

/// CRC64 (the `.xz` one) of `A ++ B` from the CRC64 of `A`, of `B` and the length of `B`.
pub fn crc64_combine(a: u64, b: u64, len_b: u64) -> u64 {
    gf_mul(gf_x8n(len_b, POLY64, 64), a, POLY64, 64) ^ b
}

// ---- reader ------------------------------------------------------------------------------

fn need<S: Src>(src: &mut S, n: usize) -> Result<&[u8]> {
    let b = src.fill(n)?;
    if b.len() < n {
        return Err(Error::Truncated);
    }
    Ok(b)
}

/// Bounds the tasks that exist at a time. The reader takes a permit for each task it hands
/// out; the consumer gives it back when it starts on that task's output. (The order queue
/// itself is unbounded: it also carries block boundaries, which must not count, or a file of
/// many small blocks would keep most workers idle.)
struct Permits {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Permits {
    fn take(&self, cancel: &AtomicBool) -> std::result::Result<(), Stop> {
        let mut free = self.free.lock().unwrap();
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Stop);
            }
            if *free > 0 {
                *free -= 1;
                return Ok(());
            }
            free = self.freed.wait_timeout(free, std::time::Duration::from_millis(20)).unwrap().0;
        }
    }

    fn give(&self) {
        *self.free.lock().unwrap() += 1;
        self.freed.notify_one();
    }
}

struct Feeder<'a> {
    order: &'a Sender<Result<Order>>,
    permits: &'a Permits,
    pool: &'a Sender<Task>,
    cancel: &'a AtomicBool,
    queue_pieces: usize,
    /// Most output bytes of a task handed over whole.
    whole_out: u64,
    min_out: u64,
    /// Input queue of the task being fed, once it is streamed.
    cur: Option<SyncSender<Vec<u8>>>,
    /// Chunks read and not handed over yet: the whole task so far while `cur` is `None`,
    /// otherwise the next piece.
    piece: Vec<u8>,
    /// Dictionary size and check of the task being read.
    params: Option<(u32, CheckKind)>,
    task_out: u64,
    tasks: u64,
}

/// The consumer is gone (it failed or was satisfied): stop quietly.
struct Stop;

impl Feeder<'_> {
    fn dispatch(&mut self, work: Work, queue: usize) -> std::result::Result<(), Stop> {
        let (dict_size, check) = self.params.expect("a task is open");
        let (out_tx, out_rx) = sync_channel(queue);
        self.permits.take(self.cancel)?;
        self.order.send(Ok(Order::Task { check, pieces: out_rx })).map_err(|_| Stop)?;
        self.pool.send(Task { dict_size, check, work, out: out_tx }).map_err(|_| Stop)
    }

    fn take_piece(&mut self) -> Vec<u8> {
        let mut piece = std::mem::take(&mut self.piece);
        piece.resize(piece.len() + INPUT_PAD, 0);
        piece
    }

    /// Called after a chunk was added to `piece`.
    fn added(&mut self) -> std::result::Result<(), Stop> {
        if self.cur.is_none() {
            if self.piece.len() <= WHOLE_IN && self.task_out <= self.whole_out {
                return Ok(());
            }
            // Too long to hold back: stream it from here on.
            let (in_tx, in_rx) = sync_channel(IN_QUEUE);
            self.dispatch(Work::Stream(in_rx), self.queue_pieces)?;
            self.cur = Some(in_tx);
        } else if self.piece.len() < IN_PIECE {
            return Ok(());
        }
        let piece = self.take_piece();
        self.piece.reserve(IN_PIECE + (1 << 16) + MAX_HEADER + INPUT_PAD);
        self.cur.as_ref().expect("streaming").send(piece).map_err(|_| Stop)
    }

    fn end_task(&mut self) -> std::result::Result<(), Stop> {
        if !self.piece.is_empty() {
            let piece = self.take_piece();
            match self.cur.take() {
                Some(tx) => tx.send(piece).map_err(|_| Stop)?,
                None => self.dispatch(Work::Whole { data: piece, unpacked: self.task_out as usize }, 1)?,
            }
        }
        self.cur = None;
        self.params = None;
        self.task_out = 0;
        Ok(())
    }

    fn begin_task(&mut self, dict_size: u32, check: CheckKind) -> std::result::Result<(), Stop> {
        self.end_task()?;
        self.params = Some((dict_size, check));
        self.tasks += 1;
        Ok(())
    }
}

/// Parses the container, cuts each block into tasks and feeds them. `Ok(Err(Stop))`: the
/// consumer went away.
fn read_all<S: Src>(src: &mut S, f: &mut Feeder<'_>) -> Result<std::result::Result<(), Stop>> {
    macro_rules! go {
        ($e:expr) => {
            if let Err(Stop) = $e {
                return Ok(Err(Stop));
            }
        };
    }
    let mut streams = 0u64;
    let mut blocks = 0u64;
    loop {
        if streams > 0 {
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
            // Only a CRC of unfiltered output can be put together from the workers' pieces; a
            // SHA-256, and any check of a filtered block, is computed in order by the consumer.
            let combine = header.pre_filters.is_empty() && matches!(check, CheckKind::Crc32 | CheckKind::Crc64);
            let task_check = if combine { check } else { CheckKind::None };
            // Rejects filters this crate does not know before any work is handed out.
            FilterChain::new(&header.pre_filters)?;
            go!(f
                .order
                .send(Ok(Order::BlockStart { pre_filters: header.pre_filters.clone(), check }))
                .map_err(|_| Stop));
            let (mut payload_len, mut uncompressed) = (0u64, 0u64);
            let mut first = true;
            loop {
                let b = src.fill(MAX_HEADER + (1 << 16))?;
                let Some(hdr) = parse_header(b)? else {
                    src.consume(1);
                    payload_len += 1;
                    break;
                };
                let len = hdr.header_len as usize + hdr.packed as usize;
                if b.len() < len {
                    return Err(Error::Truncated);
                }
                if first && !hdr.kind.resets_dict() {
                    return Err(Error::Corrupt("first LZMA2 chunk does not reset the dictionary"));
                }
                if first || (hdr.kind.resets_dict() && f.task_out >= f.min_out) {
                    go!(f.begin_task(header.dict_size, task_check));
                }
                first = false;
                f.piece.extend_from_slice(&b[..len]);
                f.task_out += hdr.unpacked as u64;
                go!(f.added());
                src.consume(len);
                payload_len += len as u64;
                uncompressed += hdr.unpacked as u64;
            }
            go!(f.end_task());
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
            let stored = b[pad..tail].to_vec();
            src.consume(tail);
            go!(f.order.send(Ok(Order::BlockEnd { check, stored, uncompressed })).map_err(|_| Stop));
            records.push((header.len as u64 + payload_len + check.size() as u64, uncompressed));
            blocks += 1;
        }

        let max_len = 1 + 9 + 18 * records.len() + 3 + 4;
        let index_len = check_index(src.fill(max_len)?, &records)?;
        src.consume(index_len as usize);
        let ft = need(src, 12)?;
        if ft[10..12] != FOOTER_MAGIC {
            return Err(Error::Corrupt("missing .xz stream footer magic"));
        }
        if crc32(&ft[4..10]) != le32(&ft[..4]) {
            return Err(Error::Corrupt("stream footer CRC32 mismatch"));
        }
        if (le32(&ft[4..8]) as u64 + 1) * 4 != index_len {
            return Err(Error::Corrupt("stream footer backward size differs from the index size"));
        }
        if ft[8..10] != stream_flags {
            return Err(Error::Corrupt("stream footer flags differ from the header"));
        }
        src.consume(12);
        streams += 1;
    }
    if streams == 0 {
        return Err(Error::Truncated);
    }
    go!(f.order.send(Ok(Order::End { tasks: f.tasks, blocks, streams })).map_err(|_| Stop));
    Ok(Ok(()))
}

// ---- worker ------------------------------------------------------------------------------

/// Output buffers, reused: pieces of streamed tasks, and whole-task buffers.
#[derive(Default)]
struct BufPool {
    pieces: Mutex<Vec<Vec<u8>>>,
    whole: Mutex<Vec<Vec<u8>>>,
}

impl BufPool {
    fn piece(&self) -> Vec<u8> {
        let b = self.pieces.lock().unwrap().pop();
        b.unwrap_or_else(|| Vec::with_capacity(OUT_PIECE))
    }

    /// A buffer of at least `len` initialised bytes (their values are whatever was there).
    fn whole(&self, len: usize) -> Vec<u8> {
        let mut pool = self.whole.lock().unwrap();
        // The most recently returned buffer that is large enough.
        match pool.iter().rposition(|b| b.len() >= len) {
            Some(i) => pool.remove(i),
            None => {
                // None fits: drop one instead of keeping buffers that are too small.
                pool.pop();
                drop(pool);
                vec![0; len]
            }
        }
    }
}

fn checksum(check: CheckKind, crc: u64, data: &[u8]) -> u64 {
    match check {
        CheckKind::Crc32 => crc32_update(crc as u32, data) as u64,
        CheckKind::Crc64 => crc64_update(crc, data),
        _ => 0,
    }
}

fn decode_task(task: &Task, dec: &mut Option<(u32, BlockDecoder)>, bufs: &BufPool, memlimit: u64, cancel: &AtomicBool) -> Result<()> {
    match dec {
        Some((d, dec)) if *d == task.dict_size => dec.restart(),
        _ => *dec = Some((task.dict_size, BlockDecoder::new(task.dict_size, memlimit)?)),
    }
    let dec = &mut dec.as_mut().expect("just set").1;
    let next = |piece: &[u8], off: usize| -> Result<(crate::scan::ChunkHeader, usize, usize)> {
        let end = piece.len() - INPUT_PAD;
        let hdr = parse_header(&piece[off..end])?.ok_or(Error::Corrupt("end marker inside a task"))?;
        let start = off + hdr.header_len as usize;
        if start + hdr.packed as usize > end {
            return Err(Error::Truncated);
        }
        Ok((hdr, start, start + hdr.packed as usize))
    };
    match &task.work {
        Work::Whole { data, unpacked } => {
            let mut out = bufs.whole(*unpacked);
            let (mut off, mut pos, mut crc) = (0, 0, 0u64);
            while off < data.len() - INPUT_PAD {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let (hdr, start, end) = next(data, off)?;
                dec.decode_at(&hdr, &data[start..], &mut out, pos)?;
                // While the chunk is still in the cache.
                let len = hdr.unpacked as usize;
                crc = checksum(task.check, crc, &out[pos..pos + len]);
                pos += len;
                off = end;
            }
            if pos != *unpacked {
                return Err(Error::Corrupt("task output differs from its chunk headers"));
            }
            let _ = task.out.send(Ok(Piece { buf: out, len: pos, crc, whole: true }));
        }
        Work::Stream(input) => {
            let mut out = bufs.piece();
            // `false`: the consumer is gone.
            let send = |out: Vec<u8>| -> bool {
                let crc = checksum(task.check, 0, &out);
                !cancel.load(Ordering::Relaxed) && task.out.send(Ok(Piece { len: out.len(), buf: out, crc, whole: false })).is_ok()
            };
            for piece in input.iter() {
                let mut off = 0;
                while off < piece.len() - INPUT_PAD {
                    let (hdr, start, end) = next(&piece, off)?;
                    if out.len() + hdr.unpacked as usize > out.capacity() && !out.is_empty() {
                        if !send(out) {
                            return Ok(());
                        }
                        out = bufs.piece();
                    }
                    out.extend_from_slice(dec.decode_in_plain(&hdr, &piece[start..])?);
                    off = end;
                }
            }
            if !out.is_empty() {
                send(out);
            }
        }
    }
    Ok(())
}

fn worker(tasks: &Mutex<Receiver<Task>>, bufs: &BufPool, memlimit: u64, cancel: &AtomicBool) {
    let mut dec = None;
    loop {
        let task = tasks.lock().unwrap().recv();
        let Ok(task) = task else { return };
        if let Err(e) = decode_task(&task, &mut dec, bufs, memlimit, cancel) {
            let _ = task.out.send(Err(e));
        }
    }
}

// ---- consumer ----------------------------------------------------------------------------

/// Decodes every stream and block read from `reader`, up to `opts.threads` restart-point
/// tasks at a time, calling `consumer` on the calling thread with the output in file order.
/// Delta and BCJ filters are applied, and CRC32, CRC64 and SHA-256 block checks verified.
pub fn decompress_parallel<R: Read + Send>(
    reader: R,
    opts: ParOptions,
    consumer: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<ParStats> {
    struct Borrowing<'a>(&'a mut dyn FnMut(&[u8]) -> io::Result<()>);
    impl PieceSink for Borrowing<'_> {
        fn bytes(&mut self, b: &[u8]) -> io::Result<()> {
            (self.0)(b)
        }
    }
    decompress_parallel_sink(reader, opts, &mut Borrowing(consumer))
}

/// Receiver of the output of [`decompress_parallel_sink`], in file order.
pub trait PieceSink {
    /// The next bytes of output.
    fn bytes(&mut self, b: &[u8]) -> io::Result<()>;
    /// The next bytes of output as a buffer the sink may keep (all of `buf` is output).
    /// Returns a buffer for the decoder to reuse (`buf` itself, or another one; its contents
    /// are discarded). Only the output of streamed tasks arrives this way, which spares a
    /// copy.
    fn owned(&mut self, buf: Vec<u8>) -> io::Result<Vec<u8>> {
        self.bytes(&buf)?;
        Ok(buf)
    }
}

/// [`decompress_parallel`] for a consumer that can take ownership of output buffers.
pub fn decompress_parallel_sink<R: Read + Send>(
    reader: R,
    opts: ParOptions,
    sink: &mut dyn PieceSink,
) -> Result<ParStats> {
    let threads = opts.threads.max(1);
    // Output buffers are reused: as many are kept as can be in use at once.
    let pool_cap = (threads + 3) * (opts.queue_bytes / OUT_PIECE).max(1);
    let cancel = AtomicBool::new(false);
    let bufs = BufPool::default();
    let permits = Permits { free: Mutex::new(threads + 1), freed: Condvar::new() };
    let permits = &permits;
    let (pool_tx, pool_rx) = channel::<Task>();
    let pool_rx = Mutex::new(pool_rx);
    std::thread::scope(|s| {
        // `threads + 1` tasks may wait here, one more is being consumed and one more is
        // held by the reader: `threads + 3` exist at most.
        let (order_tx, order_rx) = channel::<Result<Order>>();

        for i in 0..threads {
            let (pool_rx, bufs, cancel) = (&pool_rx, &bufs, &cancel);
            std::thread::Builder::new()
                .name(format!("bxz-dec-{i}"))
                .spawn_scoped(s, move || worker(pool_rx, bufs, opts.memlimit_bytes, cancel))
                .expect("spawn decoder thread");
        }
        let cancel_ref = &cancel;
        std::thread::Builder::new()
            .name("bxz-read".into())
            .spawn_scoped(s, move || {
                let mut src = ReadSrc::new(reader, 4 << 20);
                let mut f = Feeder {
                    order: &order_tx,
                    permits,
                    pool: &pool_tx,
                    cancel: cancel_ref,
                    queue_pieces: (opts.queue_bytes / OUT_PIECE).max(1),
                    whole_out: opts.queue_bytes as u64,
                    min_out: opts.min_task_out,
                    cur: None,
                    piece: Vec::new(),
                    params: None,
                    task_out: 0,
                    tasks: 0,
                };
                if let Err(e) = read_all(&mut src, &mut f) {
                    // Close the open task first, so that its output precedes the error.
                    let _ = f.end_task();
                    let _ = order_tx.send(Err(e));
                }
            })
            .expect("spawn reader thread");

        let mut stats = ParStats::default();
        let (mut crc, mut block_bytes) = (0u64, 0u64);
        // For blocks whose check cannot be combined from the pieces (see `read_all`).
        let mut chain = FilterChain::new(&[])?;
        let mut ck: Option<Checker> = None;
        let mut ended = false;
        let mut run = || -> Result<()> {
            for item in order_rx.iter() {
                match item? {
                    Order::BlockStart { pre_filters, check } => {
                        chain = FilterChain::new(&pre_filters)?;
                        let combine = chain.is_empty() && matches!(check, CheckKind::Crc32 | CheckKind::Crc64);
                        ck = (!combine).then(|| Checker::new(check));
                    }
                    Order::Task { check, pieces } => {
                        permits.give();
                        for p in pieces.iter() {
                            let p = p?;
                            let n = p.len as u64;
                            crc = match check {
                                CheckKind::Crc32 => crc32_combine(crc as u32, p.crc as u32, n) as u64,
                                CheckKind::Crc64 => crc64_combine(crc, p.crc, n),
                                _ => 0,
                            };
                            block_bytes += n;
                            let mut b = p.buf;
                            match ck.as_mut() {
                                None if !p.whole && b.len() == p.len => {
                                    b = sink.owned(b)?;
                                    stats.bytes += n;
                                }
                                None => {
                                    sink.bytes(&b[..p.len])?;
                                    stats.bytes += n;
                                }
                                Some(ck) if chain.is_empty() => {
                                    ck.update(&b[..p.len]);
                                    sink.bytes(&b[..p.len])?;
                                    stats.bytes += n;
                                }
                                Some(ck) => chain.push(&b[..p.len], &mut |b| {
                                    ck.update(b);
                                    stats.bytes += b.len() as u64;
                                    sink.bytes(b)
                                })?,
                            }
                            if p.whole {
                                let mut pool = bufs.whole.lock().unwrap();
                                if pool.len() < threads + 3 {
                                    pool.push(b);
                                }
                            } else {
                                b.clear();
                                if b.capacity() < OUT_PIECE {
                                    // A sink that keeps buffers may hand back a smaller one.
                                    b.reserve_exact(OUT_PIECE);
                                }
                                let mut pool = bufs.pieces.lock().unwrap();
                                if pool.len() < pool_cap {
                                    pool.push(b);
                                }
                            }
                        }
                    }
                    Order::BlockEnd { check, stored, uncompressed } => {
                        if block_bytes != uncompressed {
                            return Err(Error::Corrupt("block output differs from its chunk headers"));
                        }
                        let ok = match ck.take() {
                            Some(mut ck) => {
                                chain.finish(&mut |b| {
                                    ck.update(b);
                                    stats.bytes += b.len() as u64;
                                    sink.bytes(b)
                                })?;
                                ck.matches(&stored)
                            }
                            None => match check {
                                CheckKind::Crc32 => stored == (crc as u32).to_le_bytes(),
                                CheckKind::Crc64 => stored == crc.to_le_bytes(),
                                _ => true,
                            },
                        };
                        if !ok {
                            return Err(Error::Corrupt("block check mismatch"));
                        }
                        crc = 0;
                        block_bytes = 0;
                    }
                    Order::End { tasks, blocks, streams } => {
                        stats.tasks = tasks;
                        stats.blocks = blocks;
                        stats.streams = streams;
                        ended = true;
                    }
                }
            }
            Ok(())
        };
        let res = run();
        cancel.store(true, Ordering::Relaxed);
        drop(order_rx);
        res?;
        if !ended {
            return Err(Error::Corrupt("input ended without a complete stream"));
        }
        Ok(stats)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_checksums_equal_the_checksum_of_the_whole() {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        for cut in [0, 1, 7, 8, 255, 256, 4096, 65_535, 65_536, 69_999, 70_000] {
            let (a, b) = data.split_at(cut);
            assert_eq!(crc32_combine(crc32_update(0, a), crc32_update(0, b), b.len() as u64), crc32_update(0, &data), "crc32 {cut}");
            assert_eq!(crc64_combine(crc64_update(0, a), crc64_update(0, b), b.len() as u64), crc64_update(0, &data), "crc64 {cut}");
        }
    }
}
