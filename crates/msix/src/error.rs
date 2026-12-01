use std::io;

use thiserror::Error;

/// Errors that can occur when building or writing an MSIX package.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error(transparent)]
    Zip(#[from] zip::result::ZipError),

    #[error("invalid {field} `{value}`: {reason}")]
    InvalidMetadata {
        field: &'static str,
        value: String,
        reason: &'static str,
    },

    #[error("invalid destination path `{path}`: {reason}")]
    InvalidDestinationPath { path: String, reason: String },

    #[error("MSIX archive exceeds 4 GiB ZIP32 limit")]
    ArchiveTooLarge,
}
