use std::fmt::{self, Arguments};

use musli::{Decode, Encode};
use nondestructive::yaml;

use crate::keys::Keys;

/// A collection of document edits.
#[derive(Clone, Default, Encode, Decode)]
pub(crate) struct Edits {
    changes: Vec<Change>,
}

/// A scoped view of [`Edits`] that attributes every recorded edit to a kick
/// check feature.
pub(crate) struct FeatureEdits<'a> {
    edits: &'a mut Edits,
    feature: &'static str,
}

impl FeatureEdits<'_> {
    /// Insert the given key into a mapping identified by `at`.
    pub(crate) fn insert(
        &mut self,
        at: yaml::Id,
        reason: impl fmt::Display,
        key: String,
        value: Value,
    ) {
        self.edits
            .insert_with_feature(at, reason, key, value, Some(self.feature));
    }

    /// Insert the given key into a mapping identified by `at`, before `before`
    /// if that key is present in the mapping.
    pub(crate) fn insert_before(
        &mut self,
        at: yaml::Id,
        before: String,
        reason: impl fmt::Display,
        key: String,
        value: Value,
    ) {
        self.edits
            .insert_before_with_feature(at, before, reason, key, value, Some(self.feature));
    }

    /// Set the given value at a value identified by `at`.
    pub(crate) fn set(&mut self, at: yaml::Id, reason: impl fmt::Display, value: impl Into<Value>) {
        self.edits
            .set_with_feature(at, reason, value, Some(self.feature));
    }

    /// Remove the specified key in mapping `mapping`.
    pub(crate) fn remove_key(&mut self, mapping: yaml::Id, reason: impl fmt::Display, key: String) {
        self.edits
            .remove_key_with_feature(mapping, reason, key, Some(self.feature));
    }

    /// Push the given value onto a sequence identified by `at`.
    pub(crate) fn push(
        &mut self,
        at: yaml::Id,
        reason: impl fmt::Display,
        value: impl Into<Value>,
    ) {
        self.edits
            .push_with_feature(at, reason, value, Some(self.feature));
    }

    /// Remove the item identified by `item` from `sequence`.
    pub(crate) fn remove_item(
        &mut self,
        sequence: yaml::Id,
        item: yaml::Id,
        reason: impl fmt::Display,
    ) {
        self.edits
            .remove_item_with_feature(sequence, item, reason, Some(self.feature));
    }

    /// Add an edit using a dynamic mapping.
    pub(crate) fn edit_mapping(
        &mut self,
        keys: &mut Keys,
        mapping: yaml::Mapping<'_>,
        items: impl IntoIterator<Item = (String, Value)>,
    ) {
        self.edits
            .edit_mapping_with_feature(keys, mapping, items, Some(self.feature));
    }
}

