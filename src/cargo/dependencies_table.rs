use nondestructive::toml::Table;

use crate::cargo::DependencyItem;

/// Represents the `[dependencies]` section of a manifest.
#[derive(Clone, Copy)]
pub(super) struct DependenciesTable<'a> {
    doc: Table<'a>,
}

impl<'a> DependenciesTable<'a> {
    pub(super) fn new(doc: Table<'a>) -> Self {
        Self { doc }
    }

    /// Get a dependency by its key.
    pub(super) fn get(&self, key: &str) -> Option<DependencyItem<'a>> {
        Some(DependencyItem::new(self.doc.get(key)?))
    }
}
