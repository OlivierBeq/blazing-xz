//! Python bindings of blazing-xz: the `blazing_xz._core` extension module.
//!
//! The public Python API lives in `python/blazing_xz/`; this module provides its building
//! blocks. Every decode runs with the GIL released. Errors of the decoder are raised as the
//! exception classes of `blazing_xz._errors` (defined in Python, so that `TruncatedError` can
//! also be an `EOFError`).

use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use blazing_xz::direct::Direct;
use blazing_xz::par::{decompress_parallel, ParOptions};
use blazing_xz::{detect_format, read_layout, CheckKind, Error, FileInput, Format, Options, ReadAt, Reader, ReaderOptions};
use pyo3::buffer::PyBuffer;
use pyo3::exceptions::{PyMemoryError, PyOSError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict};
use pyo3::{ffi, intern};

/// Output bytes between two checks for Ctrl+C during a long decode.
const SIGNAL_CHECK_EVERY: u64 = 64 << 20;

// ---- errors ----------------------------------------------------------------------------

/// The decoder's error classes, by their name in `blazing_xz._errors`.
#[derive(Clone, Copy)]
enum Kind {
    Corrupt,
    Truncated,
    Unsupported,
    MemoryLimit,
}

fn raise(py: Python<'_>, kind: Kind, msg: String) -> PyErr {
    let name = match kind {
        Kind::Corrupt => "CorruptError",
        Kind::Truncated => "TruncatedError",
        Kind::Unsupported => "UnsupportedError",
        Kind::MemoryLimit => "MemoryLimitError",
    };
    let cls = match py
        .import("blazing_xz._errors")
        .and_then(|m| m.getattr(name))
    {
        Ok(cls) => cls,
        Err(e) => return e,
    };
    match cls.call1((msg,)) {
        Ok(value) => PyErr::from_value(value),
        Err(e) => e,
    }
}

/// An `OSError` (or the subclass its errno selects) naming `path`.
fn os_error(py: Python<'_>, e: &io::Error, path: &Path) -> PyErr {
    let Some(code) = e.raw_os_error() else {
        return PyOSError::new_err(format!("{e}: {}", path.display()));
    };
    let path = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        // A Windows error code, not an errno: Python maps `winerror` to the errno.
        let msg = e.to_string();
        let strerror = msg
            .strip_suffix(&format!(" (os error {code})"))
            .unwrap_or(&msg)
            .to_owned();
        return PyOSError::new_err((code, strerror, path, code));
    }
    let strerror = py
        .import("os")
        .and_then(|os| os.call_method1("strerror", (code,)))
        .and_then(|s| s.extract::<String>())
        .unwrap_or_else(|_| e.to_string());
    PyOSError::new_err((code, strerror, path))
}

fn from_error(py: Python<'_>, e: Error) -> PyErr {
    let msg = e.to_string();
    match e {
        Error::Io(e) => from_io(py, e),
        Error::Truncated => raise(py, Kind::Truncated, msg),
        Error::Corrupt(_) => raise(py, Kind::Corrupt, msg),
        Error::Unsupported(_) => raise(py, Kind::Unsupported, msg),
        Error::MemLimit { .. } => raise(py, Kind::MemoryLimit, msg),
    }
}

/// An error from a [`Reader`]: the decoder's errors arrive as `io::Error` of the kinds
/// listed on `Reader`; anything else is a real I/O error.
fn from_io(py: Python<'_>, e: io::Error) -> PyErr {
    let kind = match e.kind() {
        io::ErrorKind::UnexpectedEof => Kind::Truncated,
        io::ErrorKind::InvalidData => Kind::Corrupt,
        io::ErrorKind::OutOfMemory => Kind::MemoryLimit,
        io::ErrorKind::Unsupported => Kind::Unsupported,
        _ => return PyErr::from(e),
    };
    raise(py, kind, e.to_string())
}

/// Polls for Ctrl+C from inside a decode that runs without the GIL, on the calling thread.
struct Signals {
    next: u64,
    err: Option<PyErr>,
}

impl Signals {
    fn new() -> Self {
        Self {
            next: SIGNAL_CHECK_EVERY,
            err: None,
        }
    }