impl Edits {
    /// Return a scoped editor that tags all edits with `feature`.
    pub(crate) fn for_feature(&mut self, feature: &'static str) -> FeatureEdits<'_> {
        FeatureEdits {
            edits: self,
            feature,
        }
    }

    /// Insert the given key into a mapping identified by `at`.
    pub(crate) fn insert(
        &mut self,
        at: yaml::Id,
        reason: impl fmt::Display,
        key: String,
        value: Value,
    ) {
        self.insert_with_feature(at, reason, key, value, None);
    }

    fn insert_with_feature(
        &mut self,
        at: yaml::Id,
        reason: impl fmt::Display,
        key: String,
        value: Value,
        feature: Option<&'static str>,
    ) {
        self.changes.push(Change::Insert {
            reason: reason.to_string(),
            key,
            value,
            at,
            feature: feature.map(str::to_owned),
        });
    }

    /// Insert the given key into a mapping identified by `at`, before `before`
    /// if that key is present in the mapping.
    #[allow(dead_code)]
    pub(crate) fn insert_before(
        &mut self,
        at: yaml::Id,
        before: String,
        reason: impl fmt::Display,
        key: String,
        value: Value,
    ) {
        self.insert_before_with_feature(at, before, reason, key, value, None);
    }

    fn insert_before_with_feature(
        &mut self,
        at: yaml::Id,
        before: String,
        reason: impl fmt::Display,
        key: String,
        value: Value,
        feature: Option<&'static str>,
    ) {
        self.changes.push(Change::InsertBefore {
            reason: reason.to_string(),
            before,
            key,
            value,
            at,
            feature: feature.map(str::to_owned),
        });
    }

    /// Set the given value at a value identified by `at`.
    pub(crate) fn set(&mut self, at: yaml::Id, reason: impl fmt::Display, value: impl Into<Value>) {
        self.set_with_feature(at, reason, value, None);
    }

    fn set_with_feature(
        &mut self,
        at: yaml::Id,
        reason: impl fmt::Display,
        value: impl Into<Value>,
        feature: Option<&'static str>,
    ) {
        self.changes.push(Change::Set {
            reason: reason.to_string(),
            value: value.into(),
            at,
            feature: feature.map(str::to_owned),
        });
    }

    /// Remove the specified key in mapping `mapping`.
    pub(crate) fn remove_key(&mut self, mapping: yaml::Id, reason: impl fmt::Display, key: String) {
        self.remove_key_with_feature(mapping, reason, key, None);
    }

    fn remove_key_with_feature(
        &mut self,
        mapping: yaml::Id,
        reason: impl fmt::Display,
        key: String,
        feature: Option<&'static str>,
    ) {
        self.changes.push(Change::RemoveKey {
            reason: reason.to_string(),
            key,
            mapping,
            feature: feature.map(str::to_owned),
        });
    }

    /// Push the given value onto a sequence identified by `at`.
    pub(crate) fn push(
        &mut self,
        at: yaml::Id,
        reason: impl fmt::Display,
        value: impl Into<Value>,
    ) {
        self.push_with_feature(at, reason, value, None);
    }

    fn push_with_feature(
        &mut self,
        at: yaml::Id,
        reason: impl fmt::Display,
        value: impl Into<Value>,
        feature: Option<&'static str>,
    ) {
        self.changes.push(Change::Push {
            reason: reason.to_string(),
            value: value.into(),
            at,
            feature: feature.map(str::to_owned),
        });
    }

    /// Remove the item identified by `item` from `sequence`.
    pub(crate) fn remove_item(
        &mut self,
        sequence: yaml::Id,
        item: yaml::Id,
        reason: impl fmt::Display,
    ) {
        self.remove_item_with_feature(sequence, item, reason, None);
    }

    fn remove_item_with_feature(
        &mut self,
        sequence: yaml::Id,
        item: yaml::Id,
        reason: impl fmt::Display,
        feature: Option<&'static str>,
    ) {
        self.changes.push(Change::RemoveItem {
            sequence,
            item,
            reason: reason.to_string(),
            feature: feature.map(str::to_owned),
        });
    }

    /// Get an iterator over changes.
    pub(crate) fn changes(&self) -> impl Iterator<Item = &'_ Change> {
        self.changes.iter()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Add an edit using a dynamic value.
    fn edit_with_feature(
        &mut self,
        keys: &mut Keys,
        actual: yaml::Value<'_>,
        value: Value,
        feature: Option<&'static str>,
    ) {
        match value {
            Value::String(string) => {
                if actual.as_str().is_none_or(|actual| actual != string) {
                    self.set_with_feature(
                        actual.id(),
                        format_args!("{keys}: expected string `{string}`"),
                        string.as_str(),
                        feature,
                    );
                }
            }
            Value::Array(array) => {
                let Some(actual) = actual.as_sequence() else {
                    self.set_with_feature(
                        actual.id(),
                        format_args!("{keys}: expected array"),
                        array,
                        feature,
                    );
                    return;
                };

                self.edit_sequence_with_feature(keys, actual, array, feature);
            }
            Value::Mapping(mapping) => {
                let Some(actual) = actual.as_mapping() else {
                    self.set_with_feature(
                        actual.id(),
                        format_args!("{keys}: expected mapping"),
                        mapping,
                        feature,
                    );
                    return;
                };

                self.edit_mapping_with_feature(keys, actual, mapping, feature);
            }
        }
    }

    /// Add an edit using a dynamic mapping.
    fn edit_mapping_with_feature(
        &mut self,
        keys: &mut Keys,
        mapping: yaml::Mapping<'_>,
        items: impl IntoIterator<Item = (String, Value)>,
        feature: Option<&'static str>,
    ) {
        for (key, value) in items {
            keys.field(&key);

            let Some(actual) = mapping.get(&key) else {
                self.insert_with_feature(
                    mapping.id(),
                    format_args!("{keys}: expected mapping"),
                    key,
                    value,
                    feature,
                );

                continue;
            };

            self.edit_with_feature(keys, actual, value, feature);
            keys.pop();
        }
    }

    /// Add an edit using a dynamic sequence.
    fn edit_sequence_with_feature<I>(
        &mut self,
        keys: &mut Keys,
        sequence: yaml::Sequence<'_>,
        array: I,
        feature: Option<&'static str>,
    ) where
        I: IntoIterator<Item = Value>,
        I::IntoIter: ExactSizeIterator,
    {
        let array = array.into_iter();

        if array.len() != sequence.len() {
            self.set_with_feature(
                sequence.id(),
                format_args!("{keys}: expected array of length {}", array.len()),
                array.into_iter().collect::<Vec<_>>(),
                feature,
            );

            return;
        }

        for ((index, value), actual) in array.into_iter().enumerate().zip(sequence) {
            keys.index(index);
            self.edit_with_feature(keys, actual, value, feature);
            keys.pop();
        }
    }
}

/// A stored document change.
#[derive(Clone, Encode, Decode)]
pub(crate) enum Change {
    /// Insert an entry into a map.
    Insert {
        at: yaml::Id,
        reason: String,
        key: String,
        value: Value,
        #[musli(default)]
        feature: Option<String>,
    },
    /// Insert an entry into a map before an existing key if present.
    InsertBefore {
        at: yaml::Id,
        before: String,
        reason: String,
        key: String,
        value: Value,
        #[musli(default)]
        feature: Option<String>,
    },
    /// Oudated version of an action.
    Set {
        at: yaml::Id,
        reason: String,
        value: Value,
        #[musli(default)]
        feature: Option<String>,
    },
    /// Change to remove a key.
    RemoveKey {
        mapping: yaml::Id,
        reason: String,
        key: String,
        #[musli(default)]
        feature: Option<String>,
    },
    /// Push a value onto a sequence.
    Push {
        at: yaml::Id,
        reason: String,
        value: Value,
        #[musli(default)]
        feature: Option<String>,
    },
    /// Remove an item from a sequence.
    RemoveItem {
        sequence: yaml::Id,
        item: yaml::Id,
        reason: String,
        #[musli(default)]
        feature: Option<String>,
    },
}

impl Change {
    pub(crate) fn reason(&self) -> &str {
        match self {
            Change::Insert { reason, .. }
            | Change::InsertBefore { reason, .. }
            | Change::Set { reason, .. }
            | Change::RemoveKey { reason, .. }
            | Change::Push { reason, .. }
            | Change::RemoveItem { reason, .. } => reason,
        }
    }

