use nondestructive::toml::{Array, Table, TableMut, Value};
use relative_path::RelativePath;

use crate::cargo::RustVersion;
use crate::error::{Context, Error, Message, Result};
use crate::model::{PackageParams, RepoRef};
use crate::workspace::Crates;

macro_rules! insert_field {
    ($insert:ident, $field:literal) => {
        pub(crate) fn $insert<S>(&mut self, value: S) -> Result<()>
        where
            S: AsRef<str>,
        {
            self.doc.insert_string($field, value.as_ref());
            Ok(())
        }
    };
}

macro_rules! insert_list {
    ($insert:ident, $name:literal) => {
        pub(crate) fn $insert<I>(&mut self, iter: I) -> Result<()>
        where
            I: IntoIterator,
            I::Item: AsRef<str>,
        {
            self.insert_strings($name, iter);
            Ok(())
        }
    };
}

/// Represents the `[package]` section of a manifest.
#[derive(Clone, Copy)]
pub(crate) struct Package<'a> {
    doc: Table<'a>,
    /// The directory of the manifest.
    dir: &'a RelativePath,
}

impl<'a> Package<'a> {
    #[inline]
    pub(crate) fn new(doc: Table<'a>, dir: &'a RelativePath) -> Self {
        Self { doc, dir }
    }

