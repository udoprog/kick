pub(crate) mod latest;

use std::collections::{HashMap, HashSet};

use nondestructive::yaml;

use crate::actions::latest::{Latest, LatestVersions, parse_uses};
use crate::changes::WorkflowError;
use crate::edits::{self, Edits};
use crate::error::Result;
use crate::workflows::{Step, StepMapping};

/// A single actions check.
pub(crate) trait ActionsCheck {
    /// Check a step using the action `name`, where `uses` is its `uses` value
    /// if that can be edited.
    fn check(
        &self,
        name: &str,
        step: &Step,
        mapping: &StepMapping,
        uses: Option<yaml::Id>,
        edits: &mut Edits,
        errors: &mut Vec<WorkflowError>,
    ) -> Result<()>;
}

/// A collection of supported uses.
#[derive(Default)]
pub(crate) struct Actions<'a> {
    latest: HashMap<String, String>,
    cached: Option<&'a LatestVersions>,
    exclude: HashSet<String>,
    deny: HashMap<String, Option<Box<str>>>,
    checks: HashMap<String, &'a dyn ActionsCheck>,
}

impl<'a> Actions<'a> {
    /// Insert an expected use.
    pub(crate) fn latest(&mut self, name: &str, latest: &str) {
        self.latest.insert(name.into(), latest.into());
    }

    /// Use the latest versions of actions found through the cache for those
    /// actions which have no version set with [`Actions::latest`].
    pub(crate) fn cached(&mut self, versions: &'a LatestVersions) {
        self.cached = Some(versions);
    }

    /// Exclude an action (`owner/repo` or `owner/repo/path`) from version checks.
    pub(crate) fn exclude(&mut self, name: &str) {
        self.exclude.insert(name.into());
    }

    /// Test if an action is excluded from version checks.
    fn is_excluded(&self, base: &str, repo: Option<&str>) -> bool {
        self.exclude.contains(base) || repo.is_some_and(|r| self.exclude.contains(r))
    }

    /// The version `uses` (`owner/repo[/path]@ref`) should be changed to, if
    /// any, with a description of why.
    ///
    /// A version set with [`Actions::latest`] for `owner/repo[/path]` is
    /// required as it is. Otherwise the latest version from the cache is used
    /// if it is newer, keeping the style of the ref (see
    /// [`Latest::upgrade`]).
    pub(crate) fn outdated(&self, uses: &str) -> Option<(String, String)> {
        let (base, version) = uses.split_once('@')?;
        let parsed = parse_uses(uses);

        if self.is_excluded(base, parsed.map(|(name, _)| name)) {
            return None;
        }

        if let Some(expected) = self.get_latest(base) {
            if expected == version {
                return None;
            }

            return Some((
                format!("Outdated action: got `{version}` but expected `{expected}`"),
                format!("{base}@{expected}"),
            ));
        }

        let (name, _) = parsed?;
        let latest: &Latest = &self.cached?.entries.get(name)?.latest;
        let upgrade = latest.upgrade(version)?;

        Some((
            format!("Outdated action: got `{version}` but the latest is `{upgrade}`"),
            format!("{base}@{upgrade}"),
        ))
    }

    /// Deny the use of an action.
    pub(crate) fn deny(&mut self, name: &str, reason: Option<&str>) {
        self.deny.insert(name.into(), reason.map(Box::from));
    }

    /// Insert an actions check.
    pub(crate) fn check(&mut self, name: &str, check: &'a dyn ActionsCheck) {
        self.checks.insert(name.into(), check);
    }

    /// Get latest required.
    pub(crate) fn get_latest(&self, name: &str) -> Option<&str> {
        self.latest.get(name).map(|s| s.as_str())
    }

    /// Test if a crate is denied.
    pub(crate) fn is_denied(&self, name: &str) -> bool {
        self.deny.contains_key(name)
    }

    /// Get deny reason.
    pub(crate) fn get_deny_reason(&self, name: &str) -> Option<&str> {
        self.deny.get(name).and_then(Option::as_deref)
    }

    /// Get denied.
    pub(crate) fn get_check(&self, name: &str) -> Option<&dyn ActionsCheck> {
        self.checks.get(name).copied()
    }
}

pub(crate) struct ActionsRsToolchainActionsCheck;