    /// `done`: output bytes so far. Fails (and keeps the Python exception) once a signal
    /// handler raised, for instance `KeyboardInterrupt`.
    fn poll(&mut self, done: u64) -> io::Result<()> {
        if done < self.next {
            return Ok(());
        }
        self.next = done + SIGNAL_CHECK_EVERY;
        if let Err(e) = Python::attach(|py| py.check_signals()) {
            self.err = Some(e);
            return Err(io::Error::other("interrupted"));
        }
        Ok(())
    }
}

// ---- options ---------------------------------------------------------------------------

fn threads_of(threads: usize) -> usize {
    match threads {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
        n => n,
    }
}

fn reader_options(
    threads: usize,
    memlimit: Option<u64>,
    lzip_trailing_data: bool,
) -> ReaderOptions {
    ReaderOptions {
        threads,
        memlimit_bytes: memlimit.unwrap_or(u64::MAX),
        lzip_trailing_data,
    }
}

// ---- decompress(): bytes in, bytes out --------------------------------------------------

/// A contiguous bytes-like object, viewed as a slice for as long as the view lives.
struct Input {
    buf: PyBuffer<u8>,
}

impl Input {
    fn new(obj: &Bound<'_, PyAny>) -> PyResult<Self> {
        let buf = PyBuffer::<u8>::get(obj)?;
        if !buf.is_c_contiguous() {
            return Err(PyValueError::new_err(
                "data must be a contiguous bytes-like object",
            ));
        }
        Ok(Self { buf })
    }

    fn bytes(&self) -> &[u8] {
        let len = self.buf.len_bytes();
        if len == 0 {
            return &[];
        }
        // SAFETY: the buffer is contiguous, `len` bytes long, and kept alive (and, for
        // resizable objects such as `bytearray`, unresizable) by the view in `self.buf`.
        // The caller must not modify it during the call, as documented.
        unsafe { std::slice::from_raw_parts(self.buf.buf_ptr() as *const u8, len) }
    }
}

/// The output size the container declares, when it does: the index of an `.xz` file, the
/// header of a `.lzma` file, the trailers of a `.lz` file. The decoder checks it against
/// the data.
fn declared_size(input: &[u8]) -> Option<u64> {
    match detect_format(input)? {
        Format::Xz => read_layout(input).ok().map(|l| l.uncompressed_size()),
        Format::Lzma => {
            let size = u64::from_le_bytes(input[5..13].try_into().ok()?);
            (size != u64::MAX).then_some(size)
        }
        Format::Lzip => lzip_members(input).map(|(size, _)| size),
    }
}

/// Total output size and member count of a `.lz` input, from its trailers, walking back
/// from the end. `None` if a trailer does not lead to a member's magic (trailing data,
/// truncation or corruption: the decoder reports which).
fn lzip_members<I: ReadAt + ?Sized>(input: &I) -> Option<(u64, u64)> {
    let mut end = input.len();
    let (mut total, mut members) = (0u64, 0u64);
    while end > 0 {
        let mut t = [0u8; 20];
        read_exact_at(input, end.checked_sub(20)?, &mut t).ok()?;
        let data = u64::from_le_bytes(t[4..12].try_into().ok()?);
        let member = u64::from_le_bytes(t[12..20].try_into().ok()?);
        if member < 26 || member > end {
            return None;
        }
        let mut magic = [0u8; 4];
        read_exact_at(input, end - member, &mut magic).ok()?;
        if &magic != b"LZIP" {
            return None;
        }
        total = total.checked_add(data)?;
        members += 1;
        end -= member;
    }
    (members > 0).then_some((total, members))
}