    /// The `[package]` table.
    #[inline]
    pub(crate) fn table(&self) -> Table<'a> {
        self.doc
    }

    /// Whether `field` is inherited from the workspace, as with
    /// `license.workspace = true`.
    pub(crate) fn inherits(&self, field: &str) -> bool {
        self.table()
            .get(field)
            .and_then(|value| value.as_table()?.get("workspace")?.as_bool())
            .unwrap_or(false)
    }

    /// Get a field, or the value in the `[workspace.package]` of the workspace
    /// the package belongs to if it is inherited.
    fn resolve(&self, crates: &'a Crates, field: &str) -> Option<Value<'a>> {
        if self.inherits(field) {
            let (_, workspace) = crates.workspace_of(self.dir)?;
            return workspace.package(field);
        }

        self.table().get(field)
    }

    /// Get a string field, which may be inherited.
    #[inline]
    fn string(&self, crates: &'a Crates, field: &str) -> Option<&'a str> {
        self.resolve(crates, field)?.as_str()
    }

    /// Get an array field, which may be inherited.
    #[inline]
    fn array(&self, crates: &'a Crates, field: &str) -> Option<Array<'a>> {
        self.resolve(crates, field)?.as_array()
    }

    /// Get authors.
    #[inline]
    pub(crate) fn authors(&self, crates: &'a Crates) -> Option<Array<'a>> {
        self.array(crates, "authors")
    }

    /// Get categories.
    #[inline]
    pub(crate) fn categories(&self, crates: &'a Crates) -> Option<Array<'a>> {
        self.array(crates, "categories")
    }

    /// Get keywords.
    #[inline]
    pub(crate) fn keywords(&self, crates: &'a Crates) -> Option<Array<'a>> {
        self.array(crates, "keywords")
    }

    /// Get description.
    #[inline]
    pub(crate) fn description(&self, crates: &'a Crates) -> Option<&'a str> {
        self.string(crates, "description")
    }

    /// Test if package should or should not be published.
    ///
    /// Like in Cargo, an empty list of registries is the same as `false`.
    pub(crate) fn is_publish(&self, crates: &'a Crates) -> bool {
        let Some(publish) = self.resolve(crates, "publish") else {
            return true;
        };

        match publish.as_array() {
            Some(registries) => !registries.is_empty(),
            None => publish.as_bool().unwrap_or(true),
        }
    }

    /// Test if the package is published to crates.io, which it isn't if it
    /// lists any other registry.
    pub(crate) fn is_publish_to_crates_io(&self, crates: &'a Crates) -> bool {
        self.is_publish(crates)
            && self
                .array(crates, "publish")
                .into_iter()
                .flatten()
                .all(|registry| registry.as_str() == Some("crates-io"))
    }

    /// Get a boolean field.
    #[inline]
    fn bool(&self, field: &str) -> Option<bool> {
        self.table().get(field)?.as_bool()
    }

    /// Get the version field, unless it is inherited from the workspace.
    #[inline]
    pub(crate) fn version(&self) -> Option<&'a str> {
        self.table().get("version")?.as_str()
    }

    /// Get the version field, which may be inherited.
    #[inline]
    pub(crate) fn resolved_version(&self, crates: &'a Crates) -> Option<&'a str> {
        self.string(crates, "version")
    }

    /// Get the license field.
    #[inline]
    pub(crate) fn license(&self, crates: &'a Crates) -> Option<&'a str> {
        self.string(crates, "license")
    }

    /// Get the readme field.
    #[inline]
    pub(crate) fn readme(&self, crates: &'a Crates) -> Option<&'a str> {
        self.string(crates, "readme")
    }

    /// Get the repository field.
    #[inline]
    pub(crate) fn repository(&self, crates: &'a Crates) -> Option<&'a str> {
        self.string(crates, "repository")
    }

    /// Get the homepage field.
    #[inline]
    pub(crate) fn homepage(&self, crates: &'a Crates) -> Option<&'a str> {
        self.string(crates, "homepage")
    }

    /// Get the name of the package.
    #[inline]
    pub(crate) fn name(&self) -> Result<&'a str> {
        self.table()
            .get("name")
            .and_then(|value| value.as_str())
            .ok_or_else(|| Error::from(Message::CargoMissingPackageName))
    }

    /// Get the edition field.
    #[inline]
    pub(crate) fn edition(&self, crates: &'a Crates) -> Option<&'a str> {
        self.string(crates, "edition")
    }

    /// Rust version.
    #[inline]
    pub(crate) fn rust_version(&self, crates: &'a Crates) -> Option<RustVersion> {
        RustVersion::parse(self.string(crates, "rust-version")?)
    }

    /// Test if Cargo discovers the bin targets of the package, which it does
    /// unless `autobins = false`.
    #[inline]
    pub(crate) fn is_autobins(&self) -> bool {
        self.bool("autobins").unwrap_or(true)
    }

    /// Construct crate parameters.
    pub(crate) fn package_params(
        &self,
        crates: &'a Crates,
        repo: &'a RepoRef,
    ) -> Result<PackageParams<'a>> {
        let string = |field| self.string(crates, field);

        let strings = |field| {
            self.array(crates, field)
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str())
                .collect::<Vec<_>>()
        };

        Ok(PackageParams {
            name: self.name()?,
            repo: repo.repo(),
            version: string("version"),
            edition: string("edition"),
            rust_version: self.rust_version(crates),
            description: string("description"),
            license: string("license"),
            readme: string("readme"),
            repository: string("repository"),
            homepage: string("homepage"),
            documentation: string("documentation"),
            authors: strings("authors"),
            keywords: strings("keywords"),
            categories: strings("categories"),
        })
    }
}

/// Represents the `[package]` section of a manifest, mutably.
pub(crate) struct PackageMut<'a> {
    doc: TableMut<'a>,
    /// The directory of the manifest.
    dir: &'a RelativePath,
}

impl<'a> PackageMut<'a> {
    #[inline]
    pub(crate) fn new(doc: TableMut<'a>, dir: &'a RelativePath) -> Self {
        Self { doc, dir }
    }

    /// Borrow as a read-only [`Package`].
    #[inline]
    pub(crate) fn as_ref(&self) -> Package<'_> {
        Package::new(self.doc.as_ref(), self.dir)
    }

    insert_field!(insert_version, "version");
    insert_field!(insert_license, "license");
    insert_field!(insert_readme, "readme");
    insert_field!(insert_repository, "repository");
    insert_field!(insert_documentation, "documentation");

    insert_list!(insert_keywords, "keywords");
    insert_list!(insert_categories, "categories");
    insert_list!(insert_authors, "authors");

    /// Set `key` to an array of strings, replacing the contents of an
    /// existing array in place.
    fn insert_strings<I>(&mut self, key: &str, iter: I)
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let is_array = self
            .doc
            .as_ref()
            .get(key)
            .is_some_and(|value| value.as_array().is_some());

        let mut array = if is_array {
            match self
                .doc
                .get_mut(key)
                .and_then(|value| value.into_array_mut())
            {
                Some(array) => array,
                None => return,
            }
        } else {
            self.doc.insert_array(key)
        };

        array.clear();

        for value in iter {
            array.push_string(value.as_ref());
        }
    }

    /// Set version of the manifest.
    ///
    /// Returns `true` if the version string was modified.
    pub(crate) fn set_version(&mut self, version: &str) -> bool {
        if self.as_ref().version() == Some(version) {
            return false;
        }

        self.doc.insert_string("version", version);
        true
    }

    /// Sort package keys.
    pub(crate) fn sort_package_keys(&mut self) -> Result<()> {
        use crate::cli::check::cargo::CargoKey;

        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum SortKey<'a> {
            CargoKey(CargoKey),
            Other(&'a str),
        }

        fn sort_key(key: &str) -> SortKey<'_> {
            crate::cli::check::cargo::cargo_key(key)
                .map(SortKey::CargoKey)
                .unwrap_or(SortKey::Other(key))
        }

        let keys = self
            .doc
            .as_ref()
            .iter()
            .map(|(key, _)| key.to_owned())
            .collect::<Vec<_>>();

        let mut sorted = keys.clone();
        sorted.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));

        if keys == sorted {
            return Ok(());
        }

        // Take every entry out with its text, then put them back in order.
        let mut entries = Vec::with_capacity(sorted.len());

        for key in &sorted {
            let entry = self
                .doc
                .take_entry(key)
                .with_context(|| Message::CargoMissingPackageKey { key: key.clone() })?;
            entries.push((key, entry));
        }

        for (key, entry) in &entries {
            self.doc.insert_entry(key, entry).with_context(|| {
                Message::CargoInsertingPackageKey {
                    key: (*key).clone(),
                }
            })?;
        }

        Ok(())
    }

    /// Remove version.
    pub(crate) fn remove_version(&mut self) -> bool {
        self.doc.remove("version")
    }

    /// Remove homepage.
    pub(crate) fn remove_homepage(&mut self) -> bool {
        self.doc.remove("homepage")
    }

    /// Remove rust-version.
    pub(crate) fn remove_rust_version(&mut self) -> bool {
        self.doc.remove("rust-version")
    }

    /// Set rust-version of the manifest.
    pub(crate) fn set_rust_version(&mut self, version: &RustVersion) -> bool {
        set_rust_version(&mut self.doc, version)
    }
}

/// Set `rust-version` in a `[package]` or `[workspace.package]` table.
///
/// Returns `true` if it was modified.
pub(super) fn set_rust_version(table: &mut TableMut<'_>, version: &RustVersion) -> bool {
    let version = version.to_string();

    let current = table
        .as_ref()
        .get("rust-version")
        .and_then(|value| value.as_str());

    if current == Some(version.as_str()) {
        return false;
    }

    table.insert_string("rust-version", &version);
    true
}
