#![warn(unreachable_pub)]

//! Pure-Rust builder for Windows MSIX (`.msix`) packages.

mod builder;
mod error;
mod png;
mod zip;

pub use self::builder::{Architecture, Builder, FileBuilder};
pub use self::error::Error;
