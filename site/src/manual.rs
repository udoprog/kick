//! The manual, rendered from `manual/` by the trug-manual module and compiled
//! in through `build.rs` as Rust statics.

/// The manual. An empty file, as `build.rs` writes outside trug, is an empty
/// manual.
pub fn manual() -> &'static trug_manual::Manual {
    trug_manual::include!()
}