fn read_exact_at<I: ReadAt + ?Sized>(
    input: &I,
    mut off: u64,
    mut buf: &mut [u8],
) -> io::Result<()> {
    while !buf.is_empty() {
        let n = input.read_at(off, buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        off += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// Decodes `input` on the calling thread (or, for `.xz` with `threads > 1`, on worker
/// threads with the output arriving on this one), handing the output to `consumer`.
fn decode_slice(
    input: &[u8],
    threads: usize,
    opts: Options,
    consumer: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64, Error> {
    let threads = threads_of(threads);
    if threads > 1 && detect_format(input) == Some(Format::Xz) {
        let par = ParOptions {
            threads,
            memlimit_bytes: opts.memlimit_bytes,
            ..ParOptions::default()
        };
        return decompress_parallel(input, par, consumer).map(|s| s.bytes);
    }
    struct Consume<'a>(&'a mut dyn FnMut(&[u8]) -> io::Result<()>);
    impl Write for Consume<'_> {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            (self.0)(b)?;
            Ok(b.len())
        }
        fn write_all(&mut self, b: &[u8]) -> io::Result<()> {
            (self.0)(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    blazing_xz::decompress_slice(input, &mut Consume(consumer), opts)
}

/// Where the output of [`decompress`] goes.
enum Out {
    /// The storage of a new `bytes` object of the declared size (address, size), written
    /// through raw pointers only: it is not initialised before.
    Fixed {
        ptr: usize,
        len: usize,
        pos: usize,
        overflow: bool,
    },
    /// The size is not declared: the output grows in a vector, copied into `bytes` at the end.
    Growing(Vec<u8>),
}

impl Out {
    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        match self {
            Out::Fixed {
                ptr,
                len,
                pos,
                overflow,
            } => {
                if b.len() > *len - *pos {
                    *overflow = true;
                    return Err(io::Error::other("more output than the container declares"));
                }
                // SAFETY: `ptr..ptr + len` is the storage of a `bytes` object owned by the
                // caller and not shared yet; `pos + b.len() <= len`.
                unsafe {
                    std::ptr::copy_nonoverlapping(b.as_ptr(), (*ptr as *mut u8).add(*pos), b.len())
                };
                *pos += b.len();
                Ok(())
            }
            Out::Growing(v) => {
                v.try_reserve(b.len())
                    .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
                v.extend_from_slice(b);
                Ok(())
            }
        }
    }
}

/// Runs the decode of [`decompress`] without the GIL, and turns its outcome into a result.
fn run_decode(
    py: Python<'_>,
    input: &[u8],
    threads: usize,
    opts: Options,
    out: &mut Out,
) -> PyResult<()> {
    let mut signals = Signals::new();
    let res = py.detach(|| {
        let mut done = 0u64;
        decode_slice(input, threads, opts, &mut |b| {
            out.put(b)?;
            done += b.len() as u64;
            signals.poll(done)
        })
    });
    if let Some(e) = signals.err {
        return Err(e);
    }
    let short = matches!(out, Out::Fixed { len, pos, .. } if pos != len);
    match res {
        Err(_) if matches!(out, Out::Fixed { overflow: true, .. }) => Err(raise(
            py,
            Kind::Corrupt,
            "compressed data is corrupt: more output than the container declares".into(),
        )),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::OutOfMemory => {
            Err(PyMemoryError::new_err("out of memory for the output"))
        }
        Err(e) => Err(from_error(py, e)),
        Ok(_) if short => Err(raise(
            py,
            Kind::Corrupt,
            "compressed data is corrupt: less output than the container declares".into(),
        )),
        Ok(_) => Ok(()),
    }
}

/// A new uninitialised `bytes` object of `len` bytes and the address of its storage.
fn new_bytes(py: Python<'_>, len: usize) -> Option<(Bound<'_, PyBytes>, usize)> {
    let len = isize::try_from(len).ok()?;
    // SAFETY: a new uninitialised object; callers write every byte before returning it.
    unsafe {
        let p = ffi::PyBytes_FromStringAndSize(std::ptr::null(), len as ffi::Py_ssize_t);
        let obj = Bound::from_owned_ptr_or_err(py, p).ok()?;
        Some((
            obj.cast_into_unchecked::<PyBytes>(),
            ffi::PyBytes_AsString(p) as usize,
        ))
    }
}

/// A new `bytes(len)` object and the address of its storage; `None` if it is shared
/// (Python caches empty and single-byte `bytes`) or cannot be allocated.
fn zeroed_bytes(py: Python<'_>, len: usize) -> Option<(Bound<'_, PyBytes>, usize)> {
    if len < 2 {
        return None;
    }
    let obj = py.get_type::<PyBytes>().call1((len,)).ok()?;
    let obj = obj.cast_into::<PyBytes>().ok()?;
    // SAFETY: `obj` is a `bytes` object, which the two calls only look at.
    let (refs, ptr) = unsafe { (ffi::Py_REFCNT(obj.as_ptr()), ffi::PyBytes_AsString(obj.as_ptr())) };
    (refs == 1 && !ptr.is_null() && obj.as_bytes().len() == len).then_some((obj, ptr as usize))
}

/// Decompresses a bytes-like object holding `.xz`, `.lzma` or `.lz` data; see
/// `blazing_xz.decompress`.
#[pyfunction]
#[pyo3(signature = (data, *, threads = 1, memlimit = None, lzip_trailing_data = false))]
fn decompress<'py>(
    py: Python<'py>,
    data: &Bound<'py, PyAny>,
    threads: usize,
    memlimit: Option<u64>,
    lzip_trailing_data: bool,
) -> PyResult<Bound<'py, PyBytes>> {
    let input = Input::new(data)?;
    let input = input.bytes();
    let opts = Options {
        memlimit_bytes: memlimit.unwrap_or(u64::MAX),
        lzip_trailing_data,
    };

    // An `.xz` file without filters is decoded straight into the `bytes` object
    // (`blazing_xz::direct`), unless several threads can share it.
    let one_thread = |d: &Direct| threads_of(threads) == 1 || d.parts(ParOptions::default().min_task_out) <= 1;
    if let Some(direct) = Direct::new(input).filter(one_thread) {
        let len = direct.size();
        if let Some((obj, ptr)) = zeroed_bytes(py, len) {
            // Written once, front to back: ask for huge pages.
            blazing_xz::prefer_huge_pages(ptr as *const u8, len);
            let mut signals = Signals::new();
            let res = py.detach(|| {
                // SAFETY: the storage of the new object, which nothing else refers to yet.
                let out = unsafe { std::slice::from_raw_parts_mut(ptr as *mut u8, len) };
                direct.decode(out, opts.memlimit_bytes, &mut |done| signals.poll(done))
            });
            if let Some(e) = signals.err {
                return Err(e);
            }
            // On error the object is dropped here: Python never sees its bytes.
            res.map_err(|e| from_error(py, e))?;
            return Ok(obj);
        }
    }

    // With the size known, the output is written into the `bytes` object as it is decoded.
    // A size too large to allocate is not trusted (the data may be corrupt): the output
    // then grows as it is decoded, and the decoder says what is wrong.
    if let Some(len) = declared_size(input).and_then(|n| usize::try_from(n).ok()) {
        if let Some((obj, ptr)) = new_bytes(py, len) {
            // Written once, front to back: ask for huge pages.
            blazing_xz::prefer_huge_pages(ptr as *const u8, len);
            let mut out = Out::Fixed {
                ptr,
                len,
                pos: 0,
                overflow: false,
            };
            run_decode(py, input, threads, opts, &mut out)?;
            return Ok(obj);
        }
    }
    let mut out = Out::Growing(Vec::new());
    run_decode(py, input, threads, opts, &mut out)?;
    let Out::Growing(v) = out else { unreachable!() };
    Ok(PyBytes::new(py, &v))
}

// ---- decompress_file(): file to file -------------------------------------------------------

/// Decompresses the file `src` into the file `dst`; see `blazing_xz.decompress_file`.
#[pyfunction]
#[pyo3(signature = (src, dst, *, threads = 1, memlimit = None, lzip_trailing_data = false))]
fn decompress_file(
    py: Python<'_>,
    src: PathBuf,
    dst: PathBuf,
    threads: usize,
    memlimit: Option<u64>,
    lzip_trailing_data: bool,
) -> PyResult<u64> {
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(&src), std::fs::canonicalize(&dst)) {
        if a == b {
            return Err(PyValueError::new_err("src and dst are the same file"));
        }
    }
    let mut reader = Reader::open(&src, reader_options(threads, memlimit, lzip_trailing_data))
        .map_err(|e| os_error(py, &e, &src))?;
    let mut file = File::create(&dst).map_err(|e| os_error(py, &e, &dst))?;

    enum Failed {
        Decode(io::Error),
        Write(io::Error),
        Interrupted,
    }
    let mut signals = Signals::new();
    let res = py.detach(|| {
        let mut total = 0u64;
        loop {
            let buf = reader.fill_buf().map_err(Failed::Decode)?;
            if buf.is_empty() {
                break;
            }
            let n = buf.len();
            file.write_all(buf).map_err(Failed::Write)?;
            reader.consume(n);
            total += n as u64;
            signals.poll(total).map_err(|_| Failed::Interrupted)?;
        }
        Ok(total)
    });
    drop(file);
    let err = match res {
        Ok(total) => return Ok(total),
        Err(Failed::Decode(e)) => from_io(py, e),
        Err(Failed::Write(e)) => os_error(py, &e, &dst),
        Err(Failed::Interrupted) => signals.err.take().expect("set when interrupted"),
    };
    // Nothing half-written is left behind.
    py.detach(|| drop(reader));
    let _ = std::fs::remove_file(&dst);
    Err(err)
}

