use crate::constants::DependencyFlags;
use crate::error::Error;

const FILE_TYPE_MASK: u16 = 0o170000;
const REGULAR_FILE_TYPE: u16 = 0o100000;

/// Default mode for regular files (`-rw-r--r--`).
pub(crate) const DEFAULT_FILE_MODE: u16 = REGULAR_FILE_TYPE | 0o644;

/// Return whether a raw mode represents a regular file.
pub(crate) fn is_regular_mode(mode: u16) -> bool {
    (mode & FILE_TYPE_MASK) == REGULAR_FILE_TYPE
}

/// A package dependency (e.g., `Requires` or `Provides`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Dependency {
    pub(crate) name: String,
    pub(crate) flags: DependencyFlags,
    pub(crate) version: String,
}

impl Dependency {
    pub(crate) fn eq(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            flags: DependencyFlags::EQUAL,
            version: version.into(),
        }
    }

    pub(crate) fn rpmlib(feature: &str, version: &str) -> Self {
        Self {
            name: format!("rpmlib({feature})"),
            flags: DependencyFlags::RPMLIB | DependencyFlags::LE,
            version: version.to_owned(),
        }
    }
}

const ALLOWED_CHARS_NAME: &[u8] = b".-_+%{}";
const ALLOWED_FIRSTCHARS_NAME: &[u8] = b"_%";
const ALLOWED_CHARS_VERSION_RELEASE: &[u8] = b"._+%{}~^";

pub(crate) fn reject_control_chars(field: &'static str, value: &str) -> Result<(), Error> {
    if value
        .bytes()
        .any(|b| b.is_ascii_control() && b != b'\t' && b != b'\n')
    {
        return Err(Error::InvalidControlChar {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn validate_name(value: &str) -> Result<(), Error> {
    if value.is_empty() {
        return Err(Error::InvalidMetadata {
            field: "name",
            value: value.to_owned(),
            reason: "must not be empty",
        });
    }
    let first = value.as_bytes()[0];
    if !first.is_ascii_alphanumeric() && !ALLOWED_FIRSTCHARS_NAME.contains(&first) {
        return Err(Error::InvalidMetadata {
            field: "name",
            value: value.to_owned(),
            reason: "must start with an alphanumeric character, '_', or '%'",
        });
    }
    if let Some(bad) = value
        .bytes()
        .find(|b| !b.is_ascii_alphanumeric() && !ALLOWED_CHARS_NAME.contains(b))
    {
        return Err(Error::InvalidMetadata {
            field: "name",
            value: value.to_owned(),
            reason: if bad.is_ascii_whitespace() {
                "must not contain whitespace"
            } else {
                "contains invalid character"
            },
        });
    }
    Ok(())
}

pub(crate) fn validate_version(field: &'static str, value: &str) -> Result<(), Error> {
    if value.is_empty() {
        return Err(Error::InvalidMetadata {
            field,
            value: value.to_owned(),
            reason: "must not be empty",
        });
    }
    if value
        .bytes()
        .any(|b| !b.is_ascii_alphanumeric() && !ALLOWED_CHARS_VERSION_RELEASE.contains(&b))
    {
        return Err(Error::InvalidMetadata {
            field,
            value: value.to_owned(),
            reason: "contains invalid character",
        });
    }
    Ok(())
}

pub(crate) fn normalize_path(path: &str) -> String {
    let mut result = String::with_capacity(path.len());
    let mut prev_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_slash {
                result.push(ch);
            }
            prev_slash = true;
        } else {
            result.push(ch);
            prev_slash = false;
        }
    }
    if result.len() > 1 && result.ends_with('/') {
        result.pop();
    }
    result
}

/// Convert a canonical RPM architecture name to its ISA string (e.g. `x86_64` -> `x86-64`).
pub(crate) fn arch_to_isa(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" | "amd64" | "ia32e" => Some("x86-64"),
        "i386" | "i486" | "i586" | "i686" | "athlon" | "geode" => Some("x86-32"),
        "aarch64" => Some("aarch-64"),
        "armv7hl" | "armv7hnl" => Some("armv7hl-32"),
        "ppc64" | "ppc64p7" | "ppc64le" => Some("ppc-64"),
        "ppc" => Some("ppc-32"),
        "s390x" => Some("s390-64"),
        "s390" => Some("s390-32"),
        "riscv64" => Some("riscv-64"),
        "loongarch64" => Some("loongarch-64"),
        "mips64" | "mips64el" => Some("mips-64"),
        "mips" | "mipsel" => Some("mips-32"),
        "sparc64" | "sparc64v" => Some("sparc-64"),
        "sparc" | "sparcv8" | "sparcv9" | "sparcv9v" => Some("sparc-32"),
        _ => None,
    }
}
