//! Fast decompression of `.xz` data, in pure Rust.

pub mod check;
pub mod error;
pub mod input;
pub mod scan;

pub use crate::check::CheckKind;
pub use crate::error::{Error, Result};
pub use crate::input::{FileInput, ReadAt};