    pub(crate) fn feature(&self) -> Option<&str> {
        match self {
            Change::Insert { feature, .. }
            | Change::InsertBefore { feature, .. }
            | Change::Set { feature, .. }
            | Change::RemoveKey { feature, .. }
            | Change::Push { feature, .. }
            | Change::RemoveItem { feature, .. } => feature.as_deref(),
        }
    }
}

#[derive(Clone, Encode, Decode)]
pub(crate) enum Value {
    String(String),
    Array(Vec<Value>),
    Mapping(Vec<(String, Value)>),
}

impl Value {
    pub(crate) fn replace(&self, doc: &mut yaml::Document, at: yaml::Id) {
        match self {
            Value::String(value) => {
                doc.value_mut(at).set_string(value);
            }
            Value::Array(array) => {
                let mut sequence = doc.value_mut(at).make_sequence();
                sequence.clear();

                let mut ids = Vec::with_capacity(array.len());

                for _ in array {
                    ids.push(sequence.push(yaml::Separator::Auto).as_ref().id());
                }

                for (value, id) in array.iter().zip(ids) {
                    value.replace(doc, id);
                }
            }
            Value::Mapping(mapping) => {
                let mut map = doc.value_mut(at).make_mapping();

                let mut ids = Vec::with_capacity(mapping.len());

                for (key, value) in mapping {
                    let id = map.insert(key.clone(), yaml::Separator::Auto).as_ref().id();
                    ids.push((value, id));
                }

                for (value, id) in ids {
                    value.replace(doc, id);
                }
            }
        }
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Value::String(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::String(value.to_owned())
    }
}

impl From<Arguments<'_>> for Value {
    fn from(value: Arguments<'_>) -> Self {
        Value::String(value.to_string())
    }
}

impl From<Vec<Value>> for Value {
    fn from(value: Vec<Value>) -> Self {
        Value::Array(value)
    }
}

impl From<Vec<(String, Value)>> for Value {
    fn from(value: Vec<(String, Value)>) -> Self {
        Value::Mapping(value)
    }
}
