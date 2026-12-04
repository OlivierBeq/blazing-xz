//! Error type shared by the container parser, the chunk scanner and the decoder.

use std::fmt;
use std::io;

/// What went wrong while reading or decoding compressed data.
#[derive(Debug)]
pub enum Error {
    /// Reading the input or writing the output failed.
    Io(io::Error),
    /// The input ended before the compressed data did.
    Truncated,
    /// The input is not valid `.xz`, `.lzma` or `.lz` data, or an integrity check failed. The
    /// string says what was wrong.
    Corrupt(&'static str),
    /// Valid data that this version cannot decode (for example an unknown filter).
    Unsupported(&'static str),
    /// The dictionary needs more memory than the caller allowed.
    MemLimit { needed: u64, limit: u64 },
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Truncated => f.write_str("compressed data is truncated"),
            Error::Corrupt(what) => write!(f, "compressed data is corrupt: {what}"),
            Error::Unsupported(what) => write!(f, "unsupported: {what}"),
            Error::MemLimit { needed, limit } => {
                write!(f, "memory limit exceeded: {needed} bytes needed, {limit} allowed")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Error::Truncated
        } else {
            Error::Io(e)
        }
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        match e {
            Error::Io(e) => e,
            Error::Truncated => io::Error::new(io::ErrorKind::UnexpectedEof, e.to_string()),
            Error::MemLimit { .. } => io::Error::new(io::ErrorKind::OutOfMemory, e.to_string()),
            Error::Unsupported(_) => io::Error::new(io::ErrorKind::Unsupported, e.to_string()),
            Error::Corrupt(_) => io::Error::new(io::ErrorKind::InvalidData, e.to_string()),
        }
    }
}