// ---- _Decoder: the stream behind BlazingXZFile -------------------------------------------

/// Reads a Python binary file object, for a [`Reader`] running on its own threads.
struct PyFileRead {
    file: Py<PyAny>,
    /// The exception the file object raised, re-raised by the reading side.
    err: Arc<Mutex<Option<PyErr>>>,
    /// Set when the decoder is closed: no more calls into Python.
    stop: Arc<AtomicBool>,
}

impl Read for PyFileRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("the decoder is closed"));
        }
        let res = Python::attach(|py| -> PyResult<usize> {
            let data = self
                .file
                .bind(py)
                .call_method1(intern!(py, "read"), (buf.len(),))?;
            if data.is_none() {
                return Err(PyValueError::new_err(
                    "the file object returned None (non-blocking files are not supported)",
                ));
            }
            let n = if let Ok(b) = data.cast::<PyBytes>() {
                let b = b.as_bytes();
                buf.get_mut(..b.len())
                    .ok_or_else(too_much)?
                    .copy_from_slice(b);
                b.len()
            } else {
                let v = PyBuffer::<u8>::get(&data)
                    .map_err(|_| {
                        PyTypeError::new_err("the file object's read() must return bytes")
                    })?
                    .to_vec(py)?;
                buf.get_mut(..v.len())
                    .ok_or_else(too_much)?
                    .copy_from_slice(&v);
                v.len()
            };
            Ok(n)
        });
        res.map_err(|e| {
            *lock(&self.err) = Some(e);
            io::Error::other("the file object raised an exception")
        })
    }
}

