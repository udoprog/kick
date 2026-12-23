//! Values which are independent of the document they were read from.

use std::fmt;

use nondestructive::toml::{self, Any, ArrayMut, Datetime, Format, StringKind, TableMut, ValueMut};
use serde::{Serialize, Serializer};

use crate::error::{Context, Error, Message, Result};

/// A value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Datetime(Datetime),
    Array(Vec<Value>),
    Table(Table),
}

impl Value {
    pub(super) fn new(value: toml::Value<'_>) -> Result<Self> {
        Ok(match value.as_any() {
            Any::String(value) => Value::String(value.to_owned()),
            Any::Integer(value) => Value::Integer(value),
            Any::Float(value) => Value::Float(value),
            Any::Bool(value) => Value::Boolean(value),
            Any::Datetime(value) => Value::Datetime(value),
            Any::Array(array) => {
                Value::Array(array.into_iter().map(Value::new).collect::<Result<_>>()?)
            }
            Any::Table(table) => Value::Table(
                table
                    .into_iter()
                    .map(|(key, value)| Ok((key.to_owned(), Value::new(value)?)))
                    .collect::<Result<_>>()?,
            ),
            // NB: Every type which TOML has is covered above.
            _ => {
                return Err(Error::new(Message::Bug {
                    what: "a toml file has a value of an unknown type",
                }));
            }
        })
    }

    /// The name of the type of the value.
    pub(crate) fn type_str(&self) -> &'static str {
        match self {
            Value::String(..) => "string",
            Value::Integer(..) => "integer",
            Value::Float(..) => "float",
            Value::Boolean(..) => "boolean",
            Value::Datetime(..) => "datetime",
            Value::Array(..) => "array",
            Value::Table(..) => "table",
        }
    }

    /// Test if the value is a table.
    pub(crate) fn is_table(&self) -> bool {
        matches!(self, Value::Table(..))
    }

    /// Get the value as a table.
    pub(crate) fn as_table(&self) -> Option<&Table> {
        match self {
            Value::Table(table) => Some(table),
            _ => None,
        }
    }

    /// Get the value as an array.
    pub(crate) fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(array) => Some(array),
            _ => None,
        }
    }

    /// Get the value as a string.
    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(string) => Some(string),
            _ => None,
        }
    }

    /// Get the value as an integer.
    pub(crate) fn as_integer(&self) -> Option<i64> {
        match self {
            Value::Integer(integer) => Some(*integer),
            _ => None,
        }
    }

    /// Get the value as a boolean.
    #[cfg(test)]
    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Boolean(boolean) => Some(*boolean),
            _ => None,
        }
    }

    /// Test if the value is written as `[header]` or `[[header]]` sections,
    /// rather than on a line.
    fn is_section(&self) -> bool {
        match self {
            Value::Table(..) => true,
            Value::Array(array) => !array.is_empty() && array.iter().all(Value::is_table),
            _ => false,
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Value::String(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Value::Integer(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Value::Boolean(value)
    }
}

impl<T> From<Vec<T>> for Value
where
    Value: From<T>,
{
    fn from(values: Vec<T>) -> Self {
        Value::Array(values.into_iter().map(Value::from).collect())
    }
}

impl From<Table> for Value {
    fn from(value: Table) -> Self {
        Value::Table(value)
    }
}

/// Writes the value as it is written on a line.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut doc = toml::from_slice("").map_err(|_| fmt::Error)?;
        let mut root = doc.as_mut().into_table_mut().ok_or(fmt::Error)?;
        write_value(&mut root, "value", self);
        let root = root.into_ref();
        root.get("value").ok_or(fmt::Error)?.fmt(f)
    }
}

impl Serialize for Value {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Value::String(value) => serializer.serialize_str(value),
            Value::Integer(value) => serializer.serialize_i64(*value),
            Value::Float(value) => serializer.serialize_f64(*value),
            Value::Boolean(value) => serializer.serialize_bool(*value),
            Value::Datetime(value) => serializer.collect_str(value),
            Value::Array(value) => value.serialize(serializer),
            Value::Table(value) => value.serialize(serializer),
        }
    }
}

/// A table, which keeps the order of its keys.
#[derive(Default, Clone)]
pub(crate) struct Table {
    entries: Vec<(String, Value)>,
}

impl Table {
    /// Construct an empty table.
    pub(crate) const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Insert a value, replacing the one the key already has.
    pub(crate) fn insert(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        let key = key.into();
        let value = value.into();

        match self.get_mut(&key) {
            Some(existing) => *existing = value,
            None => self.entries.push((key, value)),
        }
    }

    /// Remove the value with the given key.
    pub(crate) fn remove(&mut self, key: &str) -> Option<Value> {
        let mut removed = self.entries.extract_if(.., |(k, _)| *k == key);
        removed.next().map(|(_, value)| value)
    }

