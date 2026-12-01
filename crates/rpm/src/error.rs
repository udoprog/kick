use std::io;

use thiserror::Error;

/// Errors that can occur when building or writing an RPM package.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("invalid destination path `{path}`: {reason}")]
    InvalidDestinationPath { path: String, reason: &'static str },

    #[error("invalid {field} `{value}`: {reason}")]
    InvalidMetadata {
        field: &'static str,
        value: String,
        reason: &'static str,
    },

    #[error("invalid control character in {field}: {value:?}")]
    InvalidControlChar { field: &'static str, value: String },

    #[error("invalid file mode: expected regular file mode, got 0o{mode:o}")]
    InvalidFileMode { mode: u16 },

    #[error("timestamp out of range for RPM 32-bit unsigned timestamp")]
    TimestampOutOfRange,
}
