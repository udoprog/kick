use std::path::PathBuf;

use relative_path::RelativePathBuf;

use crate::KICK_TOML;
use crate::manifest::ManifestVersion;
use crate::tilde::Tilde;

/// Typed error messages used across `kick`.
#[derive(Debug, Clone, because::Message)]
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

    #[message("Position {offset} is outside of the file")]
    FileOffsetOutOfRange { offset: usize },
    #[message("This is a bug in kick, please report it: {what}")]
    Bug { what: &'static str },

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
    #[message("Converting template from handlebars, line {line}: {reason}")]
    ConvertingTemplate { line: usize, reason: String },
    #[message("{from} and {to} have different versions, run `kick config fix` to update them first", from = .from.tilde(), to = .to.tilde())]
    ConfigTransferVersions { from: PathBuf, to: PathBuf },
    #[message("Updating {}", .0.tilde())]
    UpdatingManifest(PathBuf),
    #[message("Updating template {}", .0.tilde())]
    UpdatingTemplate(PathBuf),
    #[message(
        "{template} already uses the template syntax of version {version}, but {config} does not, run `kick config fix` to update it",
        template = .template.tilde(),
        config = .config.tilde()
    )]
    TemplateNewerThanConfig {
        template: PathBuf,
        config: PathBuf,
        version: ManifestVersion,
    },
    #[message("Updating `{key}`")]
    UpdatingSetting { key: String },
    #[message("{count} configuration {what} not be updated", what = if *.count == 1 { "file could" } else { "files could" })]
    ManifestUpdateFailed { count: usize },
    #[message("Setting up template syntax")]
    TemplateSyntax,
    #[message("Compiling condition")]
    CompilingCondition,
    #[message("Evaluating condition `{condition}`")]
    EvaluatingCondition { condition: String },
    #[message("Condition `{condition}` refers to something which is not defined")]
    UndefinedCondition { condition: String },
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

    #[message("Invalid semantic version `{0}`")]
    InvalidSemver(String),

    // --- Version groups ---
    #[message(
        "[[version_group]]: unknown crate `{name}` in group [{members}], known crates are: {known}"
    )]
    VersionGroupUnknownCrate {
        name: String,
        members: String,
        known: String,
    },
    #[message(
        "[[version_group]]: group [{members}] is named `{name}`, which is a crate outside of the group"
    )]
    VersionGroupNameOutsideGroup { name: String, members: String },
    #[message("[[version_group]]: groups [{first}] and [{second}] are both named `{name}`")]
    VersionGroupDuplicateName {
        name: String,
        first: String,
        second: String,
    },
    #[message(
        "[[version_group]]: crate `{name}` is in more than one group: [{first}] and [{second}]"
    )]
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
    #[message("Execution `{id}` ran in the git worktree {} of repo `{repo}`, which is gone or no longer a worktree of it", .worktree.tilde())]
    ExecutionWorktreeGone {
        id: String,
        repo: String,
        worktree: PathBuf,
    },

    // --- Repo sets ---
    #[message(
        "invalid group name `{name}`, expected a non-empty name containing a-z, A-Z, 0-9, or _"
    )]
    InvalidGroupName { name: String },
    #[message("group name `{name}` is reserved for the built-in set `@{name}`")]
    ReservedGroupName { name: String },
    #[message("Set name cannot be empty")]
    EmptySetName,
    #[message("Set name `{name}` cannot start with `@`")]
    SetNameStartsWithAt { name: String },
    #[message("Invalid set name `{name}`")]
    InvalidSetName { name: String },
    #[message(
        "Set name `{name}` can't be used in a set expression, it may only contain a-z, A-Z, 0-9 and _"
    )]
    UnusableSetName { name: String },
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
    #[message(
        "Invalid pattern `{pattern}`: a `[` has no matching `]`, write it as `[[]` to match the character itself"
    )]
    InvalidPattern { pattern: String },
    #[message("Unsupported option `{option}` in `hashFiles`")]
    WorkflowHashFilesOption { option: String },
    #[message("Expected `{pattern}` in `hashFiles` to have no `.` or `..`")]
    WorkflowHashFilesRelative { pattern: String },
    #[message("Missing `{key}` in a `[[package]]`")]
    LockedPackageMissingKey { key: &'static str },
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
    #[message("Variable `{name}` refers to itself")]
    ReleaseRecursiveVariable { name: String },
    #[message("Could not determine version")]
    ReleaseMissingVersion,
    #[message("Bad --define argument `{define}`")]
    ReleaseBadDefine { define: String },
    #[message("Could not determine release from version")]
    ReleaseUnknownRelease,
    #[message(
        "Illegal appended component '{append}', must only contain ascii characters or digits"
    )]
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

    // --- Config & global ---
    #[message("unsupported deploy kind `{kind}`, expected `ssh` or `local`")]
    UnsupportedDeployKind { kind: String },
    #[message("unsupported systemd scope `{scope}`, expected `system` or `user`")]
    UnsupportedSystemdScope { scope: String },
    #[message("illegal version specification: {spec}")]
    IllegalVersionSpec { spec: String },
    #[message("illegal version constraint: {constraint}")]
    IllegalVersionConstraint { constraint: String },
    #[message("empty version in version specification: {spec}")]
    EmptyVersionSpec { spec: String },
    #[message("illegal character {ch:?} in version: {version:?}")]
    IllegalVersionChar { ch: char, version: String },
    #[message("Unknown workflow feature: {feature}")]
    UnknownWorkflowFeature { feature: String },
    #[message("expected id after `+` and `-`")]
    MissingIdAfterSign,
    #[message("expected `+` and `-` in id, but got `{id}`")]
    MissingIdSign { id: String },
    #[message("unknown lint `{name}`")]
    UnknownLint { name: String },
    #[message("{path}: {keys}: {detail}", path = .path.tilde())]
    ConfigKeyError {
        path: PathBuf,
        keys: String,
        detail: String,
    },
    #[message("{file}: Failed to load configuration due to {count} {what}")]
    ConfigLoadFailed {
        file: &'static str,
        count: usize,
        what: &'static str,
    },
    #[message("No configuration repo named `{id}` in {dir}, the ones there are: {available}")]
    NoConfigRepo {
        id: String,
        dir: String,
        available: String,
    },
    #[message("Parsing {}", .0.tilde())]
    ParsingFile(PathBuf),
    #[message("Creating {}", .0.tilde())]
    CreatingDir(PathBuf),
    #[message("TOML parse error at line {line}, column {column}\n{:pad$} |\n{line} | {text}\n{:pad$} | {:>column$}\n{detail}", "", "", "^", pad = .line.to_string().len())]
    ParsingManifest {
        line: usize,
        column: usize,
        text: String,
        detail: String,
    },
    #[message("expected the version as a string such as `kick = \"{latest}\"`, got `{value}`")]
    ManifestVersionNotString {
        value: String,
        latest: ManifestVersion,
    },
    #[message("expected the version as `<major>.<minor>`, got `{version}`")]
    ManifestInvalidVersion { version: String },
    #[message("unsupported version `{version}`, this version of kick supports {latest}")]
    ManifestUnsupportedVersion {
        version: ManifestVersion,
        latest: ManifestVersion,
    },
    #[message("{path}: `{key}` must be a string", path = .path.tilde())]
    ConfigKeyMustBeString { path: PathBuf, key: &'static str },
    #[message("{path}: `{key}` must be in `<major>.<minor>` format, got `{version}`", path = .path.tilde())]
    ConfigInvalidVersion {
        path: PathBuf,
        key: &'static str,
        version: String,
    },
    #[message("{path}: unsupported `{key}` `{version}`, this version of kick supports 1.x", path = .path.tilde())]
    ConfigUnsupportedVersion {
        path: PathBuf,
        key: &'static str,
        version: String,
    },
    #[message("`{key}` in {path} names a missing configuration repo", path = .path.tilde())]
    ConfigMissingDefaultRepo { key: &'static str, path: PathBuf },
    #[message("No default configuration repo among {names}")]
    NoDefaultConfigRepo { names: String, config_toml: PathBuf },
    #[message("{} is not a table", .0.tilde())]
    FileNotTable(PathBuf),
    #[message("missing `.` separator")]
    MissingVersionDot,
    #[message("expected `<major>.<minor>`")]
    ExpectedMajorMinor,
    #[message("invalid major version")]
    InvalidMajorVersion,
    #[message("invalid minor version")]
    InvalidMinorVersion,
    #[message(
        "`{name}` can't name a configuration repo, it must be a plain directory name which doesn't start with `.`"
    )]
    InvalidConfigRepoName { name: String },
    #[message("{path} is already registered as [repo.\"{key}\"] in {config}", path = .path.tilde(), config = .config.tilde())]
    ProjectAlreadyRegistered {
        path: PathBuf,
        key: String,
        config: PathBuf,
    },
    #[message("`repo` in the global configuration is not a table")]
    GlobalRepoNotTable,
    #[message("`repo` in {} is not a table", .0.tilde())]
    RepoNotTableIn(PathBuf),
    #[message("No project registered at {path} in {config}", path = .path.tilde(), config = .config.tilde())]
    ProjectNotRegistered {
        path: PathBuf,
        config: PathBuf,
        suggest_add: bool,
    },
    #[message("Missing project")]
    MissingProject,
    #[message("Inserting [repo.\"{key}\"] into {config}", config = .config.tilde())]
    InsertingRepoEntry { key: String, config: PathBuf },
    #[message("Could not rename [repo.\"{key}\"] to [repo.\"{new}\"] in {config}", config = .config.tilde())]
    RenameRepoFailed {
        key: String,
        new: String,
        config: PathBuf,
    },
    #[message("Missing `repo` table")]
    MissingRepoTable,
    #[message("No body to replace")]
    NoBodyToReplace,
    #[message("No project registered as [repo.\"{key}\"] in {config}", config = .config.tilde())]
    ProjectKeyNotRegistered { key: String, config: PathBuf },
    #[message("[repo.\"{key}\"] in {config} is not a table", config = .config.tilde())]
    ProjectEntryNotTable { key: String, config: PathBuf },
    #[message("Settings are not a table")]
    SettingsNotTable,
    #[message("A `repo` setting conflicts with the headers of the settings")]
    RepoSettingConflict,
    #[message("Missing root")]
    MissingRootTable,
    #[message("Missing setting")]
    MissingSetting,
    #[message("Missing settings")]
    MissingSettings,
    #[message("Parsing settings")]
    ParsingSettings,
    #[message("Editing settings")]
    EditingSettings,

    // --- Workflows & actions ---
    #[message("{}: Reading YAML file", .0.display())]
    ReadingYaml(PathBuf),
    #[message("Missing runs-on")]
    WorkflowMissingRunsOn,
    #[message("Evaluating workflow expression")]
    WorkflowEvalExpr,
    #[message("Decoding workflow text")]
    WorkflowDecodeUtf8,
    #[message(".steps[{0}]")]
    WorkflowStepIndex(usize),
    #[message("Bad matrix key")]
    WorkflowBadMatrixKey,
    #[message(".matrix.{name}[{index}].{key}")]
    WorkflowMatrixEntry {
        name: String,
        index: usize,
        key: String,
    },
    #[message("Decoding key")]
    WorkflowDecodingKey,
    #[message(".{name}.{key}")]
    WorkflowMappingKey { name: String, key: String },
    #[message(".{name}")]
    WorkflowKey { name: String },
    #[message("Expected text, a number or a boolean, but found {found}")]
    WorkflowExpectedScalar { found: &'static str },
    #[message("Root is not a mapping")]
    WorkflowRootNotMapping,
    #[message("Decoding job name")]
    WorkflowDecodingJobName,
    #[message("Building job `{name}`")]
    WorkflowBuildingJob { name: String },
    #[message("Reading {0}")]
    ReadingActionPath(String),
    #[message("Processing {0}")]
    ProcessingActionPath(String),
    #[message("Unsupported object: {kind}")]
    UnsupportedGitObject { kind: String },
    #[message("There is no {path}")]
    ActionMissingManifest { path: String },
    #[message("Could not determine runner kind")]
    ActionUnknownRunnerKind,
    #[message("Invalid node runner version `{node}`")]
    ActionInvalidNodeVersion { node: String },
    #[message("Missing main script")]
    ActionMissingMainScript,
    #[message("Missing {name} script in repo: {path}")]
    ActionMissingScript { name: String, path: String },
    #[message("Expected mapping")]
    ActionExpectedMapping,
    #[message("Missing .runs.using")]
    ActionMissingRunsUsing,
    #[message("Unsupported .runs.using: {using}")]
    ActionUnsupportedRunsUsing { using: String },
    #[message(".inputs.{key}.default")]
    ActionInputDefault { key: String },
    #[message(".outputs.{key}.value")]
    ActionOutputValue { key: String },
    #[message("Reading git object")]
    ActionGitObject,
    #[message("Failed to create file: {}", .0.tilde())]
    CreatingFile(PathBuf),
    #[message("Kick does not have project directories")]
    MissingProjectDirs,
    #[message("{}: Missing parent directory", .0.tilde())]
    MissingParentDir(PathBuf),
    #[message("Serializing cache {}", .0.tilde())]
    SerializingCache(PathBuf),
    #[message("{}: Failed to open", .0.tilde())]
    OpeningGitRepo(PathBuf),
    #[message("{}: Failed to initialize", .0.tilde())]
    InitializingGitRepo(PathBuf),
    #[message("Lookup did not run")]
    ActionLookupDidNotRun,

    // --- Changes & publishing ---
    #[message("{path}: Changes were staged for {staged} but this is {current}", path = .path.tilde(), staged = .staged.tilde(), current = .current.tilde())]
    ChangesStagedForOtherCheckout {
        path: PathBuf,
        staged: PathBuf,
        current: PathBuf,
    },
    #[message("Reading staged changes from {}", .0.tilde())]
    ReadingChanges(PathBuf),
    #[message("Writing staged changes to {}", .0.tilde())]
    WritingChanges(PathBuf),
    #[message("Decoding staged changes from {}", .0.tilde())]
    DecodingChanges(PathBuf),
    #[message("Encoding staged changes to {}", .0.tilde())]
    EncodingChanges(PathBuf),
    #[message("{path}: failed to remove key `{key}`", path = .path.tilde())]
    RemovingYamlKey { path: PathBuf, key: String },
    #[message("{}: Reparsing edited YAML file", .0.tilde())]
    ReparsingYaml(PathBuf),
    #[message("{change}: not one of the changes to apply")]
    ChangeNotToApply { change: String },
    #[message("{change}: not an action")]
    ChangeNotAnAction { change: String },
    #[message("{change}: not a publish")]
    ChangeNotAPublish { change: String },
    #[message("{dir}: not making commit `{message}` since kick wrote no changes to commit")]
    ReleaseNoChangesToCommit { dir: String, message: String },
    #[message(
        "{dir}: not releasing `{message}` since it would make tags which already exist: {tags}"
    )]
    ReleaseTagsExist {
        dir: String,
        message: String,
        tags: String,
    },
    #[message("{dir}: not publishing `{name}`")]
    PublishNotPublishing { dir: String, name: String },
    #[message("{dir}: failed to restore Cargo.toml")]
    PublishRestoreManifestFailed { dir: String },
    #[message("Missing {0}")]
    MissingPath(String),
    #[message("{name}: {reason}")]
    ReportedPublishSkipped { name: String, reason: String },
    #[message("{status}")]
    ReportedStatus { status: String },
    #[message("{name}: {status}")]
    ReportedStepStatus { name: String, status: String },
    #[message("{detail}")]
    ReportedCommandError { detail: String },
    /// An error whose causes are left out, since they had secrets in them.
    #[message("{detail}")]
    Redacted { detail: String },
    #[message(
        "Failed to order packages for publishing, since they have cyclic dependencies which are not dev-dependencies:\nPending: {pending}\nOrdered: {ordered}"
    )]
    PublishCyclicDependencies { pending: String, ordered: String },
    #[message("{backup}: Found the original manifest of an interrupted publish, so {manifest} might be modified", backup = .backup.tilde(), manifest = .manifest.tilde())]
    PublishLeftoverBackup { backup: PathBuf, manifest: PathBuf },
    #[message("Copying {from} to {to}", from = .from.tilde(), to = .to.tilde())]
    CopyingPath { from: PathBuf, to: PathBuf },
    #[message("[package.metadata.trug.module] wasm: must be a string")]
    TrugWasmNotString,
    #[message("[package.metadata.trug.module] wasm: `{wasm}` is not valid UTF-8")]
    TrugWasmInvalidUtf8 { wasm: String },
    #[message("[package.metadata.trug.module] wasm: `{wasm}` must be a path inside the crate root")]
    TrugWasmOutsideCrate { wasm: String },
    #[message("[package.metadata.trug.module] wasm: `{wasm}` must name a file")]
    TrugWasmMustNameFile { wasm: String },
    #[message("Failed to find the sysroot of rustc: {status}")]
    RustcSysrootFailed { status: String },
    #[message("The `{target}` target is not installed, which is needed to build the trug module")]
    MissingWasmTarget { target: &'static str },
    #[message("Failed to build the trug module: {status}")]
    TrugBuildFailed { status: String },
    #[message("Building the trug module produced no `.wasm`")]
    TrugNoWasmProduced,
    #[message("Failed to list the files of the package: {status}\n{stderr}")]
    CargoPackageListFailed { status: String, stderr: String },
    #[message("The trug module `{wasm}` is not in the package")]
    TrugNotInPackage { wasm: String },
    #[message(
        "{count} files in the crate contain changes that were not yet committed into git:\n\n{files}"
    )]
    CrateDirtyFiles {
        count: usize,
        files: String,
        name: String,
    },

    // --- Commands & workflow execution ---
    #[message("Could not find action runner for {action}")]
    MissingActionRunner { action: String },
    #[message("WSL not available")]
    WslNotAvailable,
    #[message("Could not read workflow `{workflow}`")]
    RunUnreadWorkflow { workflow: String },
    #[message("None of the workflows could be read")]
    RunNoReadableWorkflow,
    #[message("No matrix has `{filter}`, {available}")]
    RunNoSuchMatrixValue { filter: String, available: String },
    #[message("No matrix has a combination which matches every filter: `{filters}`")]
    RunNoMatrixCombination { filters: String },
    #[message("There is no workflow `{workflow}`, {available}")]
    RunNoSuchWorkflow { workflow: String, available: String },
    #[message("There is no job `{job}`, {available}")]
    RunNoSuchJob { job: String, available: String },
    #[message("There is no job `{job}` in workflow `{workflow}`, {available}")]
    RunNoSuchJobInWorkflow {
        job: String,
        workflow: String,
        available: String,
    },
    #[message("Unsupported runs-on directive: {runs_on}")]
    UnsupportedRunsOn { runs_on: String },
    #[message("Failed to truncate temporary file: {}", .0.tilde())]
    TruncatingTempFile(PathBuf),
    #[message("Failed to write script file: {}", .0.tilde())]
    WritingScriptFile(PathBuf),
    #[message("Failed to remove directory: {}", .0.tilde())]
    RemovingDir(PathBuf),
    #[message("Bad action `{id}`")]
    BadActionUse { id: String },
    #[message("Failed to sync GitHub action {action}")]
    SyncingGithubAction { action: String },
    #[message("Failed to create repo directory: {}", .0.tilde())]
    CreatingRepoDir(PathBuf),
    #[message("Failed to open or initialize cache repository")]
    OpeningCacheRepo,
    #[message("Failed to open lock file: {}", .0.tilde())]
    OpeningLockFile(PathBuf),
    #[message("Failed to lock: {}", .0.tilde())]
    LockingFile(PathBuf),
    #[message("Failed to create work directory: {}", .0.tilde())]
    CreatingWorkDir(PathBuf),
    #[message("Failed to clear work directory: {}", .0.tilde())]
    ClearingWorkDir(PathBuf),
    #[message("There is no branch or tag named `{version}`")]
    ActionNoBranchOrTag { version: String },
    #[message("It could not be fetched, and is not in the cache")]
    ActionNotFetchedOrCached,
    #[message("Worker fetching actions panicked")]
    ActionFetchWorkerPanicked,
    #[message("No action found")]
    NoActionFound,
    #[message("{}: Failed to create kick meta", .0.tilde())]
    CreatingKickMeta(PathBuf),
    #[message("{}: Failed to write kick meta", .0.tilde())]
    WritingKickMeta(PathBuf),
    #[message("Expected <owner>/<repo>@<version> or <owner>/<repo>/<path>@<version>")]
    ExpectedActionFormat,
    #[message("Command worker panicked")]
    CommandWorkerPanicked,
    #[message("What was written to `{name}`")]
    StepWrittenFile { name: String },
    #[message("PowerShell not available")]
    PowershellNotAvailable,
    #[message("PowerShell Core (`pwsh`) not available")]
    PwshNotAvailable,
    #[message("Bash is not available")]
    BashNotAvailable,
    #[message("Path does not start with `mnt`")]
    WslPathMissingMnt,
    #[message("Missing drive letter")]
    WslPathMissingDrive,
    #[message("Missing cache directory")]
    MissingCacheDir,
    #[message("{status}")]
    RemediationFailed { status: String },
    #[message("Missing stack entry")]
    MissingStackEntry,
    #[message("Output `{key}` of step `{id}`")]
    StepOutputEval { key: String, id: String },
    #[message("Missing scheduler tree")]
    MissingSchedulerTree,
    #[message("Failed to prepare commands")]
    PrepareCommandsNeedsFix,
    #[message("Missing stack entry to incorporate use")]
    MissingStackEntryForUse,
    #[message("Unknown run-on option `{option}` in execution plan")]
    UnknownRunOnOption { option: String },
    #[message("Unknown shell `{shell}` in execution plan")]
    UnknownShellOption { shell: String },
    #[message("Expected `KEY=value` or `KEY<<DELIMITER`, got `{line}`")]
    InvalidKeyValueLine { line: String },
    #[message("Missing the delimiter `{delimiter}`")]
    MissingDelimiter { delimiter: String },
    #[message(
        "No support for {target_os}/{target_dist} on current system {current_os}/{current_dist}"
    )]
    UnsupportedPlatform {
        target_os: String,
        target_dist: String,
        current_os: String,
        current_dist: String,
    },
    #[message(
        "Unsupported shell: {shell}, expected `bash`, `sh`, `pwsh`, `powershell`, `python` or a \
         command with `{{0}}`"
    )]
    UnsupportedShell { shell: String },

    // --- Output & crate index ---
    #[message("Writing output")]
    WritingOutput,
    #[message("Invalid index `{index}`")]
    InvalidIndex { index: String },
    #[message("Invalid index `{index}`: not a local path")]
    IndexNotLocalPath { index: String },
    #[message(
        "Unsupported index `{index}`, expected `sparse+<url>`, `file://<path>` or a directory"
    )]
    UnsupportedIndex { index: String },
    #[message("Building HTTP client")]
    BuildingHttpClient,
    #[message("Fetching {url}")]
    FetchingUrl { url: String },
    #[message("Parsing index entry for `{name}`")]
    ParsingIndexEntry { name: String },
    #[message("Joining PATH entries")]
    JoiningPaths,
    #[message("Refusing to {action}:{affected}")]
    DangerousRefused {
        action: String,
        affected: String,
        phrase: String,
    },
    #[message("`--allow-dangerous {given}` is not the phrase needed to {action}:{affected}")]
    DangerousWrongPhrase {
        given: String,
        action: String,
        affected: String,
        phrase: String,
        /// Whether the action needs a phrase at all.
        required: bool,
    },

    // --- Check (ci, readme, cargo) ---
    #[message("ci change")]
    CiChange,
    #[message("{dir}: missing existing entrypoint")]
    ReadmeMissingEntrypoint { dir: String },
    #[message("{path}: readme change")]
    ReadmeChange { path: String },
    #[message("{}: missing file", .0.tilde())]
    MissingFile(PathBuf),
    #[message("cannot rewrite intra-doc links for the README:{details}")]
    ReadmeLinksRewriteFailed {
        details: String,
        rust_src_hint: Option<String>,
    },

    // --- Deploy & install ---
    #[message("Missing deployment plan")]
    MissingDeploymentPlan,
    #[message("Cannot use profile `{profile}` since no profiles are defined")]
    DeployNoProfilesDefined { section: String, profile: String },
    #[message(
        "No profile named `{profile}` in `[{section}]`, the defined profiles are: {available}"
    )]
    DeployUnknownProfile {
        section: String,
        profile: String,
        available: String,
    },
    #[message("The `default_profile` in `[{section}]` is `{default}`, but no profiles are defined")]
    DeployDefaultProfileNoneDefined { section: String, default: String },
    #[message(
        "The `default_profile` in `[{section}]` is `{default}`, which is not a defined profile, the defined profiles are: {available}"
    )]
    DeployDefaultProfileUnknown {
        section: String,
        default: String,
        available: String,
    },
    #[message(
        "Multiple profiles are defined in `[{section}]` and none is selected, the defined profiles are: {available}"
    )]
    DeployAmbiguousProfile { section: String, available: String },
    #[message("No profile selected")]
    DeployNoProfileSelected,
    #[message("Missing profile `{name}`")]
    DeployMissingProfile { name: String },
    #[message("Creating temporary directory")]
    CreatingTempDir,
    #[message(
        "Cannot use `sysusers` in `{label}` with a user unit (`scope = \"user\"`), since a user unit runs as the user it belongs to"
    )]
    DeploySysusersWithUserScope { label: String },
    #[message(
        "Cannot use `--args` since `ExecStart` is set in `{table}`, which replaces the command the built-in template would start"
    )]
    DeployArgsWithExecStart { table: String },
    #[message(
        "Expected `args` in `{label}` to be a list with an item for each argument, such as `[\"--port\", \"80\"]`"
    )]
    DeployArgsNotList { label: String },
    #[message("Missing binary to install: {}", .0.tilde())]
    DeployMissingBinary(PathBuf),
    #[message("Missing file name: {path}")]
    DeployMissingFileName { path: String },
    #[message("No files matched: {pattern}")]
    DeployNoFilesMatched { pattern: String },
    #[message("Making {} absolute", .0.tilde())]
    MakingPathAbsolute(PathBuf),
    #[message("Multiple files would be staged as `{name}`: {first} and {second}", first = .first.tilde(), second = .second.tilde())]
    DeployDuplicateStagedName {
        name: String,
        first: PathBuf,
        second: PathBuf,
    },
    #[message("Multiple files would be installed as `{dest}`: {first} and {second}")]
    DeployDuplicateDestination {
        dest: String,
        first: String,
        second: String,
    },
    #[message("The systemd unit and {path} would both be staged as `{file_name}`", path = .path.tilde())]
    DeployUnitStageConflict { path: PathBuf, file_name: String },
    #[message("The systemd socket unit and {path} would both be staged as `{file_name}`", path = .path.tilde())]
    DeploySocketStageConflict { path: PathBuf, file_name: String },
    #[message("The sysusers.d file and {path} would both be staged as `{file_name}`", path = .path.tilde())]
    DeploySysusersStageConflict { path: PathBuf, file_name: String },
    #[message("The sysusers.d file and a systemd unit would both be staged as `{file_name}`")]
    DeploySysusersUnitConflict { file_name: String },
    #[message("No systemd unit is being installed")]
    DeployNoSystemdUnit,
    #[message("Rendering unit `{file_name}` for `{host}`")]
    DeployRenderingUnit { file_name: String, host: String },
    #[message("No sysusers.d file is being installed")]
    DeployNoSysusersFile,
    #[message("Missing the user to create with `sysusers` in `{label}`")]
    DeployMissingSysusersUser { label: String },
    #[message("The {what} `{value}` cannot be written into a sysusers.d file")]
    DeployInvalidSysusersField { what: String, value: String },
    #[message("Failed to find out what is installed on `{host}`: {status}, see above")]
    DeployProbeStatus { host: String, status: String },
    #[message("Finding out what is installed on `{host}`")]
    DeployProbeHost { host: String },
    #[message("Cannot expand `{value}` since the home directory is not known")]
    DeployMissingLocalHome { value: String },
    #[message("Cannot expand `{value}` since the home directory on `{host}` is not known")]
    DeployMissingRemoteHome { value: String, host: String },
    #[message("Missing host to deploy profile `{profile}` to")]
    DeployMissingHostForProfile { profile: String },
    #[message("Missing host to deploy to")]
    DeployMissingHost,
    #[message("Cannot determine the binary to install")]
    DeployCannotDetermineBinary,
    #[message("Package `{package}` has no bin targets to install")]
    DeployNoBinTargets { package: String },
    #[message(
        "Cannot tell which binary of package `{package}` to install, it has several: {candidates}"
    )]
    DeployAmbiguousBinary { package: String, candidates: String },
    #[message("Creating directory for ssh control sockets")]
    DeployCreatingControlDir,
    #[message("Command failed with {status}: {command}")]
    CommandFailed { status: String, command: String },
    #[message("Failed to access `{host}` over ssh: {status}, see the error above")]
    DeploySshAccessFailed { host: String, status: String },
    #[message("Missing `systemctl` on `{host}`, which is needed to install the systemd unit")]
    DeployMissingSystemctl { host: String },
    #[message("Missing `tar` on `{host}`, which is needed to receive the files being deployed")]
    DeployMissingTar { host: String },
    #[message(
        "Missing `{command}` on `{host}`, which is needed to create the users of the sysusers.d file"
    )]
    DeployMissingSysusersTool { host: String, command: String },
    #[message(
        "Missing `{command}` on `{host}`, which is needed to install the files being deployed"
    )]
    DeployMissingRemoteTool { host: String, command: String },
    #[message(
        "Missing `sha256sum` or `shasum` on `{host}`, one of which is needed to compare the files being deployed with what is installed"
    )]
    DeployMissingChecksumTool { host: String },
    #[message(
        "Cannot use sudo on `{host}` without a password, and the deployment is run non-interactively over ssh so there is nowhere to prompt for one"
    )]
    DeploySudoNeedsPassword { host: String },
    #[message("Missing state of {dest}")]
    DeployMissingItemState { dest: String },
    #[message("Unexpected answer: {line}")]
    DeployUnexpectedAnswer { line: String },
    #[message("No answer for {dest}")]
    DeployNoAnswerForItem { dest: String },
    #[message("No answer for whether the service is active")]
    DeployNoAnswerForService,
    #[message("No answer for the user {name}")]
    DeployNoAnswerForUser { name: String },
    #[message("No answer for whether the last deployment finished")]
    DeployNoAnswerForDeployment,
    #[message("Opening {}", .0.tilde())]
    OpeningFile(PathBuf),
    #[message("Sending {}", .0.tilde())]
    SendingFile(PathBuf),
    #[message("Sending files")]
    SendingFiles,
    #[message("Failed on `{host}` at the end: {status}")]
    DeployFailedAtEnd { host: String, status: String },
    #[message("Writing the script of the deployment")]
    DeployWritingScript,
    #[message("Failed on `{host}` while {action}: {status}")]
    DeployStepFailed {
        host: String,
        action: String,
        status: String,
    },
    #[message("Reading prompt input")]
    ReadingInput,
    #[message("Reading command output")]
    ReadingCommandOutput,
    #[message("trug build failed: {message}")]
    TrugError { message: String },
    #[message("Command failed with {status}: {command}")]
    TrugCommandFailed {
        status: String,
        command: String,
        never_started: bool,
    },
    #[message("Missing `trug`, which `trug` in the `[build]` section builds with")]
    MissingTrug,

    // --- GitHub (`kick gh`) ---
    #[message("No workflows found")]
    GhNoWorkflowsFound,
    #[message("{path}: No workflows to enable")]
    GhNoWorkflowsToEnable { path: String },
    #[message("{path}: No workflows to disable")]
    GhNoWorkflowsToDisable { path: String },
    #[message("Inputs must be in the form `<key>=<value>`, but got `{input}`")]
    GhBadWorkflowInput { input: String },
    #[message("Input key must not be empty in `{input}`")]
    GhEmptyWorkflowInputKey { input: String },
    #[message("{path}: Getting the default branch")]
    GhGettingDefaultBranch { path: String },
    #[message("{path}: Repository {owner}/{name} not found")]
    GhRepoNotFound {
        path: String,
        owner: String,
        name: String,
    },
    #[message("{path}: Triggering workflow `{workflow}` on `{git_ref}`")]
    GhTriggeringWorkflow {
        path: String,
        workflow: String,
        git_ref: String,
    },
    #[message("Repo is not a github repo")]
    GhNotGithubRepo,
    #[message("Deleting release '{name}'")]
    GhDeletingRelease { name: String },
    #[message("Deleting asset {name}")]
    GhDeletingAsset { name: String },
    #[message("Uploading asset {}", .0.tilde())]
    GhUploadingAsset(PathBuf),
    #[message("Getting tag '{git_ref}'")]
    GhGettingTag { git_ref: String },
    #[message("GitHub has no tag object `{sha}`")]
    GhMissingTagObject { sha: String },
    #[message("Creating tag '{git_ref}'")]
    GhCreatingTag { git_ref: String },
    #[message("Updating tag '{git_ref}'")]
    GhUpdatingTag { git_ref: String },
    #[message("Downloading releases")]
    GhDownloadingReleases,
    #[message("Getting head commit")]
    GhGettingHeadCommit,
    #[message("Workflow `{id}`")]
    GhWorkflow { id: String },
    #[message("Status is not OK")]
    GhStatusNotOk,
    #[message("Fetching log of job `{job}`")]
    GhFetchingJobLog { job: String },

    // --- Packaging & small CLI commands ---
    #[message("Stopping due to {missing} error(s)")]
    PackagingErrors { missing: usize },
    #[message("No files matched `source = \"{pattern}\"` in `[[package.files]]`")]
    PackageNoFilesMatched { pattern: String },
    #[message("Multiple files would be packaged as `{dest}`: {first} and {second}")]
    PackageDuplicateDestination {
        dest: String,
        first: String,
        second: String,
    },
    #[message(
        "`{dest}` would be both a file and a directory in the package: {file} is packaged as `{dest}` and {nested} as `{nested_dest}`"
    )]
    PackageFileAndDirectory {
        dest: String,
        file: String,
        nested_dest: String,
        nested: String,
    },
    #[message("file mode `{raw:o}` contains invalid bits")]
    InvalidFileModeBits { raw: u32 },
    #[message("not an octal mode string `{input}`")]
    InvalidOctalMode { input: String },
    #[cfg(unix)]
    #[message("not a file")]
    NotAFile,
    #[message("Path must be either absolute or relative")]
    OutputPathInvalid,
    #[message("Building {name}")]
    BuildingPackage { name: String },
    #[message("Archive already finished")]
    ArchiveAlreadyFinished,
    #[message("Appending to archive")]
    AppendingToArchive,
    #[message("Finishing archive")]
    FinishingArchive,
    #[message("Copying file")]
    CopyingFile,
    #[message("Writing zip archive")]
    WritingZipArchive,
    #[message("Converting modification time for zip archive")]
    ZipModificationTime,
    #[message("Building name template syntax")]
    ArchiveNameSyntax,
    #[message("While parsing name template `{template}`")]
    ArchiveNameParse { template: String },
    #[message("While rendering name template `{template}`")]
    ArchiveNameRender { template: String },
    #[message("Unsupported arch: {arch}")]
    UnsupportedArch { arch: String },
    #[message("Adding file to rpm package")]
    RpmAddFile,
    #[message("Building rpm package")]
    RpmBuild,
    #[message("Finding dynamic library requirements for {}", .0.tilde())]
    FindDylibRequires(PathBuf),
    #[message("Adding file to deb package")]
    DebAddFile,
    #[message("Building deb package")]
    DebBuild,
    #[message("Adding file to msi package")]
    MsiAddFile,
    #[message("Building msi package")]
    MsiBuild,
    #[message("Adding file to msix package")]
    MsixAddFile,
    #[message("An msix package can only have binaries built for Windows, which end in `.exe`")]
    MsixNotExe,
    #[message("Building msix package")]
    MsixBuild,
    #[message("Inputs must be in the form of `<key>=<value>`")]
    GithubActionBadInput,
    #[message("Git is not available, it is needed to clone the configuration")]
    InitMissingGit,
    #[message("{} already exists and is not empty", .0.tilde())]
    InitDirNotEmpty(PathBuf),
    #[message("Moving {from} aside to {to}", from = .from.tilde(), to = .to.tilde())]
    MovingAside { from: PathBuf, to: PathBuf },
    #[message("{} has no parent directory", .0.tilde())]
    NoParentDir(PathBuf),
    #[message("Cloning {url} into {dir}", dir = .dir.tilde())]
    CloningInto { url: String, dir: PathBuf },
    #[message("Moving {from} back to {to}", from = .from.tilde(), to = .to.tilde())]
    MovingBack { from: PathBuf, to: PathBuf },
    #[message("{} has no file name", .0.tilde())]
    NoFileName(PathBuf),
    #[message("Could not find a free path to move {} aside to", .0.tilde())]
    NoFreeBackupPath(PathBuf),
    #[message("No token was entered, nothing was saved")]
    EmptyGithubToken,
    #[message("missing config path")]
    MissingConfigPath,
    #[message("Cannot specify both --first-os and --each-os")]
    RunConflictingOsFlags,
    #[message("Staging: {what}")]
    StagingChange { what: String },
    #[message("{path}: Changes were not staged against {files}", path = .path.tilde())]
    ChangesUnexpectedFiles { path: PathBuf, files: String },
    #[message(
        "{files}: Changed by another repo at the same time, use `--parallelism 1` to run one repo at a time"
    )]
    ChangedByAnotherRepo { files: String },
    #[message("Cannot use --output and --output-from-env together")]
    DefineConflictingOutputFlags,
    #[message("Calculating MSI version")]
    CalculatingMsiVersion,
    #[message("Invalid dependency specification `{spec}`: {reason}")]
    InvalidDepSpec { spec: String, reason: String },

    // --- MSRV ---
    #[message("Failed to install Rust {version}")]
    MsrvInstallFailed { version: String },
    #[message("Command through `rustup run`")]
    MsrvRustupRun,
    #[message("No MSRV found")]
    MsrvNotFound,
    #[message("{original}: Found what might be the original of {path} kept by an interrupted kick msrv", original = .original.tilde(), path = .path.tilde())]
    MsrvLeftoverBackup { original: PathBuf, path: PathBuf },

    // --- Self-update ---
    #[message("No release found")]
    SelfUpdateNoRelease,
    #[message("Locating the current executable")]
    SelfUpdateLocateExe,
    #[message("Current executable has no directory")]
    SelfUpdateExeNoDir,
    #[message("Downloading {url}")]
    DownloadingUrl { url: String },
    #[message("Bad version `{version}`")]
    SelfUpdateBadVersion { version: String },
    #[message("No prebuilt kick for {arch}-{os} in the latest release")]
    SelfUpdateNoAsset { arch: String, os: String },
    #[message("{archive}: {name}", archive = .archive.tilde())]
    ArchiveEntry { archive: PathBuf, name: String },
    #[message("{archive}: No {name} in the archive", archive = .archive.tilde())]
    ArchiveMissingEntry { archive: PathBuf, name: String },
    #[message("Replacing {}", .0.tilde())]
    ReplacingFile(PathBuf),

    // --- Sync ---
    #[message("unknown repository kind: {kind}")]
    SyncUnknownKind { kind: String },
    #[message("Worker synchronizing the configuration panicked")]
    ConfigSyncWorkerPanicked,
    #[message("Sync worker panicked")]
    SyncWorkerPanicked,
    #[message("no branch configured")]
    SyncNoBranch,
    #[message("{repo}: no url configured")]
    SyncNoUrl { repo: String },
    #[message("Unknown repository kind, expected one of: {kinds}")]
    SyncUnknownRepoKind { kinds: String },
    #[message("left alone since the repository is dirty")]
    SyncDirtyRepo,
    #[message("failed to fast-forward branch `{branch}`, which is not checked out here")]
    SyncFastForwardBranch { branch: String },

    // --- Upgrade ---
    #[message("{}: has unsaved changes", .0.tilde())]
    UpgradeUnsavedChanges(PathBuf),
    #[message("{}: changed while kick was running", .0.tilde())]
    UpgradeFileChanged(PathBuf),

    // --- Version ---
    #[message("No such crate in any selected repo: {names}")]
    UnknownCrates { names: String },
    #[message("Not versioned or published since they have `publish = false`: {names}")]
    UnpublishedCrates { names: String },
    #[message(
        "Only one level flag can be given without crates, but `{first}` and `{second}` both were"
    )]
    VersionMultipleBareLevels {
        first: &'static str,
        second: &'static str,
    },
    #[message("No level given for {crates}")]
    VersionMissingLevelForCrates { crates: String, example: String },
    #[message(
        "`--verify` cannot be combined with `--major`, `--minor`, `--patch`, `--breaking`, `--feature`, `--fix`, `--same`, `--pre`, `--exact`, `--commit` or `--dry-run`"
    )]
    VersionVerifyConflictingFlags,
    #[message(
        "`--commit` requires one of `--major`, `--minor`, `--patch`, `--breaking`, `--feature`, `--fix`, `--same`, `--pre` or `--exact`"
    )]
    VersionCommitRequiresChange,
    #[message("`--same` cannot be combined with `--pre` without bumping another crate")]
    VersionSameWithPre,
    #[message("Invalid prerelease `{0}`")]
    VersionInvalidPrerelease(String),
    #[message("Invalid version `{0}`")]
    VersionInvalid(String),
    #[message("Invalid version requirement `{0}`")]
    VersionInvalidReq(String),
    #[message("`--exact <version>` cannot be combined with a level flag")]
    VersionExactWithLevel,
    #[message(
        "Version `{tag}` is named `{name}`, which is not a crate or version group in the workspace"
    )]
    VersionVerifyUnknownTarget { tag: String, name: String },
    #[message("Version `{tag}` ({version}) does not match Cargo.toml: {mismatches}")]
    VersionVerifyMismatch {
        tag: String,
        version: String,
        mismatches: String,
    },
    #[message(
        "Conflicting version overrides for version group containing `{member}`: {other}={existing} and {name}={version}"
    )]
    VersionGroupConflictingOverrides {
        member: String,
        other: String,
        existing: String,
        name: String,
        version: String,
    },
    #[message("`{name}` is given both `{first}` and `{second}`")]
    VersionCrateMultipleLevels {
        name: String,
        first: &'static str,
        second: &'static str,
    },
    #[message(
        "Conflicting levels for version group containing `{member}`: `{first}` for `{other}` and `{second}` for `{name}`"
    )]
    VersionGroupConflictingLevels {
        member: String,
        first: &'static str,
        other: String,
        second: &'static str,
        name: String,
    },
    #[message("A crate cannot be given both an exact version and a level: {conflicts}")]
    VersionExactAndLevelConflict { conflicts: String },
    #[message("{detail}")]
    VersionZeroZeroBumpDisallowed { detail: String },
    #[message(
        "Crates `{first}` and `{second}` inherit their version from the workspace but would get different versions: {first_version} and {second_version}"
    )]
    VersionInheritedWorkspaceConflict {
        first: String,
        second: String,
        first_version: String,
        second_version: String,
    },
    #[message("`--verify` requires a version through `--version` or KICK_VERSION")]
    VersionVerifyMissingVersion,
    #[message("Failed to replace version string")]
    VersionReplaceFailed,
    #[message("Cannot set workspace version to {version}: no `[workspace.package] version` found")]
    VersionMissingWorkspaceVersion { version: String },
    #[message("Missing version for primary package")]
    VersionMissingPrimaryVersion,
    #[message("No crates to release")]
    VersionNoCratesToRelease,
    #[message("Checking with the changed versions")]
    VersionCheckWithChanged,
    #[message("Testing if {path} is tracked")]
    TestingTracked { path: String },
    #[message("Parsing lock file")]
    ParsingLockFile,
    #[message("`{flag}` has no compatible bump for version {version}")]
    VersionNoCompatibleBump { flag: &'static str, version: String },
    #[message("Bumping version {version} overflows")]
    VersionBumpOverflow { version: String },
    #[message("found version was not a string")]
    LockVersionNotString,

    // --- Config CLI (`kick config`) ---
    #[message("--id doesn't apply to `kick config {subcommand}`")]
    ConfigIdNotApplicable {
        subcommand: &'static str,
        hint: Option<&'static str>,
    },
    #[message("{path} is not a global configuration file", path = .path.tilde())]
    ConfigNotGlobalFile {
        path: PathBuf,
        kick_toml: PathBuf,
        user_d: PathBuf,
        repos_d: PathBuf,
    },
    #[message("{path} is not a configuration file of {location}, given with --id", path = .path.tilde())]
    ConfigFileNotInScope { path: PathBuf, location: String },
    #[message("{dir} is registered in more than one global configuration file ({files})", dir = .dir.tilde())]
    ConfigRegisteredInMultipleFiles { dir: PathBuf, files: String },
    #[message("No project registered at {dir} in {searched}", dir = .dir.tilde())]
    ConfigProjectNotRegistered { dir: PathBuf, searched: String },
    #[message("{dir} is discovered by {source}, and has no [repo] section to change", dir = .dir.tilde())]
    ConfigProjectDiscoveredOnly { dir: PathBuf, source: String },
    #[message("Creating a temporary file")]
    CreatingTempFilePlain,
    #[message("Keeping the temporary file with the edits")]
    KeepingTempFile,
    #[message("Edits to {key} not saved, they are kept in {kept}", kept = .kept.tilde())]
    ConfigEditsNotSaved { key: String, kept: PathBuf },
    #[message("{key} is already in {dest}")]
    ConfigAlreadyInDest { key: String, dest: String },
    #[message("{} was written but not committed", .0.tilde())]
    ConfigWrittenNotCommitted(PathBuf),
    #[message("Git is not available, it is needed to sync the global configuration")]
    ConfigSyncMissingGit,
    #[message("None of {searched} is a git checkout")]
    ConfigSyncNoCheckouts { searched: String },
    #[message("Failed to sync {failed} of {total} configuration checkouts")]
    ConfigSyncPartialFailure { failed: usize, total: usize },
    #[message("{} is not a git checkout", .0.tilde())]
    ConfigNotGitCheckout(PathBuf),
    #[message("{} has uncommitted changes", .0.tilde())]
    ConfigDirtyCheckout(PathBuf),
    #[message("{} is not on a branch", .0.tilde())]
    ConfigDetachedHead(PathBuf),
    #[message("Branch `{branch}` in {dir} has no upstream branch", dir = .dir.tilde())]
    ConfigNoUpstreamBranch { branch: String, dir: PathBuf },
    #[message("Fetching {remote}")]
    GitFetching { remote: String },
    #[message("Fast-forwarding to {upstream}")]
    GitFastForwarding { upstream: String },
    #[message("Counting commits on `{ref_name}`")]
    GitCountingCommits { ref_name: String },
    #[message("Pushing `{branch}` to {upstream}")]
    GitPushing { branch: String, upstream: String },
    #[message("Comparing `{branch}` with {upstream}")]
    GitComparing { branch: String, upstream: String },
    #[message("Rebasing {commits} in {dir} onto {upstream} conflicts, the rebase was aborted and nothing was changed; resolve it by hand:\n{output}", dir = .dir.tilde())]
    ConfigRebaseConflict {
        commits: String,
        dir: PathBuf,
        upstream: String,
        output: String,
    },
    #[message("Invalid TOML")]
    InvalidToml,
    #[message("Invalid settings:{details}")]
    ConfigInvalidSettings { details: String },
    #[message("Running editor `{editor}`")]
    RunningEditor { editor: String },
    #[message("Editor `{editor}` exited with {status}, no changes made")]
    EditorFailed { editor: String, status: String },
    #[message("No url specified with --url, and git is not available to detect one")]
    ConfigNoUrlNoGit,
    #[message("Detecting the url of the `origin` remote in {}", .0.tilde())]
    ConfigDetectingOriginUrl(PathBuf),
    #[message("There is no top-level {config} to migrate, {top} holds no legacy configuration checkout", config = .config.tilde(), top = .top.tilde())]
    ConfigMigrateNoTopLevel { config: PathBuf, top: PathBuf },
    #[message("{} already exists, so the top-level configuration can't be migrated into it", .0.tilde())]
    ConfigMigrateTargetExists(PathBuf),
    #[message("{staging} is left over from an interrupted migration", staging = .staging.tilde())]
    ConfigMigrateLeftoverStaging { staging: PathBuf, top: PathBuf },
    #[message("{} is a linked git worktree or submodule, which a move would break", .0.tilde())]
    ConfigMigrateLinkedWorktree(PathBuf),
    #[message("{} is not a git checkout of its own, so its files may be part of another checkout or exist only here", .0.tilde())]
    ConfigMigrateNotOwnCheckout(PathBuf),
    #[message("Migrating {top} into {target}", top = .top.tilde(), target = .target.tilde())]
    ConfigMigrating { top: PathBuf, target: PathBuf },
    #[message("Renaming {from} to {to}", from = .from.tilde(), to = .to.tilde())]
    RenamingPath { from: PathBuf, to: PathBuf },
    #[message("Moving {from} to {to}", from = .from.tilde(), to = .to.tilde())]
    MovingFile { from: PathBuf, to: PathBuf },
    #[message("Nothing was moved")]
    ConfigMigrateNothingMoved,
    #[message("These couldn't be moved back to {top} and must be moved by hand: {stuck}", top = .top.tilde())]
    ConfigMigrateUnstageFailed { top: PathBuf, stuck: String },
    #[message("{dir} already exists", dir = .dir.tilde())]
    ConfigRepoAlreadyExists { dir: PathBuf, name: String },
    #[message("Git is not available, it is needed to clone the repo")]
    ConfigReposMissingGit,
    #[message("Initializing a git repository in {}", .0.tilde())]
    InitializingGitIn(PathBuf),
    #[message("The top-level configuration can't be removed, only repos under {repos_d}/")]
    ConfigRepoCannotRemoveTopLevel { repos_d: &'static str },
    #[message("{dir} {reason}", dir = .dir.tilde())]
    ConfigRepoNotSafeToRemove { dir: PathBuf, reason: String },

    // --- CLI top-level & selection ---
    #[message("Serializing TOML")]
    SerializingToml,
    #[message("expected a set operation like +, -, or ^ but found '{found}'")]
    SetOpExpected { found: char },
    #[message(
        "expected a non-empty set name containing a-z, A-Z, 0-9, or _ but found {remaining:?}"
    )]
    SetNameExpected { remaining: String },
    #[message("`kick update` has been removed")]
    UpdateCommandRemoved,
    #[message("Could not determine the user configuration directory")]
    MissingConfigDir,
    #[message("Could not determine the home and user configuration directories")]
    MissingHomeAndConfigDir,
    #[message("Getting current directory")]
    GettingCurrentDir,
    #[message("Loading kick configuration")]
    LoadingKickConfig,
    #[message("Converting {} to a relative path", .0.tilde())]
    RelativePathFromPath(PathBuf),
    #[message("The current directory is inside git checkout `{}`, which is nested inside repo `{repo}` of kick's Kick.toml at `{}` but is not a git worktree of it", .checkout.tilde(), .root.tilde())]
    NestedCheckout {
        root: PathBuf,
        checkout: PathBuf,
        repo: RelativePathBuf,
        repo_dir: PathBuf,
    },
    #[message("The current directory is inside git worktree `{}`, which is nested inside repo `{repo}` of kick's Kick.toml at `{}`, but its link is broken: its .git file points to gitdir `{}`, which does not exist", .checkout.tilde(), .root.tilde(), .gitdir.tilde())]
    BrokenWorktree {
        root: PathBuf,
        checkout: PathBuf,
        gitdir: PathBuf,
        repo: RelativePathBuf,
        repo_dir: PathBuf,
    },
    #[message("Unknown set `@{group}`, expected a built-in set ({builtin}) or a group ({groups})")]
    UnknownSet {
        group: String,
        builtin: String,
        groups: String,
    },
    #[message("The current directory looks like a project (git checkout `{}`) which is not tracked by kick's Kick.toml at `{}`", .dir.tilde(), .root.tilde())]
    UnregisteredCheckout {
        root: PathBuf,
        dir: PathBuf,
        checkout: RelativePathBuf,
        url: Option<String>,
    },
    #[message("The `-p`/`--path` {} not match any repo configured in `{}`{}", do_not("filter", .unmatched), .root.join(KICK_TOML).tilde(), if .repos.is_empty() { ", which configures no repos" } else { "" })]
    UnmatchedPathFilters {
        root: PathBuf,
        unmatched: Vec<String>,
        repos: Vec<RelativePathBuf>,
    },
    #[message("{}", invalid_repo_names(.unknown, .ambiguous, .known))]
    InvalidRepoNames {
        unknown: Vec<String>,
        /// Names along with the paths of the repos they match.
        ambiguous: Vec<(String, Vec<String>)>,
        known: Vec<String>,
    },
}

