//! Positioned reads over a file or a byte slice, with a sequential read-ahead buffer.

use std::fs::File;
use std::io;

use crate::error::{Error, Result};

/// Random-access byte source.
pub trait ReadAt: Sync {
    /// Reads up to `buf.len()` bytes at `offset`; returns 0 only at end of input.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    /// Total length in bytes.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The whole input, if it is one slice in memory.
    fn as_slice(&self) -> Option<&[u8]> {
        None
    }
}

impl ReadAt for [u8] {
    fn as_slice(&self) -> Option<&[u8]> {
        Some(self)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let Ok(off) = usize::try_from(offset) else { return Ok(0) };
        if off >= <[u8]>::len(self) {
            return Ok(0);
        }
        let n = buf.len().min(<[u8]>::len(self) - off);
        buf[..n].copy_from_slice(&self[off..off + n]);
        Ok(n)
    }
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
}

/// A file opened for positioned reads; its length is taken once at open.
pub struct FileInput {
    file: File,
    len: u64,
}

impl FileInput {
    /// Opens the file at `path`.
    pub fn open(path: impl AsRef<std::path::Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

impl ReadAt for FileInput {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset)
        }
    }
    fn len(&self) -> u64 {
        self.len
    }
}

/// Buffered view for mostly-forward access: `slice(off, len)` returns the bytes at `off`,
/// refilling a 1 MiB buffer when the request falls outside it. A slice input is viewed in place.
pub struct Window<'a, I: ReadAt + ?Sized> {
    src: &'a I,
    buf: Vec<u8>,
    start: u64,
    filled: usize,
}

const WINDOW: usize = 1 << 20;

impl<'a, I: ReadAt + ?Sized> Window<'a, I> {
    pub fn new(src: &'a I) -> Self {
        let buf = if src.as_slice().is_some() { Vec::new() } else { vec![0; WINDOW] };
        Self { src, buf, start: 0, filled: 0 }
    }

    pub fn len(&self) -> u64 {
        self.src.len()
    }

    pub fn is_empty(&self) -> bool {
        self.src.len() == 0
    }

    /// Exactly `len` bytes at `off`, or `Error::Truncated` if the input ends first.
    pub fn slice(&mut self, off: u64, len: usize) -> Result<&[u8]> {
        let end = off.checked_add(len as u64).ok_or(Error::Truncated)?;
        if end > self.src.len() {
            return Err(Error::Truncated);
        }
        if let Some(all) = self.src.as_slice() {
            return Ok(&all[off as usize..end as usize]);
        }
        if off < self.start || end > self.start + self.filled as u64 {
            if len > self.buf.len() {
                self.buf.resize(len, 0);
            }
            self.start = off;
            self.filled = 0;
            let want = self.buf.len().min((self.src.len() - off) as usize);
            while self.filled < want {
                let n = self.src.read_at(off + self.filled as u64, &mut self.buf[self.filled..want])?;
                if n == 0 {
                    break;
                }
                self.filled += n;
            }
            if self.filled < len {
                return Err(Error::Truncated);
            }
        }
        let s = (off - self.start) as usize;
        Ok(&self.buf[s..s + len])
    }
}
