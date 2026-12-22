use std::io;

use crate::KICK_TOML;
use crate::tilde::Tilde;

use super::{Error, Message, Source};

/// Number of example repo paths to show when `-p` filters match nothing.
const PATH_EXAMPLES: usize = 2;

/// Number of known repo names to show when `-n` names match nothing.
const NAME_EXAMPLES: usize = 5;

/// Placeholder used in the suggested `Kick.toml` snippet when the checkout has
/// no readable `origin` remote.
const URL_PLACEHOLDER: &str = "<url of the repo>";

/// Inspect the typed error chain and collect actionable hints for the user.
pub(super) fn collect_hints(error: &Error) -> Vec<String> {
    let mut hints = Vec::new();
    let leaf = error.leaf_source();

    for message in error.messages() {
        match message {
            Message::Spawning { program, .. } | Message::Executing { program, .. } => {
                if let Some(Source::Io(io_err)) = leaf
                    && io_err.kind() == io::ErrorKind::NotFound
                {
                    push_unique(
                        &mut hints,
                        format!("make sure `{program}` is installed and available on your PATH"),
                    );
                }
            }
            Message::RestoreFileChanged { path, kept } => {
                push_unique(
                    &mut hints,
                    format!(
                        "compare `{}` with `{}` and merge or restore manually",
                        path.display(),
                        kept.display()
                    ),
                );
            }
            Message::GithubApiError { status, .. } => match *status {
                reqwest::StatusCode::UNAUTHORIZED => push_unique(
                    &mut hints,
                    String::from(
                        "check your GitHub token (run `kick login` or set `GITHUB_TOKEN`)",
                    ),
                ),
                reqwest::StatusCode::FORBIDDEN => push_unique(
                    &mut hints,
                    String::from(
                        "your GitHub token may lack permissions or you may have hit the API rate limit",
                    ),
                ),
                _ => {}
            },
            Message::ExecutionWorktreeGone { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "restore it with `git worktree add`, or run the command again where it should run instead",
                    ),
                );
            }
            Message::NoExecutionsFound => {
                push_unique(
                    &mut hints,
                    String::from("run a command like `kick run` first"),
                );
            }
            Message::PersistentSetAlreadyExists {
                can_force: true, ..
            } => {
                push_unique(&mut hints, String::from("pass `--force` to overwrite"));
            }
            Message::PersistentSetNotFound {
                name,
                can_create: true,
            } => {
                push_unique(
                    &mut hints,
                    format!("pass `--create` or run `kick set create {name}`"),
                );
            }
            Message::CannotRenameTemporarySet { old, new } => {
                push_unique(
                    &mut hints,
                    format!(
                        "use `kick set create {new} --set {old}` to save it as a persistent set"
                    ),
                );
            }
            Message::NoWorkingGit => {
                push_unique(
                    &mut hints,
                    String::from("make sure `git` is installed and available on your PATH"),
                );
            }
            Message::NodeNotFound => {
                push_unique(
                    &mut hints,
                    String::from("install Node.js and make sure `node` is on your PATH"),
                );
            }
            Message::NodeVersionNotFound { major, .. } => {
                push_unique(&mut hints, format!("install Node.js {major} or newer"));
            }
            Message::ToolNotAvailable { tool } => {
                push_unique(
                    &mut hints,
                    format!("make sure `{tool}` is installed and available on your PATH"),
                );
            }
            Message::GitMissingRemote { remote, .. } => {
                push_unique(
                    &mut hints,
                    format!(
                        "kick uses `{remote}` to identify the project; add one with `git remote add {remote} <url>`"
                    ),
                );
            }
            Message::GitInvalidUrl => {
                push_unique(
                    &mut hints,
                    String::from(
                        "expected a url such as `https://github.com/udoprog/kick`, or an scp-like remote such as `git@github.com:udoprog/kick`",
                    ),
                );
            }
            Message::ReleaseMissingVersion => {
                push_unique(
                    &mut hints,
                    String::from(
                        "specify a version through `--version`, `KICK_VERSION`, or a project configuration like `Cargo.toml`",
                    ),
                );
            }
            Message::ReleaseBadDefine { .. } => {
                push_unique(
                    &mut hints,
                    String::from("pass `--define KEY=VALUE` (run `kick help define` for details)"),
                );
            }
            Message::WorkspaceAmbiguousPrimary { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "set `primary_package` in `Kick.toml` to choose the primary crate",
                    ),
                );
            }
            Message::UnknownLint { .. } => {
                push_unique(
                    &mut hints,
                    String::from("run `kick lint ls` to list available lints"),
                );
            }
            Message::NoDefaultConfigRepo { config_toml, .. } => {
                push_unique(
                    &mut hints,
                    format!(
                        "pick one with `--id` or set `default = \"<name>\"` in {}",
                        crate::tilde::Tilde::tilde(config_toml.as_path())
                    ),
                );
            }
            Message::ProjectNotRegistered {
                suggest_add: true, ..
            } => {
                push_unique(
                    &mut hints,
                    String::from("register it with `kick config add`"),
                );
            }
            Message::ChangesStagedForOtherCheckout { staged, .. } => {
                push_unique(
                    &mut hints,
                    format!(
                        "run `kick changes` from {} or `kick check` again here",
                        crate::tilde::Tilde::tilde(staged.as_path())
                    ),
                );
            }
            Message::PublishLeftoverBackup { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "move the backup back over `Cargo.toml`, or remove it if it is stale, before publishing again",
                    ),
                );
            }
            Message::MissingWasmTarget { target } => {
                push_unique(
                    &mut hints,
                    format!("add it with `rustup target add {target}`"),
                );
            }
            Message::TrugNoWasmProduced => {
                push_unique(
                    &mut hints,
                    String::from(
                        "the crate needs `crate-type = [\"cdylib\", \"rlib\"]` in `[lib]`",
                    ),
                );
            }
            Message::TrugNotInPackage { .. } => {
                push_unique(
                    &mut hints,
                    String::from("add it to `include` in `[package]`"),
                );
            }
            Message::CrateDirtyFiles { name, .. } => {
                push_unique(
                    &mut hints,
                    format!("commit them, or pass `--allow-dirty {name}` to publish anyway"),
                );
            }
            Message::PrepareCommandsNeedsFix => {
                push_unique(
                    &mut hints,
                    String::from("use `--fix` to try and fix the system"),
                );
            }
            Message::ReadmeLinksRewriteFailed {
                rust_src_hint: Some(hint),
                ..
            } => {
                push_unique(&mut hints, hint.clone());
            }
            Message::DeployNoProfilesDefined { section, profile } => {
                push_unique(
                    &mut hints,
                    format!("add a `[{section}.profiles.{profile}]` section"),
                );
            }
            Message::DeployDefaultProfileNoneDefined { section, default } => {
                push_unique(
                    &mut hints,
                    format!("add a `[{section}.profiles.{default}]` section"),
                );
            }
            Message::DeployAmbiguousProfile { section, .. } => {
                push_unique(
                    &mut hints,
                    format!("pass `--to <profile>` or set `default_profile` in `[{section}]`"),
                );
            }
            Message::DeployNoProfileSelected => {
                push_unique(
                    &mut hints,
                    String::from("pass `--to <profile>` to select one"),
                );
            }
            Message::DeployMissingSysusersUser { label } => {
                push_unique(
                    &mut hints,
                    format!("set `user` in `{label}` or pass `--service-user`"),
                );
            }
            Message::DeployMissingLocalHome { .. } => {
                push_unique(&mut hints, String::from("set `HOME`"));
            }
            Message::DeployMissingRemoteHome { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "the remote home directory is determined by the access check, so either don't pass `--no-check` or use an absolute path",
                    ),
                );
            }
            Message::DeployMissingHostForProfile { profile } => {
                push_unique(
                    &mut hints,
                    format!(
                        "deploy with `kick deploy --to {profile} --host <host>` or set `host` in `[deploy.profiles.{profile}]`"
                    ),
                );
            }
            Message::DeployMissingHost => {
                push_unique(
                    &mut hints,
                    String::from(
                        "deploy with `kick deploy --host <host>` or set `host` in `[deploy]`",
                    ),
                );
            }
            Message::DeployCannotDetermineBinary
            | Message::DeployNoBinTargets { .. }
            | Message::DeployAmbiguousBinary { .. } => {
                push_unique(
                    &mut hints,
                    String::from("set `binary` in the `[build]` section"),
                );
            }
            Message::DeploySshAccessFailed { .. } => {
                push_unique(
                    &mut hints,
                    String::from("pass `--no-check` to skip the ssh access check"),
                );
            }
            Message::DeployMissingSystemctl { .. } => {
                push_unique(
                    &mut hints,
                    String::from("pass `--no-systemd` to skip installing the systemd unit"),
                );
            }
            Message::DeployMissingSysusersTool { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "set `sysusers = false` in the systemd section to skip creating users",
                    ),
                );
            }
            Message::DeploySudoNeedsPassword { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "give the user a NOPASSWD entry in sudoers, or set `sudo = false` in `[deploy]` if deploying as root",
                    ),
                );
            }
            Message::TrugCommandFailed {
                never_started: true,
                ..
            } => {
                push_unique(
                    &mut hints,
                    String::from("kick needs trug 0.4.0 or later, see `trug --version`"),
                );
            }
            Message::MissingTrug => {
                push_unique(
                    &mut hints,
                    String::from(
                        "install it with `cargo install trug`, or see https://github.com/udoprog/trug#install",
                    ),
                );
            }
            Message::InitDirNotEmpty(_) => {
                push_unique(
                    &mut hints,
                    String::from("pass `--force` to move it aside and clone into it anyway"),
                );
            }
            Message::InitMissingGit => {
                push_unique(
                    &mut hints,
                    String::from("make sure `git` is installed and available on your PATH"),
                );
            }
            Message::ChangesUnexpectedFiles { .. } => {
                push_unique(&mut hints, String::from("run `kick check` again"));
            }
            Message::MsrvLeftoverBackup { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "move the backup back, or remove it if it is stale, before running again",
                    ),
                );
            }
            Message::UpgradeUnsavedChanges(_) => {
                push_unique(
                    &mut hints,
                    String::from(
                        "save pending changes with `kick changes --save` before upgrading",
                    ),
                );
            }
            Message::VersionMissingLevelForCrates { example, .. } => {
                push_unique(
                    &mut hints,
                    format!(
                        "name them after a level flag, like `--patch {example}`, or give one level flag without crates"
                    ),
                );
            }
            Message::ReleaseTagsExist { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "release another version, or delete a tag which is left over with `git tag -d <tag>`",
                    ),
                );
            }
            Message::VersionExactWithLevel => {
                push_unique(
                    &mut hints,
                    String::from("use `--exact <crate>=<version>` for the crates to set"),
                );
            }
            Message::VersionGroupConflictingLevels { .. } => {
                push_unique(
                    &mut hints,
                    String::from("use `--no-group` to bump them separately"),
                );
            }
            Message::VersionZeroZeroBumpDisallowed { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "every bump of a 0.0.z version is breaking for Cargo, so use `--breaking`, or `--patch` to bump the patch version explicitly",
                    ),
                );
            }
            Message::ConfigIdNotApplicable {
                hint: Some(hint), ..
            } => {
                push_unique(&mut hints, (*hint).to_owned());
            }
            Message::ConfigNotGlobalFile {
                kick_toml,
                user_d,
                repos_d,
                ..
            } => {
                push_unique(
                    &mut hints,
                    format!(
                        "use {}, a `*.toml` file under {}, or the same files of a repo under {}",
                        crate::tilde::Tilde::tilde(kick_toml.as_path()),
                        crate::tilde::Tilde::tilde(user_d.as_path()),
                        crate::tilde::Tilde::tilde(repos_d.as_path()),
                    ),
                );
            }
            Message::ConfigRegisteredInMultipleFiles { .. } => {
                push_unique(
                    &mut hints,
                    String::from("pick one with `--id` or `--config`"),
                );
            }
            Message::ConfigProjectNotRegistered { .. } => {
                push_unique(
                    &mut hints,
                    String::from("register it with `kick config add`"),
                );
            }
            Message::ConfigProjectDiscoveredOnly { .. } => {
                push_unique(
                    &mut hints,
                    String::from("add a `[repo]` section with `kick config add`"),
                );
            }
            Message::ConfigSyncMissingGit | Message::ConfigReposMissingGit => {
                push_unique(
                    &mut hints,
                    String::from("make sure `git` is installed and available on your PATH"),
                );
            }
            Message::ConfigSyncNoCheckouts { .. } | Message::ConfigNotGitCheckout(_) => {
                push_unique(
                    &mut hints,
                    String::from("make it a git checkout to sync it"),
                );
            }
            Message::ConfigDirtyCheckout(_) => {
                push_unique(
                    &mut hints,
                    String::from("commit or discard uncommitted changes before syncing"),
                );
            }
            Message::ConfigDetachedHead(_) => {
                push_unique(
                    &mut hints,
                    String::from("check out a branch before syncing"),
                );
            }
            Message::ConfigNoUpstreamBranch { .. } => {
                push_unique(
                    &mut hints,
                    String::from(
                        "set an upstream branch with `git branch --set-upstream-to <remote>/<branch>`",
                    ),
                );
            }
            Message::ConfigDetectingOriginUrl(_) => {
                push_unique(&mut hints, String::from("specify a URL with `--url`"));
            }
            Message::ConfigMigrateTargetExists(_) => {
                push_unique(&mut hints, String::from("pick another name"));
            }
            Message::ConfigMigrateLeftoverStaging { top, .. } => {
                push_unique(
                    &mut hints,
                    format!(
                        "move its contents back to {} or remove it",
                        crate::tilde::Tilde::tilde(top.as_path())
                    ),
                );
            }
            Message::ConfigMigrateLinkedWorktree(_) | Message::ConfigMigrateNotOwnCheckout(_) => {
                push_unique(&mut hints, String::from("pass `--force` to move it anyway"));
            }
            Message::ConfigRepoAlreadyExists { name, .. } => {
                push_unique(
                    &mut hints,
                    format!("remove it with `kick config repos rm {name}` or pick another name"),
                );
            }
            Message::ConfigRepoNotSafeToRemove { .. } => {
                push_unique(
                    &mut hints,
                    String::from("pass `--force` to remove it anyway"),
                );
            }
            Message::UpdateCommandRemoved => {
                push_unique(
                    &mut hints,
                    String::from(
                        "use `kick self-update` to update kick itself or `kick upgrade` to upgrade dependencies",
                    ),
                );
            }
            Message::SetNotFound { .. } => {
                push_unique(
                    &mut hints,
                    String::from("list available sets with `kick set ls`"),
                );
            }
            Message::DangerousRefused { phrase, .. }
            | Message::DangerousWrongPhrase {
                phrase,
                required: true,
                ..
            } => {
                push_unique(
                    &mut hints,
                    format!("pass `--allow-dangerous {phrase}` to go ahead"),
                );
            }
            Message::DangerousWrongPhrase {
                phrase,
                required: false,
                ..
            } => {
                push_unique(
                    &mut hints,
                    format!(
                        "pass `--allow-dangerous {phrase}`, or leave the option out, to go ahead"
                    ),
                );
            }
            Message::NestedCheckout { repo_dir, .. } => {
                push_unique(
                    &mut hints,
                    format!(
                        "run kick from the main checkout `{}` instead, or pass `--all`, `-p`/`--path` or `--set` to select repos explicitly",
                        repo_dir.tilde()
                    ),
                );
            }
            Message::BrokenWorktree {
                checkout, repo_dir, ..
            } => {
                push_unique(
                    &mut hints,
                    format!(
                        "this usually happens when the repo was moved; to fix the link, run `git worktree repair {}` from the main checkout `{}`",
                        checkout.tilde(),
                        repo_dir.tilde()
                    ),
                );
                push_unique(
                    &mut hints,
                    String::from(
                        "otherwise run kick from the main checkout, or pass `--all`, `-p`/`--path` or `--set` to select repos explicitly",
                    ),
                );
            }
            Message::UnregisteredCheckout {
                root,
                checkout,
                url,
                ..
            } => {
                push_unique(
                    &mut hints,
                    format!(
                        "pass `--all` to run the command over every repo in that {KICK_TOML} hierarchy (or in the global configuration, if it declares any) instead of just this project"
                    ),
                );
                push_unique(
                    &mut hints,
                    String::from("use `-p`/`--path` or `--set` to select repos explicitly"),
                );
                push_unique(
                    &mut hints,
                    format!(
                        "to make this error go away, register the project in `{}`:\n\n[repo.\"{checkout}\"]\nurl = \"{}\"",
                        root.join(KICK_TOML).tilde(),
                        url.as_deref().unwrap_or(URL_PLACEHOLDER)
                    ),
                );
            }
            Message::UnmatchedPathFilters { root, repos, .. } => {
                let examples = repos
                    .iter()
                    .take(PATH_EXAMPLES)
                    .map(|repo| format!("`{repo}`"))
                    .collect::<Vec<_>>();

                let examples = if examples.is_empty() {
                    String::new()
                } else {
                    format!(", such as {}", examples.join(" or "))
                };

                push_unique(
                    &mut hints,
                    format!(
                        "`-p` takes a directory inside of a repo, or a repo path relative to `{}` which supports the wildcards `*`, `?` and `[..]`{examples}",
                        root.tilde()
                    ),
                );
                push_unique(
                    &mut hints,
                    String::from(
                        "use `--all` to run over every repo, or `--set` to select repos by set",
                    ),
                );
            }
            Message::InvalidRepoNames {
                unknown,
                ambiguous,
                known,
            } => {
                if !unknown.is_empty() && !known.is_empty() {
                    let mut examples = known
                        .iter()
                        .take(NAME_EXAMPLES)
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>();

                    let more = known.len().saturating_sub(NAME_EXAMPLES);

                    if more > 0 {
                        examples.push(format!("and {more} more"));
                    }

                    push_unique(
                        &mut hints,
                        format!("known names are {}", examples.join(", ")),
                    );
                }

                if !ambiguous.is_empty() {
                    push_unique(
                        &mut hints,
                        String::from(
                            "select one of them with `-p`/`--path`, or give it a distinct `alias` in its configuration",
                        ),
                    );
                }

                push_unique(
                    &mut hints,
                    String::from(
                        "a repo's name is its `alias` if configured, else its `name`, else the last component of its directory",
                    ),
                );
            }
            _ => {}
        }
    }

    if hints.is_empty()
        && let Some(Source::Io(io_err)) = leaf
        && io_err.kind() == io::ErrorKind::PermissionDenied
    {
        push_unique(
            &mut hints,
            String::from("check file or directory permissions"),
        );
    }

    hints
}

