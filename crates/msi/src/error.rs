use std::io;

use thiserror::Error;

/// Errors that can occur when building or writing an MSI package.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("invalid {field} `{value}`: {reason}")]
    InvalidMetadata {
        field: &'static str,
        value: String,
        reason: &'static str,
    },

    #[error("invalid destination path `{path}`: {reason}")]
    InvalidDestinationPath { path: String, reason: &'static str },

    #[error("CAB archive size exceeds 4 GiB limit")]
    ArchiveTooLarge,
}
