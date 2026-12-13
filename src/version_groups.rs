//! Support for groups of crates which share a single version.
//!
//! See the `[[version_group]]` configuration.

use std::collections::{BTreeSet, HashMap};

use semver::Version;

use crate::cargo::Package;
use crate::error::{Context, Error, Message, Result};
use crate::workspace::Crates;

/// A configured group of crates which should be versioned together.
#[derive(Debug, Clone)]
pub(crate) struct VersionGroup {
    /// The name of the group, used for it in release commit messages and
    /// tags.
    pub(crate) name: Option<String>,
    /// Package names of crates in the group.
    pub(crate) crates: Vec<String>,
}

/// Version groups resolved against the crates known in a workspace.
#[derive(Debug, Default)]
pub(crate) struct ResolvedGroups {
    /// Groups of crate names, each sorted and de-duplicated.
    groups: Vec<Vec<String>>,
    /// The name each group is released as: its configured name, or else the
    /// first releasable crate listed in it.
    entries: Vec<String>,
    /// Map from crate name to the index of the group it belongs to.
    by_crate: HashMap<String, usize>,
}

impl ResolvedGroups {
    /// Resolve groups against the set of known crate names.
    ///
    /// The `releasable` crates are the known crates which can be released,
    /// such as those which are published. An unnamed group is released as
    /// the first of them listed in it, in configuration order.
    ///
    /// Errors if a group names an unknown crate, if a crate belongs to more
    /// than one group, if two groups share a name, or if a group is named
    /// after a crate which is not one of its members.
    pub(crate) fn resolve<'a, I>(
        groups: I,
        known: &BTreeSet<&str>,
        releasable: &BTreeSet<&str>,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = &'a VersionGroup>,
    {
        let mut out = Self::default();

        for group in groups {
            let mut members = BTreeSet::new();

            for name in &group.crates {
                if !known.contains(name.as_str()) {
                    let known = known.iter().copied().collect::<Vec<_>>().join(", ");
                    return Err(Error::from(Message::VersionGroupUnknownCrate {
                        name: name.clone(),
                        members: group.crates.join(", "),
                        known,
                    }));
                }

                members.insert(name.clone());
            }

            let Some(first) = group.crates.first() else {
                continue;
            };

            let index = out.groups.len();

            let entry = match &group.name {
                Some(name) => {
                    if known.contains(name.as_str()) && !members.contains(name) {
                        return Err(Error::from(Message::VersionGroupNameOutsideGroup {
                            name: name.clone(),
                            members: group.crates.join(", "),
                        }));
                    }

                    let existing = out
                        .groups
                        .iter()
                        .zip(&out.entries)
                        .find(|(_, e)| *e == name);

                    if let Some((existing, _)) = existing {
                        return Err(Error::from(Message::VersionGroupDuplicateName {
                            name: name.clone(),
                            first: existing.join(", "),
                            second: group.crates.join(", "),
                        }));
                    }

                    name.clone()
                }
                None => group
                    .crates
                    .iter()
                    .find(|c| releasable.contains(c.as_str()))
                    .unwrap_or(first)
                    .clone(),
            };

            for name in &members {
                if let Some(existing) = out.by_crate.get(name).and_then(|&i| out.groups.get(i)) {
                    return Err(Error::from(Message::VersionGroupDuplicateCrate {
                        name: name.clone(),
                        first: existing.join(", "),
                        second: members.iter().cloned().collect::<Vec<_>>().join(", "),
                    }));
                }

                out.by_crate.insert(name.clone(), index);
            }

            out.groups.push(members.into_iter().collect());
            out.entries.push(entry);
        }

        Ok(out)
    }

    /// Get the members of the group the given crate belongs to, if any.
    pub(crate) fn group_of(&self, name: &str) -> Option<&[String]> {
        let index = *self.by_crate.get(name)?;
        self.groups.get(index).map(Vec::as_slice)
    }