fn push_unique(hints: &mut Vec<String>, hint: String) {
    if !hints.contains(&hint) {
        hints.push(hint);
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use reqwest::StatusCode;

    use super::super::{Context, Error, Message, SharedError};

    fn s(string: &str) -> String {
        string.to_owned()
    }

    fn p(path: &str) -> PathBuf {
        path.into()
    }

    fn caused_by(kind: io::ErrorKind, message: Message) -> Error {
        Err::<(), _>(io::Error::from(kind))
            .context(message)
            .unwrap_err()
    }

    fn spawning() -> Message {
        Message::Spawning {
            program: s("tool"),
            command: s("tool --flag"),
        }
    }

    const INSTALL_TOOL: &str = "make sure `tool` is installed and available on your PATH";

    /// Each message along with a part of the only hint it gives.
    fn single() -> Vec<(Message, &'static str)> {
        use Message::*;

        vec![
            (
                RestoreFileChanged {
                    path: p("/a"),
                    kept: p("/b"),
                },
                "compare `/a` with `/b`",
            ),
            (
                GithubApiError {
                    status: StatusCode::UNAUTHORIZED,
                    body: s(""),
                },
                "`kick login`",
            ),
            (
                GithubApiError {
                    status: StatusCode::FORBIDDEN,
                    body: s(""),
                },
                "API rate limit",
            ),
            (NoExecutionsFound, "`kick run`"),
            (
                ExecutionWorktreeGone {
                    id: s("a"),
                    repo: s("b"),
                    worktree: PathBuf::from("/b/wt"),
                },
                "`git worktree add`",
            ),
            (
                PersistentSetAlreadyExists {
                    name: s("a"),
                    can_force: true,
                },
                "`--force`",
            ),
            (
                PersistentSetNotFound {
                    name: s("a"),
                    can_create: true,
                },
                "`kick set create a`",
            ),
            (
                CannotRenameTemporarySet {
                    old: s("a"),
                    new: s("b"),
                },
                "`kick set create b --set a`",
            ),
            (NoWorkingGit, "`git` is installed"),
            (NodeNotFound, "install Node.js"),
            (
                NodeVersionNotFound {
                    major: 20,
                    alternatives: s(""),
                },
                "install Node.js 20 or newer",
            ),
            (ToolNotAvailable { tool: "tool" }, INSTALL_TOOL),
            (
                GitMissingRemote {
                    dir: p("/a"),
                    remote: s("origin"),
                },
                "`git remote add origin <url>`",
            ),
            (GitInvalidUrl, "`git@github.com:udoprog/kick`"),
            (ReleaseMissingVersion, "`--version`, `KICK_VERSION`"),
            (ReleaseBadDefine { define: s("a") }, "`--define KEY=VALUE`"),
            (
                WorkspaceAmbiguousPrimary {
                    candidates: s("a, b"),
                },
                "`primary_package`",
            ),
            (UnknownLint { name: s("a") }, "`kick lint ls`"),
            (
                NoDefaultConfigRepo {
                    names: s("a"),
                    config_toml: p("/a/config.toml"),
                },
                "in /a/config.toml",
            ),
            (
                ProjectNotRegistered {
                    path: p("/a"),
                    config: p("/b"),
                    suggest_add: true,
                },
                "`kick config add`",
            ),
            (
                ChangesStagedForOtherCheckout {
                    path: p("/a"),
                    staged: p("/b"),
                    current: p("/c"),
                },
                "`kick changes` from /b",
            ),
            (
                PublishLeftoverBackup {
                    backup: p("/a"),
                    manifest: p("/b"),
                },
                "back over `Cargo.toml`",
            ),
            (
                MissingWasmTarget { target: "wasm" },
                "`rustup target add wasm`",
            ),
            (TrugNoWasmProduced, "`crate-type = [\"cdylib\", \"rlib\"]`"),
            (TrugNotInPackage { wasm: s("a") }, "`include`"),
            (
                CrateDirtyFiles {
                    count: 1,
                    files: s("a"),
                    name: s("b"),
                },
                "`--allow-dirty b`",
            ),
            (PrepareCommandsNeedsFix, "`--fix`"),
            (
                ReadmeLinksRewriteFailed {
                    details: s("a"),
                    rust_src_hint: Some(s("add it")),
                },
                "add it",
            ),
            (
                DeployNoProfilesDefined {
                    section: s("deploy"),
                    profile: s("a"),
                },
                "`[deploy.profiles.a]`",
            ),
            (
                DeployDefaultProfileNoneDefined {
                    section: s("deploy"),
                    default: s("a"),
                },
                "`[deploy.profiles.a]`",
            ),
            (
                DeployAmbiguousProfile {
                    section: s("deploy"),
                    available: s("a, b"),
                },
                "`default_profile` in `[deploy]`",
            ),
            (DeployNoProfileSelected, "`--to <profile>`"),
            (
                DeployMissingSysusersUser { label: s("a") },
                "set `user` in `a`",
            ),
            (DeployMissingLocalHome { value: s("~") }, "`HOME`"),
            (
                DeployMissingRemoteHome {
                    value: s("~"),
                    host: s("a"),
                },
                "`--no-check`",
            ),
            (
                DeployMissingHostForProfile { profile: s("a") },
                "`kick deploy --to a --host <host>`",
            ),
            (DeployMissingHost, "`kick deploy --host <host>`"),
            (DeployCannotDetermineBinary, "set `binary`"),
            (DeployNoBinTargets { package: s("a") }, "set `binary`"),
            (
                DeployAmbiguousBinary {
                    package: s("a"),
                    candidates: s("`b`, `c`"),
                },
                "set `binary`",
            ),
            (
                DeploySshAccessFailed {
                    host: s("a"),
                    status: s("b"),
                },
                "`--no-check`",
            ),
            (DeployMissingSystemctl { host: s("a") }, "`--no-systemd`"),
            (
                DeployMissingSysusersTool {
                    host: s("a"),
                    command: s("b"),
                },
                "`sysusers = false`",
            ),
            (DeploySudoNeedsPassword { host: s("a") }, "`sudo = false`"),
            (
                TrugCommandFailed {
                    status: s("a"),
                    command: s("b"),
                    never_started: true,
                },
                "`trug --version`",
            ),
            (MissingTrug, "`cargo install trug`"),
            (InitDirNotEmpty(p("/a")), "`--force`"),
            (InitMissingGit, "`git` is installed"),
            (
                ChangesUnexpectedFiles {
                    path: p("/a"),
                    files: s("b"),
                },
                "`kick check`",
            ),
            (
                MsrvLeftoverBackup {
                    original: p("/a"),
                    path: p("/b"),
                },
                "move the backup back",
            ),
            (UpgradeUnsavedChanges(p("/a")), "`kick changes --save`"),
            (
                VersionMissingLevelForCrates {
                    crates: s("a, b"),
                    example: s("a"),
                },
                "`--patch a`",
            ),
            (
                ReleaseTagsExist {
                    dir: s("a"),
                    message: s("b"),
                    tags: s("c"),
                },
                "`git tag -d <tag>`",
            ),
            (VersionExactWithLevel, "`--exact <crate>=<version>`"),
            (
                VersionGroupConflictingLevels {
                    member: s("a"),
                    first: "patch",
                    other: s("b"),
                    second: "minor",
                    name: s("c"),
                },
                "`--no-group`",
            ),
            (
                VersionZeroZeroBumpDisallowed { detail: s("a") },
                "`--breaking`",
            ),
            (
                ConfigIdNotApplicable {
                    subcommand: "a",
                    hint: Some("leave it out"),
                },
                "leave it out",
            ),
            (
                ConfigNotGlobalFile {
                    path: p("/a"),
                    kick_toml: p("/b"),
                    user_d: p("/c"),
                    repos_d: p("/d"),
                },
                "use /b, a `*.toml` file under /c, or the same files of a repo under /d",
            ),
            (
                ConfigRegisteredInMultipleFiles {
                    dir: p("/a"),
                    files: s("b"),
                },
                "`--id` or `--config`",
            ),
            (
                ConfigProjectNotRegistered {
                    dir: p("/a"),
                    searched: s("b"),
                },
                "`kick config add`",
            ),
            (
                ConfigProjectDiscoveredOnly {
                    dir: p("/a"),
                    source: s("b"),
                },
                "`[repo]` section",
            ),
            (ConfigSyncMissingGit, "`git` is installed"),
            (ConfigReposMissingGit, "`git` is installed"),
            (
                ConfigSyncNoCheckouts { searched: s("a") },
                "make it a git checkout",
            ),
            (ConfigNotGitCheckout(p("/a")), "make it a git checkout"),
            (ConfigDirtyCheckout(p("/a")), "commit or discard"),
            (ConfigDetachedHead(p("/a")), "check out a branch"),
            (
                ConfigNoUpstreamBranch {
                    branch: s("a"),
                    dir: p("/b"),
                },
                "`git branch --set-upstream-to <remote>/<branch>`",
            ),
            (ConfigDetectingOriginUrl(p("/a")), "`--url`"),
            (ConfigMigrateTargetExists(p("/a")), "pick another name"),
            (
                ConfigMigrateLeftoverStaging {
                    staging: p("/a"),
                    top: p("/b"),
                },
                "back to /b",
            ),
            (ConfigMigrateLinkedWorktree(p("/a")), "`--force`"),
            (ConfigMigrateNotOwnCheckout(p("/a")), "`--force`"),
            (
                ConfigRepoAlreadyExists {
                    dir: p("/a"),
                    name: s("b"),
                },
                "`kick config repos rm b`",
            ),
            (
                ConfigRepoNotSafeToRemove {
                    dir: p("/a"),
                    reason: s("b"),
                },
                "`--force`",
            ),
            (UpdateCommandRemoved, "`kick self-update`"),
            (SetNotFound { name: s("a") }, "`kick set ls`"),
        ]
    }

    #[test]
    fn messages_give_their_hint() {
        for (message, expected) in single() {
            let name = format!("{message:?}");
            let hints = Error::new(message).hints();
            assert_eq!(hints.len(), 1, "{name}: {hints:?}");
            assert!(hints[0].contains(expected), "{name}: {hints:?}");
        }
    }

    #[test]
    fn messages_without_anything_to_suggest() {
        let messages = [
            Message::MissingStdin,
            Message::GithubApiError {
                status: StatusCode::NOT_FOUND,
                body: s(""),
            },
            Message::PersistentSetAlreadyExists {
                name: s("a"),
                can_force: false,
            },
            Message::PersistentSetNotFound {
                name: s("a"),
                can_create: false,
            },
            Message::ProjectNotRegistered {
                path: p("/a"),
                config: p("/b"),
                suggest_add: false,
            },
            Message::ReadmeLinksRewriteFailed {
                details: s("a"),
                rust_src_hint: None,
            },
            Message::TrugCommandFailed {
                status: s("a"),
                command: s("b"),
                never_started: false,
            },
            Message::ConfigIdNotApplicable {
                subcommand: "a",
                hint: None,
            },
            // Nothing says that the program is missing.
            spawning(),
        ];

        for message in messages {
            let name = format!("{message:?}");
            assert_eq!(Error::new(message).hints(), [""; 0], "{name}");
        }
    }

    #[test]
    fn missing_programs() {
        let executing = Message::Executing {
            program: s("tool"),
            command: s("tool --flag"),
        };

        for message in [spawning(), executing] {
            let error = caused_by(io::ErrorKind::NotFound, message.clone());
            assert_eq!(error.hints(), [INSTALL_TOOL]);

            let error = caused_by(io::ErrorKind::BrokenPipe, message);
            assert_eq!(error.hints(), [""; 0]);
        }
    }

    #[test]
    fn permission_denied_is_a_fallback() {
        let kind = io::ErrorKind::PermissionDenied;

        assert_eq!(
            caused_by(kind, Message::ReadingFile(p("/a"))).hints(),
            ["check file or directory permissions"]
        );

        let hints = caused_by(kind, Message::InitDirNotEmpty(p("/a"))).hints();
        assert_eq!(hints.len(), 1, "{hints:?}");
        assert!(hints[0].contains("`--force`"), "{hints:?}");
    }

    #[test]
    fn hints_come_from_the_whole_chain_once() {
        let inner = caused_by(io::ErrorKind::NotFound, spawning());
        let error = Err::<(), _>(Error::from(SharedError::from(inner)))
            .context(Message::ToolNotAvailable { tool: "tool" })
            .context(Message::NoExecutionsFound)
            .unwrap_err();

        assert_eq!(
            error.hints(),
            ["run a command like `kick run` first", INSTALL_TOOL]
        );
    }

    #[test]
    fn dangerous_phrases() {
        let wrong = |required| {
            Error::new(Message::DangerousWrongPhrase {
                given: s("x"),
                action: s("remove 2 things"),
                affected: s("\n  a: b"),
                phrase: s("remove-2-things"),
                required,
            })
        };

        let refused = Error::new(Message::DangerousRefused {
            action: s("remove 2 things"),
            affected: s("\n  a: b"),
            phrase: s("remove-2-things"),
        });

        let pass = ["pass `--allow-dangerous remove-2-things` to go ahead"];
        assert_eq!(refused.hints(), pass);
        assert_eq!(wrong(true).hints(), pass);
        assert_eq!(
            wrong(false).hints(),
            ["pass `--allow-dangerous remove-2-things`, or leave the option out, to go ahead"]
        );
    }

    #[test]
    fn nested_checkout() {
        let error = Error::new(Message::NestedCheckout {
            root: p("/src"),
            checkout: p("/src/repos/a/vendor/b"),
            repo: "repos/a".into(),
            repo_dir: p("/src/repos/a"),
        });

        assert_eq!(
            error.report(),
            "\
Error: The current directory is inside git checkout `/src/repos/a/vendor/b`, which is nested inside repo `repos/a` of kick's Kick.toml at `/src` but is not a git worktree of it

Hint: run kick from the main checkout `/src/repos/a` instead, or pass `--all`, `-p`/`--path` or `--set` to select repos explicitly
"
        );
    }

    #[test]
    fn broken_worktree() {
        let error = Error::new(Message::BrokenWorktree {
            root: p("/src"),
            checkout: p("/src/repos/a/wt"),
            gitdir: p("/src/repos/old/.git/worktrees/wt"),
            repo: "repos/a".into(),
            repo_dir: p("/src/repos/a"),
        });

        assert_eq!(
            error.report(),
            "\
Error: The current directory is inside git worktree `/src/repos/a/wt`, which is nested inside repo `repos/a` of kick's Kick.toml at `/src`, but its link is broken: its .git file points to gitdir `/src/repos/old/.git/worktrees/wt`, which does not exist

Hint: this usually happens when the repo was moved; to fix the link, run `git worktree repair /src/repos/a/wt` from the main checkout `/src/repos/a`
Hint: otherwise run kick from the main checkout, or pass `--all`, `-p`/`--path` or `--set` to select repos explicitly
"
        );
    }

    #[test]
    fn unregistered_checkout() {
        let error = |url: Option<&str>| {
            Error::new(Message::UnregisteredCheckout {
                root: p("/src"),
                dir: p("/src/repos/a"),
                checkout: "repos/a".into(),
                url: url.map(s),
            })
            .report()
        };

        assert_eq!(
            error(Some("https://example.com/a")),
            "\
Error: The current directory looks like a project (git checkout `/src/repos/a`) which is not tracked by kick's Kick.toml at `/src`

Hint: pass `--all` to run the command over every repo in that Kick.toml hierarchy (or in the global configuration, if it declares any) instead of just this project
Hint: use `-p`/`--path` or `--set` to select repos explicitly
Hint: to make this error go away, register the project in `/src/Kick.toml`:

[repo.\"repos/a\"]
url = \"https://example.com/a\"
"
        );

        let error = error(None);
        assert!(error.ends_with("url = \"<url of the repo>\"\n"), "{error}");
    }
}
