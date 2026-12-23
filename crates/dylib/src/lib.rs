#![warn(unreachable_pub)]
#![cfg_attr(test, allow(clippy::arithmetic_side_effects))]

//! Dependency probing for executables.

mod by_elf;
mod error;
mod find_requires;

use std::path::Path;

pub use self::by_elf::find as find_rpm_requires_by_elf;
pub use self::error::{Error, Result};
pub use self::find_requires::detect as has_rpm_find_requires;

/// Probe RPM `Requires` dependencies for an executable.
///
/// Uses `/usr/lib/rpm/find-requires` when available, falling back to reading the
/// libraries and symbol versions an ELF file needs, or the interpreter of a
/// script.
pub fn find_rpm_requires(exe: impl AsRef<Path>) -> Result<Vec<String>> {
    if find_requires::detect() {
        find_requires::find(exe)
    } else {
        by_elf::find(exe)
    }
}