/// The start of a sentence about what `names` do not do.
fn do_not(noun: &str, names: &[String]) -> String {
    let (plural, verb) = if names.len() == 1 {
        ("", "does")
    } else {
        ("s", "do")
    };

    format!("{noun}{plural} {} {verb}", quoted(names))
}

fn quoted(names: &[String]) -> String {
    let names = names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>();
    names.join(", ")
}

fn invalid_repo_names(
    unknown: &[String],
    ambiguous: &[(String, Vec<String>)],
    known: &[String],
) -> String {
    let mut lines = Vec::new();

    if !unknown.is_empty() {
        let cause = if known.is_empty() {
            ", since no repos are configured"
        } else {
            ""
        };

        lines.push(format!(
            "The `-n`/`--repo-name` {} not match any repo{cause}",
            do_not("name", unknown)
        ));
    }

    if !ambiguous.is_empty() {
        let subject = if ambiguous.len() == 1 {
            "name matches"
        } else {
            "names match"
        };

        let matches = ambiguous
            .iter()
            .map(|(name, paths)| format!("`{name}` matches {}", quoted(paths)))
            .collect::<Vec<_>>();

        lines.push(format!(
            "The `-n`/`--repo-name` {subject} more than one repo: {}",
            matches.join("; ")
        ));
    }

    lines.join("\n")
}
