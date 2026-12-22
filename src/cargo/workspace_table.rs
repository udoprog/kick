use nondestructive::toml::{Table, Value};
use relative_path::RelativePath;

use crate::cargo::{DEPENDENCIES, DependenciesTable};

/// Represents the `[workspace]` section of a manifest.
#[derive(Clone, Copy)]
pub(crate) struct WorkspaceTable<'a> {
    doc: Table<'a>,
}

impl<'a> WorkspaceTable<'a> {
    pub(super) fn new(doc: Table<'a>) -> Self {
        Self { doc }
    }

    /// Get list of members.
    pub(crate) fn members(&self) -> impl Iterator<Item = &'a RelativePath> + use<'a> {
        self.paths("members")
    }

    /// Whether `exclude` leaves out the directory `dir`, which is relative to
    /// the one of the workspace.
    ///
    /// As in Cargo, `exclude` has no wildcards, and anything under a path
    /// which is written out in `members` is not excluded.
    pub(crate) fn is_excluded(&self, dir: &RelativePath) -> bool {
        let dir = dir.normalize();
        let is_under = |path: &RelativePath| dir.starts_with(path.normalize());
        self.paths("exclude").any(is_under) && !self.paths("members").any(is_under)
    }

    fn paths(&self, key: &str) -> impl Iterator<Item = &'a RelativePath> + use<'a> {
        let paths = self.doc.get(key).and_then(|v| v.as_array());

        paths
            .into_iter()
            .flatten()
            .flat_map(|v| Some(RelativePath::new(v.as_str()?)))
    }

    /// A key of the `[workspace.package]` table.
    pub(super) fn package(&self, key: &str) -> Option<Value<'a>> {
        self.doc.get("package")?.as_table()?.get(key)
    }

    /// The `[workspace.package] version` field.
    pub(crate) fn package_version(&self) -> Option<&'a str> {
        self.package("version")?.as_str()
    }

    /// Workspace dependencies.
    pub(super) fn dependencies(&self) -> Option<DependenciesTable<'a>> {
        let doc = self.doc.get(DEPENDENCIES)?.as_table()?;
        Some(DependenciesTable::new(doc))
    }
}