fn too_much() -> PyErr {
    PyValueError::new_err("the file object's read() returned more bytes than requested")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Decompressed bytes of a file or binary file object; the raw stream under
/// `blazing_xz.BlazingXZFile`.
#[pyclass(module = "blazing_xz._core", name = "_Decoder", frozen)]
struct Decoder {
    reader: Mutex<Option<Reader>>,
    err: Arc<Mutex<Option<PyErr>>>,
    stop: Arc<AtomicBool>,
}

impl Decoder {
    fn with_reader(reader: Reader, err: Arc<Mutex<Option<PyErr>>>, stop: Arc<AtomicBool>) -> Self {
        Self {
            reader: Mutex::new(Some(reader)),
            err,
            stop,
        }
    }

    /// Runs `f` on the reader without the GIL (the reader's threads may need it to read a
    /// Python file object, and another Python thread may hold the lock).
    fn with<T: Send>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&mut Reader) -> io::Result<T> + Send,
    ) -> PyResult<T> {
        let res = py.detach(|| match lock(&self.reader).as_mut() {
            Some(r) => Ok(f(r)),
            None => Err(()),
        });
        match res {
            Err(()) => Err(PyValueError::new_err("I/O operation on closed file.")),
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(match lock(&self.err).take() {
                Some(pe) => pe,
                None => from_io(py, e),
            }),
        }
    }

    fn shut(&self, py: Python<'_>) {
        self.stop.store(true, Ordering::Release);
        // Dropping the reader joins its decode thread, which may be waiting on a read of a
        // Python file object: that read needs the GIL.
        py.detach(|| drop(lock(&self.reader).take()));
    }
}

#[pymethods]
impl Decoder {
    /// Decodes the file at `path`.
    #[staticmethod]
    #[pyo3(signature = (path, *, threads = 1, memlimit = None, lzip_trailing_data = false))]
    fn from_path(
        py: Python<'_>,
        path: PathBuf,
        threads: usize,
        memlimit: Option<u64>,
        lzip_trailing_data: bool,
    ) -> PyResult<Self> {
        let opts = reader_options(threads, memlimit, lzip_trailing_data);
        let reader = Reader::open(&path, opts).map_err(|e| os_error(py, &e, &path))?;
        Ok(Self::with_reader(reader, Arc::default(), Arc::default()))
    }

