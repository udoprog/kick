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

    // --- Git (gix) ---
    #[message("Failed to find or make fetch remote")]
    GixFindFetchRemote,
    #[message("Failed to make remote")]
    GixMakeRemote,
    #[message("Configuring refspecs for remote `{url}`")]
    GixConfigureRefspecs { url: String },
    #[message("Connecting to remote `{url}`")]
    GixConnect { url: String },
    #[message("Preparing fetch from `{url}`")]
    GixPrepareFetch { url: String },
    #[message("Fetching from `{url}`")]
    GixFetch { url: String },
    #[message("Listing remote refs at `{url}`")]
    GixRefMap { url: String },

    // --- GitHub API (octokit) ---
    #[message("{status}: {body}")]
    GithubApiError {
        status: reqwest::StatusCode,
        body: String,
    },
    #[message("Invalid GitHub API URL `{url}`")]
    GithubInvalidUrl { url: String },
    #[message("Building GitHub HTTP client")]
    GithubBuildClient,
    #[message("Invalid GitHub authorization header")]
    GithubInvalidAuthHeader,
    #[message("Cannot modify path segments of GitHub URL")]
    GithubUrlPath,
    #[message("Sending GitHub API request")]
    GithubRequest,
    #[message("Reading GitHub API response")]
    GithubReadResponse,
    #[message("Decoding GitHub API response")]
    GithubDecodeResponse,
    #[message("Downloading `{url}`")]
    GithubDownload { url: String },

    // --- Execution store ---
    #[message("Encoding execution `{id}`")]
    EncodingExecution { id: String },
    #[message("Execution `{id}` not found")]
    ExecutionNotFound { id: String },
    #[message("Execution prefix `{id}` is ambiguous; matches: {matches}")]
    ExecutionPrefixAmbiguous { id: String, matches: String },
    #[message("No executions found")]
    NoExecutionsFound,
    #[message("Invalid execution id `{id}`")]
    InvalidExecutionId { id: String },
    #[message("{}: Invalid execution file header", .0.tilde())]
    InvalidExecutionHeader(PathBuf),

    // --- Repo sets ---
    #[message("invalid group name `{name}`, expected a non-empty name containing a-z, A-Z, 0-9, or _")]
    InvalidGroupName { name: String },
    #[message("group name `{name}` is reserved for the built-in set `@{name}`")]
    ReservedGroupName { name: String },
    #[message("Set name cannot be empty")]
    EmptySetName,
    #[message("Set name `{name}` cannot start with `@`")]
    SetNameStartsWithAt { name: String },
    #[message("Invalid set name `{name}`")]
    InvalidSetName { name: String },
    #[message("Set name `{name}` is reserved for temporary runs")]
    ReservedSetName { name: String },
    #[message("Persistent set `{name}` already exists")]
    PersistentSetAlreadyExists { name: String, can_force: bool },
    #[message("Persistent set `{name}` does not exist")]
    PersistentSetNotFound { name: String, can_create: bool },
    #[message("Set `{name}` does not exist")]
    SetNotFound { name: String },
    #[message("Cannot rename temporary set `{old}`")]
    CannotRenameTemporarySet { old: String, new: String },
    #[message("{id}: missing latest set")]
    MissingLatestSet { id: String },

    // --- System & git CLI ---
    #[message("Expected package name from dnf")]
    DnfExpectedPackageName,
    #[message("Illegal package name from dnf")]
    DnfIllegalPackageName,
    #[message("Reading dnf output")]
    DnfReadOutput,
    #[message("Decoding dnf output")]
    DnfDecodeOutput,
    #[message("Command exited with {0}")]
    CommandStatus(std::process::ExitStatus),
    #[message("Decoding UTF-16 output from WSL")]
    WslDecodeUtf16,
    #[message("Could not find any node installations on the system")]
    NodeNotFound,
    #[message("Could not find node {major} on the system, alternatives: {alternatives}")]
    NodeVersionNotFound { major: u64, alternatives: String },
    #[message("{tool} not available")]
    ToolNotAvailable { tool: &'static str },
    #[message("{command}")]
    ProbingCommand { command: String },
    #[message("{command} {arg}")]
    ProbingCommandArg { command: String, arg: String },
    #[message("Decoding output of `{command}`")]
    DecodingCommandOutput { command: String },
    #[message("Failed to query installed packages: {0}")]
    DpkgQueryFailed(std::process::ExitStatus),
    #[message("No working git command found")]
    NoWorkingGit,
    #[message("Checking {what} in {repo}")]
    GitCacheChecking { repo: String, what: String },
    #[message("Running `git {args}` in {dir}", dir = .dir.tilde())]
    GitRunning { args: String, dir: PathBuf },
    #[message("git failed: {status}")]
    GitFailed { status: std::process::ExitStatus },
    #[message("git failed: {status}: {stderr}")]
    GitFailedWithStderr {
        status: std::process::ExitStatus,
        stderr: String,
    },
    #[message("Output is not valid UTF-8")]
    OutputInvalidUtf8,
    #[message("Path is not valid UTF-8")]
    PathInvalidUtf8,
    #[message("Destination is not valid UTF-8")]
    DestinationInvalidUtf8,
    #[message("Parsing offset in `{0}`")]
    GitParseOffset(String),
    #[message("Running `git {args}` in {dir}: Unexpected output `{output}`", dir = .dir.tilde())]
    GitUnexpectedOutput {
        args: String,
        dir: PathBuf,
        output: String,
    },
    #[message("Repository at {dir} has no `{remote}` remote", dir = .dir.tilde())]
    GitMissingRemote { dir: PathBuf, remote: String },
    #[message("Parsing url of remote `{remote}`: {url}")]
    GitParseRemoteUrl { remote: String, url: String },
    #[message("Writing to git credential manager")]
    GitCredentialWrite,
    #[message("Missing username from git credentials")]
    GitMissingUsername,
    #[message("Missing password from git credentials")]
    GitMissingPassword,
    #[message("Missing host in `[<user>@]<host>:<path>`")]
    GitUrlMissingHost,
    #[message("Missing path in `[<user>@]<host>:<path>`")]
    GitUrlMissingPath,
    #[message("Parsing scp-like url as `{0}`")]
    GitParseScpUrl(String),
    #[message("Invalid git remote URL")]
    GitInvalidUrl,

    // --- Cargo, workspace, model, packaging ---
    #[message("{0}")]
    RelativePath(String),
    #[message("Listing {}", .0.tilde())]
    ListingDir(PathBuf),
    #[message("Missing `[package]`")]
    CargoMissingPackage,
    #[message("Missing `[package] name`")]
    CargoMissingPackageName,
    #[message("Missing `[package] {key}`")]
    CargoMissingPackageKey { key: String },
    #[message("Inserting `[package] {key}`")]
    CargoInsertingPackageKey { key: String },
    #[message("Reading cargo output")]
    CargoReadOutput,
    #[message("Cargo stderr reader thread panicked")]
    CargoStderrPanicked,
    #[message("{path}: missing file")]
    WorkspaceMissingManifest { path: String },
    #[message("Missing package in workspace")]
    WorkspaceMissingPackage,
    #[message("Cannot determine primary crate, candidates are: {candidates}")]
    WorkspaceAmbiguousPrimary { candidates: String },
    #[message("{path}: missing workspace")]
    RepoMissingWorkspace { path: String },
    #[message("Missing workspace")]
    MissingWorkspace,
    #[message("Loading repository from git: {}", .0.tilde())]
    LoadingRepoFromGit(PathBuf),
    #[message("Missing GITHUB_SERVER_URL")]
    MissingGithubServerUrl,
    #[message("GITHUB_SERVER_URL is not a legal string")]
    InvalidGithubServerUrl,
    #[message("Missing GITHUB_REPOSITORY")]
    MissingGithubRepository,
    #[message("GITHUB_REPOSITORY is not a legal string")]
    InvalidGithubRepository,
    #[message("Parsing URL")]
    ParsingUrl,
    #[message("Not a legal URL")]
    IllegalUrl,

    // --- Release & version parsing ---
    #[message("Expected {expected}, but got '{actual}'")]
    ReleaseExpected {
        expected: &'static str,
        actual: char,
    },
    #[message("Unexpected input '{input}'")]
    ReleaseUnexpectedInput { input: String },
    #[message("Expected major")]
    ReleaseExpectedMajor,
    #[message("Expected minor")]
    ReleaseExpectedMinor,
    #[message("Expected year")]
    ReleaseExpectedYear,
    #[message("Expected month")]
    ReleaseExpectedMonth,
    #[message("Expected day")]
    ReleaseExpectedDay,
    #[message("Year is out of range")]
    ReleaseYearOutOfRange,
    #[message("Identifier cannot be empty at '{input}'")]
    ReleaseEmptyIdentifier { input: String },
    #[message("Identifier cannot be empty at `{input}`")]
    ReleaseEmptyVarIdentifier { input: String },
    #[message("Numerical overflow at '{input}'")]
    ReleaseNumericalOverflow { input: String },
    #[message("Could not determine version")]
    ReleaseMissingVersion,
    #[message("Bad --define argument `{define}`")]
    ReleaseBadDefine { define: String },
    #[message("Could not determine release from version")]
    ReleaseUnknownRelease,
    #[message("Illegal appended component '{append}', must only contain ascii characters or digits")]
    ReleaseIllegalAppend { append: String },
    #[message("Version `{version}` is not a semantic version")]
    ReleaseNotSemver { version: String },
    #[message("Version `{version}` as `{rendered}`")]
    ReleaseParseSemver { version: String, rendered: String },
    #[message("Invalid date: {year}.{month}.{day}")]
    ReleaseInvalidDate { year: i32, month: u32, day: u32 },
    #[message("Year must be positive: {year}")]
    ReleaseNonPositiveYear { year: i32 },
    #[message("Year must be within {base}..{last}, but was {year}")]
    ReleaseYearRange { base: u32, last: u32, year: u32 },
    #[message("Could not determine debian version")]
    ReleaseUnknownDebianVersion,
    #[message("Pre-release number must be less than 999: {pre}")]
    ReleasePrereleaseTooLarge { pre: u32 },
    #[message("Major version must not be greater than 255: {value}")]
    ReleaseMsiMajorOutOfRange { value: u32 },
    #[message("Minor version must not be greater than 255: {value}")]
    ReleaseMsiMinorOutOfRange { value: u32 },
    #[message("Patch version must not be greater than 64: {value}")]
    ReleaseMsiPatchOutOfRange { value: u32 },
}
