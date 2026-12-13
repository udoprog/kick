use std::io;

use super::{Error, Message, Source};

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
                push_unique(
                    &mut hints,
                    format!("install Node.js {major} or newer"),
                );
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
                    String::from("set `primary_package` in `Kick.toml` to choose the primary crate"),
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
                push_unique(&mut hints, format!("add it with `rustup target add {target}`"));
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
            Message::DeployCannotDetermineBinary => {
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
                    String::from("save pending changes with `kick changes --save` before upgrading"),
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
                push_unique(
                    &mut hints,
                    String::from("pass `--force` to move it anyway"),
                );
            }
            Message::ConfigRepoAlreadyExists { name, .. } => {
                push_unique(
                    &mut hints,
                    format!(
                        "remove it with `kick config repos rm {name}` or pick another name"
                    ),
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
