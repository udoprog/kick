use nondestructive::toml::{Array, Table, TableMut, Value};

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
}

impl<'a> Package<'a> {
    #[inline]
    pub(crate) fn new(doc: Table<'a>) -> Self {
        Self { doc }
    }

    /// The `[package]` table.
    #[inline]
    pub(crate) fn table(&self) -> Table<'a> {
        self.doc
    }

    /// Get a string field.
    #[inline]
    fn string(&self, field: &str) -> Option<&'a str> {
        self.table().get(field)?.as_str()
    }

    /// Get an array field.
    #[inline]
    fn array(&self, field: &str) -> Option<Array<'a>> {
        self.table().get(field)?.as_array()
    }

    /// Get authors.
    #[inline]
    pub(crate) fn authors(&self) -> Option<Array<'a>> {
        self.array("authors")
    }

    /// Get categories.
    #[inline]
    pub(crate) fn categories(&self) -> Option<Array<'a>> {
        self.array("categories")
    }

    /// Get keywords.
    #[inline]
    pub(crate) fn keywords(&self) -> Option<Array<'a>> {
        self.array("keywords")
    }

    /// Get description.
    #[inline]
    pub(crate) fn description(&self) -> Option<&'a str> {
        self.string("description")
    }

    /// Test if package should or should not be published.
    #[inline]
    pub(crate) fn is_publish(&self) -> bool {
        self.bool("publish").unwrap_or(true)
    }

    /// Get a boolean field.
    #[inline]
    fn bool(&self, field: &str) -> Option<bool> {
        self.table().get(field)?.as_bool()
    }

    /// Get the version field.
    #[inline]
    pub(crate) fn version(&self) -> Option<&'a str> {
        self.string("version")
    }

    /// Get the license field.
    #[inline]
    pub(crate) fn license(&self) -> Option<&'a str> {
        self.string("license")
    }

    /// Get the readme field.
    #[inline]
    pub(crate) fn readme(&self) -> Option<&'a str> {
        self.string("readme")
    }

    /// Get the repository field.
    #[inline]
    pub(crate) fn repository(&self) -> Option<&'a str> {
        self.string("repository")
    }

    /// Get the homepage field.
    #[inline]
    pub(crate) fn homepage(&self) -> Option<&'a str> {
        self.string("homepage")
    }

    /// Get the documentation field.
    #[inline]
    pub(crate) fn documentation(&self) -> Option<&'a str> {
        self.string("documentation")
    }

    /// Get the name of the package.
    #[inline]
    pub(crate) fn name(&self) -> Result<&'a str> {
        self.string("name")
            .ok_or_else(|| Error::from(Message::CargoMissingPackageName))
    }

    /// The `edition` field, unless it is inherited from the workspace.
    #[inline]
    pub(crate) fn edition(&self) -> Option<&'a str> {
        self.string("edition")
    }

    /// Whether the `edition` is inherited from the workspace, as with
    /// `edition.workspace = true`.
    #[inline]
    pub(crate) fn inherits_edition(&self) -> bool {
        self.table()
            .get("edition")
            .and_then(|value| value.as_table())
            .and_then(|table| table.get("workspace"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    /// Rust version.
    #[inline]
    pub(crate) fn rust_version(&self) -> Option<RustVersion> {
        RustVersion::parse(self.string("rust-version")?)
    }

    /// Test if package is an autobin enabled.
    #[inline]
    pub(crate) fn is_autobin(&self) -> bool {
        self.bool("autobin").unwrap_or(true)
    }

    /// Get a field, or the value in `[workspace.package]` if it is inherited
    /// as with `version.workspace = true`.
    fn resolve(&self, crates: &'a Crates, field: &str) -> Option<Value<'a>> {
        let value = self.table().get(field)?;

        let inherited = value
            .as_table()
            .and_then(|table| table.get("workspace")?.as_bool())
            .unwrap_or(false);

        if inherited {
            return crates.workspaces().find_map(|(_, w)| w.package(field));
        }

        Some(value)
    }

    /// Construct crate parameters.
    pub(crate) fn package_params(
        &self,
        crates: &'a Crates,
        repo: &'a RepoRef,
    ) -> Result<PackageParams<'a>> {
        let string = |field| self.resolve(crates, field)?.as_str();

        let strings = |field| {
            self.resolve(crates, field)
                .and_then(|value| value.as_array())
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
            rust_version: string("rust-version").and_then(RustVersion::parse),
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
}

impl<'a> PackageMut<'a> {
    #[inline]
    pub(crate) fn new(doc: TableMut<'a>) -> Self {
        Self { doc }
    }

    /// Borrow as a read-only [`Package`].
    #[inline]
    pub(crate) fn as_ref(&self) -> Package<'_> {
        Package::new(self.doc.as_ref())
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
        let version = version.to_string();

        if self.as_ref().string("rust-version") == Some(version.as_str()) {
            return false;
        }

        self.doc.insert_string("rust-version", &version);
        true
    }
}
