use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Names under `github` and `runner` which expressions read but aren't set, and
/// whether they have been told about.
///
/// Clones share the same names.
#[derive(Debug, Default, Clone)]
pub(crate) struct Unset {
    names: Arc<Mutex<BTreeMap<String, bool>>>,
}

impl Unset {
    fn names(&self) -> MutexGuard<'_, BTreeMap<String, bool>> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Get a copy which doesn't share its names with this one.
    pub(super) fn fork(&self) -> Self {
        Self {
            names: Arc::new(Mutex::new(self.names().clone())),
        }
    }

    /// Note that something which isn't set has been read.
    pub(super) fn read<I>(&self, key: I)
    where
        I: Iterator<Item: AsRef<str>>,
    {
        let mut name = String::new();

        for part in key {
            if !name.is_empty() {
                name.push('.');
            }

            name.push_str(part.as_ref());
        }

        // NB: The token is set whenever there is one, and is the default of an
        // input in many actions.
        if name == "github.token" {
            return;
        }

        if name.starts_with("github.") || name.starts_with("runner.") {
            self.names().entry(name).or_insert(false);
        }
    }

    /// Add the names in `other`.
    pub(crate) fn extend(&self, other: &Self) {
        let other = other.names().clone();
        let mut names = self.names();

        for name in other.into_keys() {
            names.entry(name).or_insert(false);
        }
    }

    /// Take the names which haven't been taken before.
    pub(crate) fn take_new(&self) -> Vec<String> {
        let mut names = self.names();
        let new = names.iter_mut().filter(|(_, told)| !**told);

        new.map(|(name, told)| {
            *told = true;
            name.clone()
        })
        .collect()
    }
}