    /// Decodes what the binary file object `file` yields, reading it from the decoder's
    /// threads.
    #[staticmethod]
    #[pyo3(signature = (file, *, threads = 1, memlimit = None, lzip_trailing_data = false))]
    fn from_file(
        file: Py<PyAny>,
        threads: usize,
        memlimit: Option<u64>,
        lzip_trailing_data: bool,
    ) -> Self {
        let err = Arc::<Mutex<Option<PyErr>>>::default();
        let stop = Arc::<AtomicBool>::default();
        let input = PyFileRead {
            file,
            err: Arc::clone(&err),
            stop: Arc::clone(&stop),
        };
        let reader = Reader::new(input, reader_options(threads, memlimit, lzip_trailing_data));
        Self::with_reader(reader, err, stop)
    }

    /// Fills as much of the writable buffer `buf` as one hand-over of the decoder allows;
    /// returns the byte count, 0 at the end.
    fn readinto(&self, py: Python<'_>, buf: &Bound<'_, PyAny>) -> PyResult<usize> {
        let view = PyBuffer::<u8>::get(buf)?;
        if view.readonly() || !view.is_c_contiguous() {
            return Err(PyTypeError::new_err(
                "readinto() needs a writable contiguous buffer",
            ));
        }
        let (ptr, len) = (view.buf_ptr() as usize, view.len_bytes());
        if len == 0 {
            return Ok(0);
        }
        self.with(py, move |r| {
            // SAFETY: the view keeps `buf` alive and unresizable for the call; Python code
            // does not touch it meanwhile (`readinto` is called by `io.BufferedReader` with
            // its own buffer, or by the caller who handed it over).
            let out = unsafe { std::slice::from_raw_parts_mut(ptr as *mut u8, len) };
            r.read(out)
        })
    }

    /// The rest of the output as one `bytes` object.
    fn readall<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let mut signals = Signals::new();
        let mut oom = false;
        let res = self.with(py, |r| {
            let mut v = Vec::new();
            loop {
                let buf = r.fill_buf()?;
                if buf.is_empty() {
                    return Ok(v);
                }
                if v.try_reserve(buf.len()).is_err() {
                    oom = true;
                    return Err(io::Error::other("out of memory"));
                }
                v.extend_from_slice(buf);
                let n = buf.len();
                r.consume(n);
                signals.poll(v.len() as u64)?;
            }
        });
        if let Some(e) = signals.err {
            return Err(e);
        }
        if oom {
            return Err(PyMemoryError::new_err("out of memory for the output"));
        }
        Ok(PyBytes::new(py, &res?))
    }

    /// Discards up to `n` bytes of output; returns how many were discarded (fewer only at
    /// the end).
    fn skip(&self, py: Python<'_>, n: u64) -> PyResult<u64> {
        self.with(py, move |r| {
            let mut left = n;
            while left > 0 {
                let avail = r.fill_buf()?.len() as u64;
                if avail == 0 {
                    break;
                }
                let k = avail.min(left);
                r.consume(k as usize);
                left -= k;
            }
            Ok(n - left)
        })
    }

    /// Stops the decoder and frees its memory. Further reads fail.
    fn close(&self, py: Python<'_>) {
        self.shut(py);
    }

    #[getter]
    fn closed(&self) -> bool {
        lock(&self.reader).is_none()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(r) = self
            .reader
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            Python::attach(|py| py.detach(|| drop(r)));
        }
    }
}

// ---- info() ----------------------------------------------------------------------------

fn check_name(c: CheckKind) -> String {
    match c {
        CheckKind::None => "none".into(),
        CheckKind::Crc32 => "crc32".into(),
        CheckKind::Crc64 => "crc64".into(),
        CheckKind::Sha256 => "sha256".into(),
        CheckKind::Unknown(n) => format!("unknown-{n}-bytes"),
    }
}

/// What the headers, index and trailers of a compressed file say.
struct Facts {
    format: &'static str,
    compressed_size: u64,
    uncompressed_size: Option<u64>,
    streams: Option<u64>,
    blocks: Option<u64>,
    check: Option<String>,
    dict_size: Option<u64>,
}

