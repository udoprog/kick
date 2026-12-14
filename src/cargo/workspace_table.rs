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
        let members = self.doc.get("members").and_then(|v| v.as_array());

        members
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

    /// The `[workspace.package] edition` field.
    pub(crate) fn package_edition(&self) -> Option<&'a str> {
        self.package("edition")?.as_str()
    }

    /// Workspace dependencies.
    pub(super) fn dependencies(&self) -> Option<DependenciesTable<'a>> {
        let doc = self.doc.get(DEPENDENCIES)?.as_table()?;
        Some(DependenciesTable::new(doc))
    }
}
