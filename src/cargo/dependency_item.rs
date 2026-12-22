use nondestructive::toml::Value;

/// A single declared dependency.
#[derive(Clone, Copy)]
pub(crate) struct DependencyItem<'a> {
    value: Value<'a>,
}

impl<'a> DependencyItem<'a> {
    pub(crate) fn new(value: Value<'a>) -> Self {
        Self { value }
    }

    /// Get a key of the dependency when it is a table.
    fn get(&self, key: &str) -> Option<Value<'a>> {
        self.value.as_table()?.get(key)
    }

    /// Get the package of the dependency.
    pub(crate) fn package(&self) -> Option<&'a str> {
        self.get("package")?.as_str()
    }

    /// Get the version requirement of the dependency, which is either the
    /// dependency itself if it is a string or its `version` key.
    pub(crate) fn version(&self) -> Option<&'a str> {
        if let Some(version) = self.value.as_str() {
            return Some(version);
        }

        self.get("version")?.as_str()
    }

    /// The non-registry source of the dependency, `path` or `git`, if any.
    pub(crate) fn source(&self) -> Option<&'static str> {
        ["path", "git"]
            .into_iter()
            .find(|key| self.get(key).is_some())
    }

    /// The registry of the dependency, by name or index, if it isn't crates.io.
    pub(crate) fn registry(&self) -> Option<&'a str> {
        ["registry", "registry-index"]
            .into_iter()
            .find_map(|key| self.get(key)?.as_str())
            .filter(|registry| *registry != "crates-io")
    }

    /// The string-valued source keys of the dependency (`path`, `git`,
    /// `branch`, `tag`, `rev` and `registry`) in that order, with their values.
    pub(crate) fn source_details(&self) -> Vec<(&'static str, &'a str)> {
        ["path", "git", "branch", "tag", "rev", "registry"]
            .into_iter()
            .filter_map(|key| Some((key, self.get(key)?.as_str()?)))
            .collect()
    }

    /// The `path` of a path dependency.
    pub(crate) fn path(&self) -> Option<&'a str> {
        self.get("path")?.as_str()
    }

    /// Test if dependency is a workspace dependency.
    pub(crate) fn is_workspace(&self) -> Option<bool> {
        self.get("workspace")?.as_bool()
    }
}