    /// Get the name the group the given crate belongs to is released as, if
    /// it is in a group.
    pub(crate) fn entry_of(&self, name: &str) -> Option<&str> {
        let index = *self.by_crate.get(name)?;
        self.entries.get(index).map(String::as_str)
    }

    /// Iterate over all groups.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &[String]> {
        self.groups.iter().map(Vec::as_slice)
    }
}

/// The version of a package, accounting for workspace inheritance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PackageVersion {
    /// The version is specified directly in `package.version`.
    Explicit(Version),
    /// The version is inherited through `version.workspace = true`, with the
    /// version of the workspace if it is known.
    Inherited(Option<Version>),
    /// No version is specified.
    Missing,
}

impl PackageVersion {
    /// Get the effective version, if any.
    pub(crate) fn version(&self) -> Option<&Version> {
        match self {
            PackageVersion::Explicit(version) => Some(version),
            PackageVersion::Inherited(version) => version.as_ref(),
            PackageVersion::Missing => None,
        }
    }

    /// Test if the version is inherited from the workspace.
    pub(crate) fn is_inherited(&self) -> bool {
        matches!(self, PackageVersion::Inherited(..))
    }
}

/// Get the `[workspace.package] version` of the workspace, if any.
pub(crate) fn workspace_version(crates: &Crates) -> Result<Option<Version>> {
    for (_, workspace) in crates.workspaces() {
        if let Some(version) = workspace.package_version() {
            return Ok(Some(
                Version::parse(version)
                    .with_context(|| Message::InvalidSemver(version.to_owned()))?,
            ));
        }
    }

    Ok(None)
}

