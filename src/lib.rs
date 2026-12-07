//! Fast decompression of `.xz` data, in pure Rust.

pub mod block;
pub mod check;
pub mod container;
pub mod error;
pub mod filter;
pub mod input;
pub mod lzma;
pub mod par;
pub mod pipe;
pub mod scan;
mod winbuf;

use std::io::Write;

pub use crate::check::CheckKind;
pub use crate::container::{read_layout, Block, Layout};
pub use crate::error::{Error, Result};
pub use crate::input::{FileInput, ReadAt};

/// Settings of [`decompress`], [`decompress_slice`] and [`decompress_file`].
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Largest window allocation allowed, in bytes; a file needing more gives
    /// [`Error::MemLimit`]. No limit by default.
    pub memlimit_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self { memlimit_bytes: u64::MAX }
    }
}

/// Decodes every stream and block of `input` into `out`, in order, on the calling thread.
/// Delta and BCJ filters are applied; CRC32, CRC64 and SHA-256 block checks are verified.
/// Returns the number of bytes written.
///
/// The container is parsed as it is read: there is no pass over the input before decoding,
/// so the first bytes are written after reading only the first chunk, and each input byte is
/// read once.
pub fn decompress<I: ReadAt + ?Sized, W: Write>(input: &I, out: &mut W, opts: Options) -> Result<u64> {
    struct At<'a, I: ReadAt + ?Sized>(&'a I, u64);
    impl<I: ReadAt + ?Sized> std::io::Read for At<'_, I> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read_at(self.1, buf)?;
            self.1 += n as u64;
            Ok(n)
        }
    }
    decompress_any(&mut pipe::ReadSrc::new(At(input, 0), 1 << 20), opts, &mut |b| out.write_all(b))
}

/// Decodes `.xz` from any source.
fn decompress_any<S: pipe::Src>(
    src: &mut S,
    opts: Options,
    consumer: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<u64> {
    pipe::decompress_src(src, opts.memlimit_bytes, consumer)
}

/// As [`decompress`] for input already in memory: chunks are decoded where they lie.
pub fn decompress_slice<W: Write>(input: &[u8], out: &mut W, opts: Options) -> Result<u64> {
    decompress_any(&mut pipe::SliceSrc(input), opts, &mut |b| out.write_all(b))
}

/// As [`decompress`] for a file, read ahead of the decoder on a second thread.
pub fn decompress_file<W: Write>(path: impl AsRef<std::path::Path>, out: &mut W, opts: Options) -> Result<u64> {
    let file = std::fs::File::open(path)?;
    decompress_any(&mut pipe::ThreadSrc::new(file, 1 << 20, 4), opts, &mut |b| out.write_all(b))
}