fn facts<I: ReadAt + ?Sized>(input: &I) -> Result<Facts, Error> {
    let mut head = [0u8; 13];
    let n = input.read_at(0, &mut head)?.min(13);
    let mut got = n;
    while got < 13 {
        let k = input.read_at(got as u64, &mut head[got..])?;
        if k == 0 {
            break;
        }
        got += k;
    }
    let head = &head[..got];
    let compressed_size = input.len();
    let base = Facts {
        format: "",
        compressed_size,
        uncompressed_size: None,
        streams: None,
        blocks: None,
        check: None,
        dict_size: None,
    };
    match detect_format(head) {
        None => Err(if got < 13 {
            Error::Truncated
        } else {
            Error::Corrupt("file format not recognized")
        }),
        Some(Format::Xz) => {
            let layout = read_layout(input)?;
            let mut checks = layout.blocks.iter().map(|b| b.check);
            let first = checks.next();
            let check = first.map(|c| {
                if checks.all(|d| d == c) {
                    check_name(c)
                } else {
                    "mixed".into()
                }
            });
            Ok(Facts {
                format: "xz",
                uncompressed_size: Some(layout.uncompressed_size()),
                streams: Some(layout.streams as u64),
                blocks: Some(layout.blocks.len() as u64),
                check,
                dict_size: layout.blocks.iter().map(|b| b.dict_size as u64).max(),
                ..base
            })
        }
        Some(Format::Lzma) => {
            let dict = u32::from_le_bytes(head[1..5].try_into().expect("4 bytes")) as u64;
            let size = u64::from_le_bytes(head[5..13].try_into().expect("8 bytes"));
            Ok(Facts {
                format: "lzma",
                uncompressed_size: (size != u64::MAX).then_some(size),
                streams: Some(1),
                check: Some("none".into()),
                dict_size: Some(dict),
                ..base
            })
        }
        Some(Format::Lzip) => {
            let members = lzip_members(input);
            let dict = head.get(5).map(|&coded| {
                let (log, frac) = ((coded & 0x1F) as u32, (coded >> 5) as u64);
                (1u64 << log.min(40)) - (frac << log.saturating_sub(4))
            });
            Ok(Facts {
                format: "lzip",
                uncompressed_size: members.map(|(size, _)| size),
                streams: members.map(|(_, m)| m),
                check: Some("crc32".into()),
                dict_size: dict,
                ..base
            })
        }
    }
}

fn facts_dict<'py>(py: Python<'py>, res: Result<Facts, Error>) -> PyResult<Bound<'py, PyDict>> {
    let f = res.map_err(|e| from_error(py, e))?;
    let d = PyDict::new(py);
    d.set_item("format", f.format)?;
    d.set_item("compressed_size", f.compressed_size)?;
    d.set_item("uncompressed_size", f.uncompressed_size)?;
    d.set_item("streams", f.streams)?;
    d.set_item("blocks", f.blocks)?;
    d.set_item("check", f.check)?;
    d.set_item("dict_size", f.dict_size)?;
    Ok(d)
}

/// What the file at `path` declares, without decoding it; see `blazing_xz.info`.
#[pyfunction]
fn info_path(py: Python<'_>, path: PathBuf) -> PyResult<Bound<'_, PyDict>> {
    let file = FileInput::open(&path).map_err(|e| os_error(py, &e, &path))?;
    let res = py.detach(|| facts(&file));
    facts_dict(py, res)
}

/// What the compressed bytes-like object `data` declares, without decoding it.
#[pyfunction]
fn info_data<'py>(py: Python<'py>, data: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
    let input = Input::new(data)?;
    let bytes = input.bytes();
    let res = py.detach(|| facts(bytes));
    facts_dict(py, res)
}

/// The format of compressed data from its first 13 bytes: "xz", "lzma", "lzip" or None.
#[pyfunction]
fn detect_format_of(data: &Bound<'_, PyAny>) -> PyResult<Option<&'static str>> {
    let input = Input::new(data)?;
    Ok(detect_format(input.bytes()).map(|f| match f {
        Format::Xz => "xz",
        Format::Lzma => "lzma",
        Format::Lzip => "lzip",
    }))
}

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_function(wrap_pyfunction!(decompress, m)?)?;
    m.add_function(wrap_pyfunction!(decompress_file, m)?)?;
    m.add_function(wrap_pyfunction!(info_path, m)?)?;
    m.add_function(wrap_pyfunction!(info_data, m)?)?;
    m.add_function(wrap_pyfunction!(detect_format_of, m)?)?;
    m.add_class::<Decoder>()?;
    Ok(())
}