    /// Get the value with the given key.
    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        self.iter().find_map(|(k, v)| (k == key).then_some(v))
    }

    /// Get the value with the given key mutably.
    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.iter_mut().find_map(|(k, v)| (k == key).then_some(v))
    }

    /// Test if the table contains the given key.
    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// The number of keys in the table.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Test if the table is empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterate over the keys of the table.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &str> {
        self.iter().map(|(key, _)| key)
    }

    /// Iterate over the values of the table.
    pub(crate) fn values(&self) -> impl Iterator<Item = &Value> {
        self.iter().map(|(_, value)| value)
    }

    /// Iterate over the entries of the table.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.entries.iter().map(|(key, value)| (&**key, value))
    }

    /// Iterate over the entries of the table mutably.
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&str, &mut Value)> {
        self.entries.iter_mut().map(|(key, value)| (&**key, value))
    }

    /// Merge with a table which takes precedence over this one, where arrays
    /// are extended and tables are merged.
    pub(crate) fn merge_with(&mut self, other: Self) {
        for (key, value) in other {
            match (self.get_mut(&key), value) {
                (Some(Value::Table(target)), Value::Table(source)) => target.merge_with(source),
                (Some(Value::Array(target)), Value::Array(source)) => target.extend(source),
                (Some(target), source) => *target = source,
                (None, source) => self.entries.push((key, source)),
            }
        }
    }

    /// Write the table as a TOML document.
    pub(crate) fn to_document(&self) -> Result<String> {
        let mut doc = toml::from_slice("").context(Message::SerializingToml)?;

        if let Some(mut root) = doc.as_mut().into_table_mut() {
            self.write(&mut root).context(Message::SerializingToml)?;
        }

        Ok(doc.pretty(&Format::new()).to_string())
    }

    fn write(&self, out: &mut TableMut<'_>) -> std::result::Result<(), toml::Error> {
        for (key, value) in self.iter().filter(|(_, value)| !value.is_section()) {
            write_value(out, key, value);
        }

        for (key, value) in self.iter() {
            match value {
                Value::Table(table) => {
                    // NB: A header is only needed for what is below it.
                    let is_implicit =
                        !table.is_empty() && table.values().all(|value| value.is_section());

                    let mut out = match is_implicit {
                        true => out.insert_implicit_table(key),
                        false => out.insert_table(key),
                    };

                    table.write(&mut out)?;
                }
                value @ Value::Array(tables) if value.is_section() => {
                    write_tables(out, key, tables)?;
                }
                _ => {}
            }
        }

        Ok(())
    }
}

/// Write an array of tables as `[[key]]` sections.
fn write_tables(
    out: &mut TableMut<'_>,
    key: &str,
    tables: &[Value],
) -> std::result::Result<(), toml::Error> {
    // NB: An array which is inserted is inline, so it has to be copied from a
    // document where it is not.
    let source = toml::from_slice("[[key]]\n")?;
    let source = source.as_ref();

    if let Some(entry) = source.as_table().and_then(|t| t.copy_entry("key")) {
        out.insert_entry(key, &entry)?;
    }

    let Some(mut array) = out.get_mut(key).and_then(ValueMut::into_array_mut) else {
        return Ok(());
    };

    for (index, table) in tables.iter().filter_map(Value::as_table).enumerate() {
        if index > 0 {
            table.write(&mut array.push_table())?;
        } else if let Some(mut out) = array.get_mut(0).and_then(ValueMut::into_table_mut) {
            table.write(&mut out)?;
        }
    }

    Ok(())
}

/// Write a value on a line.
fn write_value(out: &mut TableMut<'_>, key: &str, value: &Value) {
    match value {
        Value::String(value) => {
            out.insert_string(key, "");

            if let Some(mut out) = out.get_mut(key) {
                out.set_string_kind(value, string_kind(value));
            }
        }
        Value::Integer(value) => out.insert_i64(key, *value),
        Value::Float(value) => out.insert_f64(key, *value),
        Value::Boolean(value) => out.insert_bool(key, *value),
        Value::Datetime(value) => out.insert_datetime(key, *value),
        Value::Array(values) => write_array(&mut out.insert_array(key), values),
        Value::Table(table) => write_inline(&mut out.insert_inline_table(key), table),
    }
}

/// Write a table on a line, where everything in it is inline too.
fn write_inline(out: &mut TableMut<'_>, table: &Table) {
    for (key, value) in table.iter() {
        write_value(out, key, value);
    }
}

