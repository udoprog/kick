use std::path::PathBuf;

use crate::tilde::Tilde;

/// Typed error messages used across `kick`.
#[derive(because::Message)]
pub(crate) enum Message {
    // --- Filesystem & paths ---
    #[message("{}", .0.tilde())]
    Path(PathBuf),
    #[message("Reading {}", .0.tilde())]
    ReadingFile(PathBuf),
    #[message("Reading metadata of {}", .0.tilde())]
    ReadingMetadata(PathBuf),
    #[message("Canonicalizing {}", .0.tilde())]
    CanonicalizingPath(PathBuf),
    #[message("Setting permissions on {}", .0.tilde())]
    SettingPermissions(PathBuf),
    #[message("Removing {}", .0.tilde())]
    RemovingFile(PathBuf),
    #[message("Creating temporary file in {}", .0.tilde())]
    CreatingTempFile(PathBuf),
    #[message("Writing {}", .0.tilde())]
    WritingFile(PathBuf),
    #[message("Syncing {}", .0.tilde())]
    SyncingFile(PathBuf),
    #[message("Persisting {}", .0.tilde())]
    PersistingFile(PathBuf),
    #[message("{} -> {}", .from.tilde(), .to.tilde())]
    MovingPath { from: PathBuf, to: PathBuf },
    #[message("Can't fix errors")]
    CantFixFileIssue,
    #[message("{path}: changed while kick had temporarily modified it, so it was kept as it is; its original content is in {kept}", path = .path.tilde(), kept = .kept.tilde())]
    RestoreFileChanged { path: PathBuf, kept: PathBuf },

    // --- Processes ---
    #[message("Spawning `{command}`")]
    Spawning { program: String, command: String },
    #[message("Executing `{command}`")]
    Executing { program: String, command: String },
    #[message("Waiting for command")]
    WaitingForCommand,
    #[message("Missing stdin")]
    MissingStdin,
    #[message("Missing stdout")]
    MissingStdout,
    #[message("Missing stderr")]
    MissingStderr,

    // --- Templates & systemd ---
    #[message("Compiling template")]
    CompilingTemplate,
    #[message("Rendering template")]
    RenderingTemplate,
    #[message("Decoding rendered template")]
    DecodingTemplate,
    #[message("Missing template")]
    MissingSystemdTemplate,
    #[message("Parsing systemd template")]
    ParsingSystemdTemplate,
    #[message("Rendering systemd unit")]
    RenderingSystemdUnit,

    // --- URLs ---
    #[message("Failed to send URL check result")]
    UrlCheckChannelClosed,
    #[message("Only 'http://' or 'https://' urls are supported, got `{url}`")]
    UnsupportedUrlScheme { url: String },
    #[message("Invalid URL `{url}`")]
    InvalidUrl { url: String },
    #[message("Building request for `{url}`")]
    BuildingUrlRequest { url: String },
    #[message("Checking URL `{url}`")]
    CheckingUrl { url: String },

    #[message("Invalid semantic version `{0}`")]
    InvalidSemver(String),

    // --- Version groups ---
    #[message("[[version_group]]: unknown crate `{name}` in group [{members}], known crates are: {known}")]
    VersionGroupUnknownCrate {
        name: String,
        members: String,
        known: String,
    },
    #[message("[[version_group]]: group [{members}] is named `{name}`, which is a crate outside of the group")]
    VersionGroupNameOutsideGroup { name: String, members: String },
    #[message("[[version_group]]: groups [{first}] and [{second}] are both named `{name}`")]
    VersionGroupDuplicateName {
        name: String,
        first: String,
        second: String,
    },
    #[message("[[version_group]]: crate `{name}` is in more than one group: [{first}] and [{second}]")]
    VersionGroupDuplicateCrate {
        name: String,
        first: String,
        second: String,
    },
}
