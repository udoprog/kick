use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::str;
use std::sync::Arc;

use crate::error::{Message, Result};
use fanfare::Scope;
use semver::Version;

use crate::config::{Distribution, Os};
use crate::process::Command;
use crate::workflows::Eval;

use super::env::TEMP_DIR;
use super::host::{self, Host};
use super::sessions::Claim;
use super::{ActionRunners, Actions, Remediations, SessionConfig};

const CURL: &str = "curl --proto '=https' --tlsv1.2 -sSf";
const DEBIAN_WANTED: &[&str] = &["gcc", "pkg-config", "libssl-dev"];
const FEDORA_WANTED: &[&str] = &["gcc", "openssl-devel"];

/// Preparations that need to be done before running a batch.
pub(crate) struct Session {
    /// WSL distributions that need to be available.
    pub(super) dists: BTreeSet<Distribution>,
    /// Whether we are running on the current distro.
    pub(super) is_same: bool,
    /// Loaded distributions.
    prepared_dists: BTreeSet<Distribution>,
    /// Prepared node versions.
    prepared_node_versions: BTreeSet<(Distribution, Version)>,
    /// Whether we have prepared the same distro.
    is_same_prepare: bool,
    /// Actions that need to be synchronized.
    pub(super) actions: Actions,
    /// Runners associated with actions.
    pub(super) runners: ActionRunners,
    /// The directory of the session, which is removed at the end of it.
    dir: Option<PathBuf>,
    /// Keeps other runs from removing the directory, once there is one.
    claim: Option<Claim>,
    /// Unique sequence number.
    sequence: u32,
    /// Keep temporary files.
    keep: bool,
    /// What runs the commands.
    pub(super) host: Arc<dyn Host>,
}

impl Session {
    /// Construct a new preparation.
    pub(crate) fn new(c: &SessionConfig<'_, '_>) -> Self {
        Self {
            dists: BTreeSet::new(),
            is_same: false,
            prepared_dists: BTreeSet::new(),
            prepared_node_versions: BTreeSet::new(),
            is_same_prepare: false,
            actions: Actions::default(),
            runners: ActionRunners::default(),
            dir: c.session_dir().ok(),
            claim: None,
            sequence: 0,
            keep: c.keep,
            host: Arc::new(host::System),
        }
    }

    /// Get ready for another job, which is not to see what those before it left
    /// in `$RUNNER_TEMP`.
    pub(super) fn start_job(&self) -> Result<()> {
        match &self.dir {
            Some(dir) => self.host.remove(&dir.join(TEMP_DIR)),
            None => Ok(()),
        }
    }

    /// Claim the directory of the session, which is to be done before anything
    /// is put in it.
    pub(super) fn claim(&mut self) -> Result<()> {
        if let (None, Some(dir)) = (&self.claim, &self.dir) {
            self.claim = Some(self.host.claim(dir, self.keep)?);
        }

        Ok(())
    }

    /// Access a unique sequence number.
    pub(crate) fn sequence(&mut self) -> u32 {
        let sequence = self.sequence;
        self.sequence = self.sequence.saturating_add(1);
        sequence
    }

    /// Access actions to prepare.
    pub(super) fn actions_mut(&mut self) -> &mut Actions {
        &mut self.actions
    }

    /// Access prepared runners, if they are available.
    pub(crate) fn runners(&self) -> &ActionRunners {
        &self.runners
    }

    /// Run all preparations, which are shown with `scope`.
    pub(super) fn prepare(
        &mut self,
        scope: &Scope,
        config: &SessionConfig<'_, '_>,
        eval: &Eval,
    ) -> Result<Remediations> {
        let mut suggestions = Remediations::default();

        if !self.dists.is_empty() {
            self.prepare_wsl(scope, config, &mut suggestions)?;
        }

        if self.is_same && !self.is_same_prepare {
            self.prepare_same(scope, config, &mut suggestions)?;
            self.is_same_prepare = true;
        }

        self.actions
            .synchronize(scope, &mut self.runners, config.cx, eval)?;

        while let Some(version) = self.actions.found_node_versions.pop_first() {
            self.prepare_node_version(scope, &version, config, &mut suggestions)?;
        }

        Ok(suggestions)
    }