fn write_array(out: &mut ArrayMut<'_>, values: &[Value]) {
    for value in values {
        match value {
            Value::String(value) => {
                let index = out.len();
                out.push_string("");

                if let Some(mut out) = out.get_mut(index) {
                    out.set_string_kind(value, string_kind(value));
                }
            }
            Value::Integer(value) => out.push_i64(*value),
            Value::Float(value) => out.push_f64(*value),
            Value::Boolean(value) => out.push_bool(*value),
            Value::Datetime(value) => out.push_datetime(*value),
            Value::Array(values) => write_array(&mut out.push_array(), values),
            Value::Table(table) => write_inline(&mut out.push_inline_table(), table),
        }
    }
}

/// How to write a string so that as little as possible has to be escaped.
fn string_kind(string: &str) -> StringKind {
    match string {
        s if s.contains('\n') => StringKind::MultilineBasic,
        s if s.contains(['"', '\\']) => StringKind::Literal,
        _ => StringKind::Basic,
    }
}

/// The order of the keys does not matter.
impl PartialEq for Table {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}

#[cfg(test)]
impl std::ops::Index<&str> for Value {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        match self {
            Value::Table(table) => &table[key],
            value => panic!("missing key `{key}` in {value}"),
        }
    }
}

#[cfg(test)]
impl std::ops::Index<&str> for Table {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        match self.get(key) {
            Some(value) => value,
            None => panic!("missing key `{key}`"),
        }
    }
}

impl<const N: usize> From<[(&str, Value); N]> for Table {
    fn from(entries: [(&str, Value); N]) -> Self {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect()
    }
}

impl FromIterator<(String, Value)> for Table {
    fn from_iter<I>(iter: I) -> Self
    where
        I: IntoIterator<Item = (String, Value)>,
    {
        Self {
            entries: iter.into_iter().collect(),
        }
    }
}

impl IntoIterator for Table {
    type Item = (String, Value);
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl Serialize for Table {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_map(self.iter())
    }
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use crate::manifest::{Table, Value, parse_table};

    const SOURCE: &str = r#"
        string = "a\tb"
        literal = 'c:\d'
        both = "\"it's\""
        lines = "a\nb\n"
        integer = 0x10
        float = 1.5
        boolean = true
        date = 2026-12-14T01:02:03Z
        empty = []
        mixed = [1, "two", { three = 3, four = [4] }]
        dotted.key."with space" = 1

        [[badge]]
        id = "a"

        [badge.nested]
        a = 1

        [[badge]]
        id = "b"

        [[badge]]

        [repo."~/repo/kick".variables]
        branch = "main"

        [repo."~/repo/kick"]
        [[repo."~/repo/kick".version]]
        pattern = 'a\.b'

        [nothing]
    "#;

    #[test]
    fn values() {
        let table = parse_table(SOURCE).unwrap();

        assert_eq!(table["string"], Value::from("a\tb"));
        assert_eq!(table["literal"], Value::from("c:\\d"));
        assert_eq!(table["integer"], Value::from(16));
        assert_eq!(table["float"], Value::Float(1.5));
        assert_eq!(table["date"].to_string(), "2026-12-14T01:02:03Z");
        assert_eq!(table["empty"], Value::Array(Vec::new()));
        assert_eq!(table["dotted"]["key"]["with space"], Value::from(1));
        assert_eq!(table["badge"].as_array().unwrap().len(), 3);

        assert_eq!(
            table["repo"]["~/repo/kick"]["variables"]["branch"],
            Value::from("main")
        );

        assert_eq!(
            table["mixed"].to_string(),
            "[1, \"two\", { three = 3, four = [4] }]"
        );
    }

    #[test]
    fn documents_have_the_same_values() {
        let table = parse_table(SOURCE).unwrap();
        let document = table.to_document().unwrap();
        assert_eq!(parse_table(&document).unwrap(), table, "{document}");
    }

    #[test]
    fn documents_are_written_with_sections() {
        let table = parse_table(
            "a = { b = { c = 1 }, d = [{ e = 'x' }, { e = 'y\"' }] }\nf = [1]\ng = {}\n",
        )
        .unwrap();

        assert_eq!(
            table.to_document().unwrap(),
            "f = [1]\n\n[a.b]\nc = 1\n\n[[a.d]]\ne = \"x\"\n\n[[a.d]]\ne = 'y\"'\n\n[g]\n"
        );

        assert_eq!(Table::new().to_document().unwrap(), "");
    }

    #[test]
    fn merging_extends_arrays_and_tables() {
        let mut table = parse_table("a = [1]\nb = { c = 1, d = 1 }\ne = 1\n").unwrap();
        table.merge_with(parse_table("a = [2]\nb = { c = 2 }\ne = 'x'\nf = 1\n").unwrap());

        let expected = parse_table("a = [1, 2]\nb = { c = 2, d = 1 }\ne = 'x'\nf = 1\n").unwrap();
        assert_eq!(table, expected);
    }
}