/// Determine the version of a package.
pub(crate) fn package_version(
    package: Package<'_>,
    workspace: Option<&Version>,
) -> Result<PackageVersion> {
    if let Some(version) = package.version() {
        return Ok(PackageVersion::Explicit(
            Version::parse(version).with_context(|| Message::InvalidSemver(version.to_owned()))?,
        ));
    }

    let inherited = package
        .table()
        .get("version")
        .and_then(|value| value.as_table())
        .and_then(|table| table.get("workspace"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    if inherited {
        return Ok(PackageVersion::Inherited(workspace.cloned()));
    }

    Ok(PackageVersion::Missing)
}

/// Find crates whose version disagrees with the other members of their group.
///
/// Returns a map from the name of each disagreeing crate to the version it
/// is expected to have, which is the highest version in its group. Crates
/// without a known version are ignored.
pub(crate) fn mismatches<'a, I>(groups: &ResolvedGroups, versions: I) -> HashMap<String, Version>
where
    I: IntoIterator<Item = (&'a str, Option<&'a Version>)>,
{
    let versions = versions
        .into_iter()
        .flat_map(|(name, version)| Some((name, version?)))
        .collect::<HashMap<_, _>>();

    let mut out = HashMap::new();

    for group in groups.iter() {
        let Some(max) = group
            .iter()
            .flat_map(|m| versions.get(m.as_str()).copied())
            .max()
        else {
            continue;
        };

        for member in group {
            if let Some(&version) = versions.get(member.as_str())
                && version != max
            {
                out.insert(member.clone(), max.clone());
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use semver::Version;

    use super::{ResolvedGroups, VersionGroup};

    fn group(crates: &[&str]) -> VersionGroup {
        VersionGroup {
            name: None,
            crates: crates.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn named(name: &str, crates: &[&str]) -> VersionGroup {
        VersionGroup {
            name: Some(name.to_owned()),
            ..group(crates)
        }
    }

    #[test]
    fn resolve_groups() {
        let known = BTreeSet::from(["a", "b", "c", "d"]);
        let groups = [group(&["b", "a"]), group(&["c"])];
        let resolved = ResolvedGroups::resolve(&groups, &known, &known).unwrap();

        assert_eq!(
            resolved.group_of("a"),
            Some(&["a".to_owned(), "b".to_owned()][..])
        );
        assert_eq!(resolved.group_of("b"), resolved.group_of("a"));
        assert_eq!(resolved.group_of("c"), Some(&["c".to_owned()][..]));
        assert_eq!(resolved.group_of("d"), None);
        assert_eq!(resolved.iter().count(), 2);
    }

    #[test]
    fn resolve_entries() {
        let known = BTreeSet::from(["a", "b", "c", "d", "e"]);
        let groups = [
            group(&["b", "a"]),
            named("cd", &["c", "d"]),
            named("e", &["e"]),
        ];
        let resolved = ResolvedGroups::resolve(&groups, &known, &known).unwrap();

        assert_eq!(resolved.entry_of("a"), Some("b"));
        assert_eq!(resolved.entry_of("b"), Some("b"));
        assert_eq!(resolved.entry_of("c"), Some("cd"));
        assert_eq!(resolved.entry_of("d"), Some("cd"));
        assert_eq!(resolved.entry_of("e"), Some("e"));
    }

    #[test]
    fn resolve_entry_skips_unreleasable() {
        let known = BTreeSet::from(["a", "b", "c"]);
        let releasable = BTreeSet::from(["a", "b"]);
        let groups = [group(&["c", "b", "a"]), group(&["c"])];
        let resolved = ResolvedGroups::resolve(&groups[..1], &known, &releasable).unwrap();

        assert_eq!(resolved.entry_of("a"), Some("b"));
        assert_eq!(resolved.entry_of("c"), Some("b"));

        let resolved = ResolvedGroups::resolve(&groups[1..], &known, &releasable).unwrap();
        assert_eq!(resolved.entry_of("c"), Some("c"));
    }

    #[test]
    fn resolve_duplicate_names() {
        let known = BTreeSet::from(["a", "b"]);
        let groups = [named("x", &["a"]), named("x", &["b"])];
        let error = ResolvedGroups::resolve(&groups, &known, &known).unwrap_err();
        assert!(error.to_string().contains("both named `x`"), "{error}");
    }

    #[test]
    fn resolve_name_of_outside_crate() {
        let known = BTreeSet::from(["a", "b"]);
        let groups = [named("b", &["a"])];
        let error = ResolvedGroups::resolve(&groups, &known, &known).unwrap_err();
        assert!(
            error.to_string().contains("outside of the group"),
            "{error}"
        );
    }

    #[test]
    fn resolve_unknown_crate() {
        let known = BTreeSet::from(["a"]);
        let groups = [group(&["a", "nope"])];
        let error = ResolvedGroups::resolve(&groups, &known, &known).unwrap_err();
        assert!(
            error.to_string().contains("unknown crate `nope`"),
            "{error}"
        );
    }

    #[test]
    fn resolve_crate_in_two_groups() {
        let known = BTreeSet::from(["a", "b", "c"]);
        let groups = [group(&["a", "b"]), group(&["b", "c"])];
        let error = ResolvedGroups::resolve(&groups, &known, &known).unwrap_err();
        assert!(error.to_string().contains("more than one group"), "{error}");
    }

    #[test]
    fn duplicate_within_group_is_fine() {
        let known = BTreeSet::from(["a", "b"]);
        let groups = [group(&["a", "b", "a"])];
        let resolved = ResolvedGroups::resolve(&groups, &known, &known).unwrap();
        assert_eq!(resolved.group_of("a").unwrap().len(), 2);
    }

    #[test]
    fn mismatches() {
        let known = BTreeSet::from(["a", "b", "c", "d", "e"]);
        let groups = [group(&["a", "b", "c"]), group(&["d", "e"])];
        let resolved = ResolvedGroups::resolve(&groups, &known, &known).unwrap();

        let v1 = Version::new(1, 0, 0);
        let v2 = Version::new(1, 2, 0);

        let out = super::mismatches(
            &resolved,
            [
                ("a", Some(&v1)),
                ("b", Some(&v2)),
                ("c", None),
                ("d", Some(&v1)),
                ("e", Some(&v1)),
            ],
        );

        assert_eq!(out.len(), 1);
        assert_eq!(out.get("a"), Some(&v2));
    }
}
