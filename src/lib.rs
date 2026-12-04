//! Fast decompression of `.xz` data, in pure Rust.

pub mod check;
pub mod error;

pub use crate::check::CheckKind;
pub use crate::error::{Error, Result};
