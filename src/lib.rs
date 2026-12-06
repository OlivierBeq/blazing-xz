//! Fast decompression of `.xz` data, in pure Rust.

pub mod block;
pub mod check;
pub mod container;
pub mod error;
pub mod filter;
pub mod input;
pub mod lzma;
pub mod scan;
mod winbuf;

pub use crate::check::CheckKind;
pub use crate::container::{read_layout, Block, Layout};
pub use crate::error::{Error, Result};
pub use crate::input::{FileInput, ReadAt};