    fn prepare_wsl(
        &mut self,
        scope: &Scope,
        config: &SessionConfig,
        suggestions: &mut Remediations,
    ) -> Result<()> {
        let Some(wsl) = config.cx.system.wsl.first() else {
            return Err(Message::WslNotAvailable.into());
        };

        let available = wsl.list(scope)?;

        let available = available
            .into_iter()
            .map(Distribution::from_string_ignore_case)
            .collect::<BTreeSet<_>>();

        for &dist in &self.dists {
            if !self.prepared_dists.insert(dist) {
                continue;
            }

            let mut has_wsl = true;

            if dist != Distribution::Other && !available.contains(&dist) {
                let mut command = Command::new(&wsl.path);

                command
                    .arg("--install")
                    .arg(dist.to_string())
                    .arg("--no-launch");

                suggestions.command(format_args!("WSL distro {dist} is missing"), command);

                match dist {
                    Distribution::Ubuntu | Distribution::Debian => {
                        let mut command = Command::new("ubuntu");
                        command.arg("install");
                        suggestions.command(
                            format_args!("WSL distro {dist} needs to be configured"),
                            command,
                        );
                    }
                    _ => {}
                }

                has_wsl = false;
            }

            let has_rustup = if has_wsl {
                let mut command = wsl.shell(&config.path, dist);

                let status = command
                    .args(["rustup", "--version"])
                    .lookup()
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status_in(scope, config.verbose)?;

                status.success()
            } else {
                false
            };

            if !has_rustup {
                let mut command = wsl.shell(&config.path, dist);
                command
                    .args(["bash", "-i", "-c"])
                    .arg(format!("{CURL} https://sh.rustup.rs | sh -s -- -y"));
                suggestions.command(format_args!("WSL distro {dist} is missing rustup"), command);
            }

            match dist {
                Distribution::Ubuntu | Distribution::Debian => {
                    config.cx.system.debian_ensure_wsl_packages(
                        scope,
                        &config.path,
                        dist,
                        DEBIAN_WANTED,
                        suggestions,
                    )?;
                }
                _ => {}
            }
        }

        Ok(())
    }

    /// Prepare the same distro.
    fn prepare_same(
        &mut self,
        scope: &Scope,
        config: &SessionConfig,
        suggestions: &mut Remediations,
    ) -> Result<()> {
        let os = &config.cx.os;
        let dist = &config.cx.dist;

        match os {
            Os::Windows => {}
            Os::Linux => match dist {
                Distribution::Ubuntu | Distribution::Debian => {
                    config.cx.system.debian_ensure_packages(
                        scope,
                        dist,
                        DEBIAN_WANTED,
                        suggestions,
                    )?;
                }
                Distribution::Fedora => {
                    config.cx.system.fedora_ensure_packages(
                        scope,
                        dist,
                        FEDORA_WANTED,
                        suggestions,
                    )?;
                }
                Distribution::Other => {}
            },
            Os::Mac => {}
            Os::Other(..) => {}
        }

        Ok(())
    }

    fn prepare_node_version(
        &mut self,
        scope: &Scope,
        version: &Version,
        config: &SessionConfig,
        suggestions: &mut Remediations,
    ) -> Result<()> {
        let mut to_be_done = Vec::new();

        for &dist in &self.dists {
            if !self.prepared_node_versions.insert((dist, version.clone())) {
                continue;
            }

            to_be_done.push(dist);
        }

        if to_be_done.is_empty() {
            return Ok(());
        }

        match config.cx.os {
            Os::Windows => {
                let Some(wsl) = config.cx.system.wsl.first() else {
                    return Err(Message::WslNotAvailable.into());
                };

                let available = wsl.list(scope)?;

                let available = available
                    .into_iter()
                    .map(Distribution::from_string_ignore_case)
                    .collect::<BTreeSet<_>>();

                for dist in to_be_done {
                    if !available.contains(&dist) {
                        tracing::warn!(
                            "Cannot ensure node version {version} in WSL distro {dist} because the distro is not available"
                        );
                        continue;
                    }

                    match dist {
                        Distribution::Ubuntu | Distribution::Debian => {
                            config.cx.system.debian_ensure_wsl_packages(
                                scope,
                                &config.path,
                                dist,
                                [format!("nodejs{}", version.major)],
                                suggestions,
                            )?;
                        }
                        _ => {}
                    }
                }
            }
            Os::Linux => {
                for dist in to_be_done {
                    match dist {
                        Distribution::Ubuntu | Distribution::Debian => {
                            config.cx.system.debian_ensure_packages(
                                scope,
                                dist,
                                [format!("nodejs{}", version.major)],
                                suggestions,
                            )?;
                        }
                        Distribution::Fedora => {
                            config.cx.system.fedora_ensure_packages(
                                scope,
                                dist,
                                [format!("nodejs{}", version.major)],
                                suggestions,
                            )?;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        Ok(())
    }

    /// Clean up any remaining temporary files.
    fn cleanup(&mut self) {
        if self.keep {
            return;
        }

        if let Some(dir) = self.dir.take()
            && let Err(error) = self.host.remove(&dir)
        {
            tracing::warn!("{error:#}");
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cleanup();
    }
}