impl ActionsCheck for ActionsRsToolchainActionsCheck {
    fn check(
        &self,
        name: &str,
        step: &Step,
        mapping: &StepMapping,
        uses: Option<yaml::Id>,
        edits: &mut Edits,
        errors: &mut Vec<WorkflowError>,
    ) -> Result<()> {
        let Some(uses_id) = uses else {
            errors.push(WorkflowError::Error {
                name: name.to_string(),
                reason: String::from("there are better alternatives"),
            });
            return Ok(());
        };

        let toolchain = step
            .with
            .get("toolchain")
            .map(|toolchain| toolchain.trim())
            .filter(|toolchain| !toolchain.is_empty())
            .unwrap_or("stable");

        let mut edits = edits.for_lint(crate::lints::CI);

        // Other toolchains have no ref of their own, but are an input of `master`.
        let (version, keep_toolchain) = if is_toolchain_ref(toolchain) {
            (toolchain, false)
        } else {
            ("master", true)
        };

        let is_dropped = |key: &str| match key {
            "toolchain" => !keep_toolchain,
            "profile" | "override" | "default" => true,
            _ => false,
        };

        if let Some(with) = mapping.with {
            if step.with.keys().all(|key| is_dropped(key)) {
                edits.remove_key(
                    mapping.id,
                    "dtolnay/rust-toolchain needs no inputs",
                    String::from("with"),
                );
            } else {
                for (key, value) in &step.with {
                    if key == "target" {
                        edits.insert_before(
                            with,
                            key.clone(),
                            "`target` is called `targets` in dtolnay/rust-toolchain",
                            String::from("targets"),
                            edits::Value::String(value.clone()),
                        );
                        edits.remove_key(
                            with,
                            "`target` is not an input of dtolnay/rust-toolchain",
                            key.clone(),
                        );
                    } else if key == "toolchain" && is_dropped(key) {
                        edits.remove_key(
                            with,
                            "`toolchain` is the version of dtolnay/rust-toolchain",
                            key.clone(),
                        );
                    } else if is_dropped(key) {
                        edits.remove_key(
                            with,
                            format_args!("`{key}` is not an input of dtolnay/rust-toolchain"),
                            key.clone(),
                        );
                    }
                }
            }
        }

        edits.set(
            uses_id,
            "actions-rs/toolchain has better alternatives",
            edits::Value::String(format!("dtolnay/rust-toolchain@{version}")),
        );

        Ok(())
    }
}

/// Test if `dtolnay/rust-toolchain` has a ref for the given toolchain, which it
/// has for channels and released versions.
fn is_toolchain_ref(toolchain: &str) -> bool {
    if matches!(toolchain, "stable" | "beta" | "nightly") {
        return true;
    }

    let is_number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    matches!(toolchain.split('.').count(), 2 | 3) && toolchain.split('.').all(is_number)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::Actions;
    use crate::actions::latest::{Entry, Latest, LatestVersions};

    fn versions(entries: &[(&str, Option<&str>, Option<&str>)]) -> LatestVersions {
        let mut versions = LatestVersions::default();

        for &(name, major, semver) in entries {
            versions.entries.insert(
                name.to_owned(),
                Entry {
                    latest: Latest {
                        major: major.map(str::to_owned),
                        semver: semver.map(str::to_owned),
                    },
                    fetched_at: Utc::now(),
                },
            );
        }

        versions
    }

    fn outdated(actions: &Actions<'_>, uses: &str) -> Option<String> {
        Some(actions.outdated(uses)?.1)
    }

    #[test]
    fn cached_versions_keep_ref_style() {
        let versions = versions(&[
            ("actions/checkout", Some("v5"), Some("v5.0.1")),
            ("github/codeql-action", Some("v4"), Some("v4.3.0")),
        ]);

        let mut actions = Actions::default();
        actions.cached(&versions);

        assert_eq!(
            outdated(&actions, "actions/checkout@v4").as_deref(),
            Some("actions/checkout@v5")
        );
        assert_eq!(
            outdated(&actions, "actions/checkout@v4.2.2").as_deref(),
            Some("actions/checkout@v5.0.1")
        );
        assert_eq!(outdated(&actions, "actions/checkout@v5"), None);
        assert_eq!(outdated(&actions, "actions/checkout@main"), None);
        assert_eq!(
            outdated(
                &actions,
                "actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683"
            ),
            None
        );
        // Actions in a subdirectory of the repo.
        assert_eq!(
            outdated(&actions, "github/codeql-action/init@v3").as_deref(),
            Some("github/codeql-action/init@v4")
        );
        // Not in the cache.
        assert_eq!(outdated(&actions, "actions/cache@v1"), None);

        let (reason, _) = actions.outdated("actions/checkout@v4").unwrap();
        assert_eq!(reason, "Outdated action: got `v4` but the latest is `v5`");
    }

    #[test]
    fn configured_latest_wins_over_cache() {
        let versions = versions(&[("actions/checkout", Some("v5"), Some("v5.0.1"))]);

        let mut actions = Actions::default();
        actions.latest("actions/checkout", "v4");
        actions.cached(&versions);

        assert_eq!(outdated(&actions, "actions/checkout@v4"), None);
        assert_eq!(
            outdated(&actions, "actions/checkout@v3").as_deref(),
            Some("actions/checkout@v4")
        );
        // Even downgrades and other ref styles, as before.
        assert_eq!(
            outdated(&actions, "actions/checkout@main").as_deref(),
            Some("actions/checkout@v4")
        );

        let (reason, _) = actions.outdated("actions/checkout@v3").unwrap();
        assert_eq!(reason, "Outdated action: got `v3` but expected `v4`");
    }

    #[test]
    fn excluded_actions_are_not_upgraded() {
        let versions = versions(&[
            ("dtolnay/rust-toolchain", None, Some("1.95.0")),
            ("github/codeql-action", Some("v4"), Some("v4.3.0")),
            ("actions/checkout", Some("v5"), Some("v5.0.1")),
        ]);

        let mut actions = Actions::default();
        actions.cached(&versions);
        actions.exclude("dtolnay/rust-toolchain");
        actions.exclude("github/codeql-action");

        assert_eq!(outdated(&actions, "dtolnay/rust-toolchain@1.80.0"), None);
        assert_eq!(outdated(&actions, "github/codeql-action/init@v3"), None);
        assert_eq!(
            outdated(&actions, "actions/checkout@v4").as_deref(),
            Some("actions/checkout@v5")
        );
    }
}
