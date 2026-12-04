use std::iter::from_fn;

use nondestructive::toml::Table;

use crate::cargo::{DependenciesTable, Dependency, WorkspaceTable};
use crate::workspace::Crates;

use super::DependencyItem;

/// Looks up the table a workspace dependency is inherited from.
pub(super) type Accessor<'a> = fn(&WorkspaceTable<'a>) -> Option<DependenciesTable<'a>>;

/// Represents the `[dependencies]` section of a manifest.
pub(crate) struct Dependencies<'a> {
    doc: Table<'a>,
    crates: &'a Crates,
    accessor: Accessor<'a>,
}

impl<'a> Dependencies<'a> {
    pub(super) fn new(doc: Table<'a>, crates: &'a Crates, accessor: Accessor<'a>) -> Self {
        Self {
            doc,
            crates,
            accessor,
        }
    }

    /// Test if the dependencies section is empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.doc.is_empty()
    }

    /// Iterate over dependencies.
    pub(crate) fn iter(&self) -> impl Iterator<Item = Dependency<'a>> + 'a + use<'a> {
        let mut iter = self.doc.iter();
        let workspace = self.crates;
        let accessor = self.accessor;

        from_fn(move || {
            let (key, value) = iter.next()?;
            let value = DependencyItem::new(value);
            Some(Dependency::new(key, value, workspace, accessor))
        })
    }
}
