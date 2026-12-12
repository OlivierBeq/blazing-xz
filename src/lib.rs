//! Fast decompression of `.xz`, `.lzma` and `.lz` data, in pure Rust.
//!
//! - [`Reader`]: `Read` and `BufRead` over compressed data of any of the three formats,
//!   detected from the first bytes, with optional multi-threaded decoding of the independent
//!   parts of an `.xz` file.
//! - [`decompress`], [`decompress_slice`], [`decompress_file`]: the same decoders on the
//!   calling thread, writing to any [`Write`].
//! - [`decompress_to_vec`]: the whole output of a file in memory, as a vector.
//! - [`par`]: the parallel `.xz` decoder behind [`ReaderOptions::threads`].
//! - [`read_layout`] and [`detect_format`]: what a file holds, without decoding it.
//!
//! Delta and BCJ filters are applied; CRC32, CRC64 and SHA-256 checks are verified. Corrupt
//! or truncated input gives an [`Error`], never wrong output.
//!
//! ```no_run
//! use std::io::BufRead;
//! use blazing_xz::{Reader, ReaderOptions};
//!
//! let reader = Reader::open("table.tsv.xz", ReaderOptions { threads: 4, ..Default::default() })?;
//! for line in reader.lines() {
//!     let line = line?;
//! }
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! ```no_run
//! use blazing_xz::{decompress_file, decompress_to_vec, Options};
//!
//! let table: Vec<u8> = decompress_to_vec(&std::fs::read("table.tsv.xz")?, Options::default())?;
//!
//! let mut dst = std::io::BufWriter::new(std::fs::File::create("table.tsv")?);
//! decompress_file("table.tsv.xz", &mut dst, Options::default())?;
//! # Ok::<(), blazing_xz::Error>(())
//! ```

pub mod error;
pub mod par;

// Internal modules. They are public for the crate's own integration tests and benchmarks
// only, are not part of the API, and may change in any release.
#[doc(hidden)]
pub mod block;
#[doc(hidden)]
pub mod check;
#[doc(hidden)]
pub mod container;
#[doc(hidden)]
pub mod direct;
#[doc(hidden)]
pub mod filter;
#[doc(hidden)]
pub mod input;
#[doc(hidden)]
pub mod lzma;
#[doc(hidden)]
pub mod lzma1;
#[doc(hidden)]
pub mod pipe;
#[doc(hidden)]
pub mod reader;
#[doc(hidden)]
pub mod scan;
mod winbuf;
#[doc(hidden)]
pub use winbuf::prefer_huge_pages;

use std::io::Write;

pub use crate::check::CheckKind;
pub use crate::container::{read_layout, Block, Layout};
pub use crate::error::{Error, Result};
pub use crate::input::{FileInput, ReadAt};
pub use crate::reader::{detect_format, Format, Reader, ReaderOptions};

/// Settings of [`decompress`], [`decompress_slice`] and [`decompress_file`].
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Largest window allocation allowed, in bytes; a file needing more gives
    /// [`Error::MemLimit`]. No limit by default.
    pub memlimit_bytes: u64,
    /// Accept bytes after the last member of a `.lz` file, as the `lzip` and `xz` tools do,
    /// instead of failing as liblzma does. Off by default: a damaged member header would
    /// otherwise end the data without an error.
    pub lzip_trailing_data: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { memlimit_bytes: u64::MAX, lzip_trailing_data: false }
    }
}

/// Decodes every stream and block of `input` into `out`, in order, on the calling thread.
/// Legacy `.lzma` and `.lz` input is recognised from its first bytes and decoded too.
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

/// `.xz`, or one of the legacy formats when the first bytes say so.
fn decompress_any<S: pipe::Src>(
    src: &mut S,
    opts: Options,
    consumer: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<u64> {
    match lzma1::detect(src.fill(13)?) {
        Some(kind) => lzma1::decompress_legacy_with(src, kind, opts.memlimit_bytes, opts.lzip_trailing_data, consumer),
        None => pipe::decompress_src(src, opts.memlimit_bytes, consumer),
    }
}

/// As [`decompress`] for input already in memory: chunks are decoded where they lie.
pub fn decompress_slice<W: Write>(input: &[u8], out: &mut W, opts: Options) -> Result<u64> {
    decompress_any(&mut pipe::SliceSrc(input), opts, &mut |b| out.write_all(b))
}

/// Decompresses `input`, a whole `.xz`, `.lzma` or `.lz` file in memory, and returns the
/// output; errors are those of [`decompress_slice`]. An `.xz` file without delta or BCJ
/// filters is decoded straight into a vector allocated once at its stated size.
pub fn decompress_to_vec(input: &[u8], opts: Options) -> Result<Vec<u8>> {
    if let Some(res) = direct::Direct::new(input).and_then(|d| d.to_vec(opts.memlimit_bytes)) {
        return res;
    }
    let mut out = Vec::new();
    decompress_slice(input, &mut out, opts)?;
    Ok(out)
}

/// As [`decompress`] for a file, read ahead of the decoder on a second thread.
pub fn decompress_file<W: Write>(path: impl AsRef<std::path::Path>, out: &mut W, opts: Options) -> Result<u64> {
    let file = std::fs::File::open(path)?;
    decompress_any(&mut pipe::ThreadSrc::new(file, 1 << 20, 4), opts, &mut |b| out.write_all(b))
}
