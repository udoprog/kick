#![warn(unreachable_pub)]

//! Dynamic library dependency probing for ELF executables.

mod by_elf;
mod error;
mod find_requires;

use std::path::Path;

pub use self::by_elf::find as find_rpm_requires_by_elf;
pub use self::error::{Error, Result};
pub use self::find_requires::detect as has_rpm_find_requires;

/// Probe RPM `Requires` dependencies for an executable.
///
/// Uses `/usr/lib/rpm/find-requires` when available, falling back to inspecting
/// the ELF headers and `ldd -v` output.
pub fn find_rpm_requires(exe: impl AsRef<Path>) -> Result<Vec<String>> {
    if find_requires::detect() {
        find_requires::find(exe)
    } else {
        by_elf::find(exe)
    }
}
