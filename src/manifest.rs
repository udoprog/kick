//! Reading the `Kick.toml` files which configure kick.
//!
//! Files are read as [`nondestructive`] documents, so that one which has been
//! read can also be edited while keeping how it is written.
//!
//! The format of a file is set by its root `kick` key, see [`ManifestVersion`].

use std::fmt;
use std::str::FromStr;

use nondestructive::toml::{Any, Datetime, Document};

use crate::error::{Context, Error, Message, Result};

pub(crate) use self::handlebars::{Syntax, convert as convert_template};

pub(crate) mod fix;
mod handlebars;

/// The root key which holds the version of a file.
pub(crate) const VERSION_KEY: &str = "kick";

/// The version of the format of a configuration file, which decides how it is
/// read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ManifestVersion {
    major: u32,
    minor: u32,
}

impl ManifestVersion {
    /// The version of a file which does not have one, where templates use the
    /// handlebars syntax.
    pub(crate) const UNVERSIONED: Self = Self::new(0, 0);

    /// The first version where templates use the minijinja syntax, and which
    /// has conditions.
    pub(crate) const MINIJINJA: Self = Self::new(1, 0);

    /// The latest version, which is what new files are written with.
    pub(crate) const LATEST: Self = Self::new(1, 0);

    const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    /// The major version.
    pub(crate) fn major(self) -> u32 {
        self.major
    }

    /// Test if there is a later version which the file can be updated to.
    pub(crate) fn is_outdated(self) -> bool {
        self < Self::LATEST
    }

    /// The version the given document says that it uses.
    pub(crate) fn of(doc: &Document) -> Result<Self> {
        let Some(value) = doc.as_ref().as_table().and_then(|t| t.get(VERSION_KEY)) else {
            return Ok(Self::UNVERSIONED);
        };

        let Some(string) = value.as_str() else {
            return Err(Error::new(Message::ManifestVersionNotString {
                value: value.to_string(),
                latest: Self::LATEST,
            }));
        };

        let version = string
            .parse::<Self>()
            .with_context(|| Message::ManifestInvalidVersion {
                version: string.to_owned(),
            })?;

        // NB: A minor version only adds settings, and the ones which are not
        // supported are warned about when they are used.
        if version.major != Self::LATEST.major {
            return Err(Error::new(Message::ManifestUnsupportedVersion {
                version,
                latest: Self::LATEST,
            }));
        }

        Ok(version)
    }
}

impl Default for ManifestVersion {
    fn default() -> Self {
        Self::UNVERSIONED
    }
}

impl fmt::Display for ManifestVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl FromStr for ManifestVersion {
    type Err = Error;

    /// Parse a version in `<major>.<minor>` format.
    fn from_str(value: &str) -> Result<Self> {
        let Some((major, minor)) = value.split_once('.') else {
            return Err(Message::MissingVersionDot.into());
        };

        if minor.contains('.') {
            return Err(Message::ExpectedMajorMinor.into());
        }

        let major = major.parse::<u32>().context(Message::InvalidMajorVersion)?;
        let minor = minor.parse::<u32>().context(Message::InvalidMinorVersion)?;
        Ok(Self { major, minor })
    }
}

/// Parse a configuration file.
pub(crate) fn parse(source: &str) -> Result<Document> {
    nondestructive::toml::from_slice(source).map_err(|error| {
        let at = error.span().start.min(source.len());
        let at = (0..=at).rev().find(|&i| source.is_char_boundary(i));
        let before = &source[..at.unwrap_or_default()];

        let start = before.rfind('\n').map_or(0, |i| i + 1);
        let text = source[start..].lines().next().unwrap_or_default();

        Error::new(Message::ParsingManifest {
            line: before.matches('\n').count() + 1,
            column: before[start..].chars().count() + 1,
            text: text.to_owned(),
            detail: error.kind().to_string(),
        })
    })
}

/// Parse a configuration file into a table of owned values.
pub(crate) fn parse_table(source: &str) -> Result<toml::Table> {
    Ok(settings(&parse(source)?).to_toml())
}

/// All the keys in the root of a document.
pub(crate) fn settings(doc: &Document) -> Table<'_> {
    match Value::new(doc.as_ref()) {
        Value::Table(table) => table,
        _ => Table::default(),
    }
}

/// The settings in the root of a configuration file, without its version.
pub(crate) fn root(doc: &Document) -> Table<'_> {
    let mut table = settings(doc);
    table.remove(VERSION_KEY);
    table
}

/// A value in a document.
#[derive(Debug, Clone)]
pub(crate) enum Value<'a> {
    String(&'a str),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Datetime(Datetime),
    Array(Vec<Value<'a>>),
    Table(Table<'a>),
}

impl<'a> Value<'a> {
    fn new(value: nondestructive::toml::Value<'a>) -> Self {
        match value.as_any() {
            Any::String(value) => Value::String(value),
            Any::Integer(value) => Value::Integer(value),
            Any::Float(value) => Value::Float(value),
            Any::Bool(value) => Value::Boolean(value),
            Any::Datetime(value) => Value::Datetime(value),
            Any::Array(array) => Value::Array(array.into_iter().map(Value::new).collect()),
            Any::Table(table) => Value::Table(Table {
                entries: table
                    .into_iter()
                    .map(|(key, value)| (key, Value::new(value)))
                    .collect(),
            }),
            // NB: Every type which TOML has is covered above.
            other => unreachable!("unsupported value: {other:?}"),
        }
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
    pub(crate) fn as_table(&self) -> Option<&Table<'a>> {
        match self {
            Value::Table(table) => Some(table),
            _ => None,
        }
    }

    /// Convert into an owned value which is independent of the document, for
    /// settings which are passed on as they are, such as variables.
    pub(crate) fn to_toml(&self) -> toml::Value {
        match self {
            Value::String(value) => toml::Value::String((*value).to_owned()),
            Value::Integer(value) => toml::Value::Integer(*value),
            Value::Float(value) => toml::Value::Float(*value),
            Value::Boolean(value) => toml::Value::Boolean(*value),
            Value::Datetime(value) => {
                let value = value.to_string();

                match value.parse() {
                    Ok(value) => toml::Value::Datetime(value),
                    Err(..) => toml::Value::String(value),
                }
            }
            Value::Array(array) => toml::Value::Array(array.iter().map(Value::to_toml).collect()),
            Value::Table(table) => toml::Value::Table(table.to_toml()),
        }
    }
}

/// A table in a document, which settings are removed from as they are read so
/// that the ones which are left over can be reported.
#[derive(Default, Clone)]
pub(crate) struct Table<'a> {
    entries: Vec<(&'a str, Value<'a>)>,
}

impl<'a> Table<'a> {
    /// Remove the value with the given key.
    pub(crate) fn remove(&mut self, key: &str) -> Option<Value<'a>> {
        let index = self.entries.iter().position(|(k, _)| *k == key)?;
        Some(self.entries.remove(index).1)
    }

    /// Test if the table contains the given key.
    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.keys().any(|k| k == key)
    }

    /// Test if the table is empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterate over the keys of the table.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &'a str> {
        self.entries.iter().map(|(key, _)| *key)
    }

    /// Iterate over the entries of the table.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'a str, &Value<'a>)> {
        self.entries.iter().map(|(key, value)| (*key, value))
    }

    /// Convert into an owned table, see [`Value::to_toml`].
    pub(crate) fn to_toml(&self) -> toml::Table {
        self.iter()
            .map(|(key, value)| (key.to_owned(), value.to_toml()))
            .collect()
    }
}

impl<'a, const N: usize> From<[(&'a str, Value<'a>); N]> for Table<'a> {
    fn from(entries: [(&'a str, Value<'a>); N]) -> Self {
        Self {
            entries: entries.into(),
        }
    }
}

impl<'a> IntoIterator for Table<'a> {
    type Item = (&'a str, Value<'a>);
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl fmt::Debug for Table<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{ManifestVersion, parse, parse_table, root};

    #[test]
    fn versions() {
        let of = |source: &str| ManifestVersion::of(&parse(source).unwrap());

        let unversioned = of("license = \"MIT\"").unwrap();
        assert_eq!(unversioned, ManifestVersion::UNVERSIONED);
        assert!(unversioned.is_outdated());

        let latest = of(&format!("kick = \"{}\"", ManifestVersion::LATEST)).unwrap();
        assert_eq!(latest, ManifestVersion::LATEST);
        assert!(!latest.is_outdated());

        let newer = of("kick = \"1.10\"").unwrap();
        assert!(newer > of("kick = \"1.9\"").unwrap());
        assert!(newer >= ManifestVersion::MINIJINJA);
        assert!(!newer.is_outdated());

        for (source, expected) in [
            ("kick = 1.0", "`kick = \"1.0\"`"),
            ("kick = \"1\"", "<major>.<minor>"),
            ("kick = \"1.0.0\"", "<major>.<minor>"),
            ("kick = \"2.0\"", "supports 1.0"),
            ("kick = \"0.4\"", "supports 1.0"),
        ] {
            let error = of(source).unwrap_err().to_string();
            assert!(error.contains(expected), "{source}: {error}");
        }
    }

    #[test]
    fn root_does_not_include_the_version() {
        let doc = parse("kick = \"1.0\"\nlicense = \"MIT\"\n").unwrap();
        assert_eq!(root(&doc).keys().collect::<Vec<_>>(), ["license"]);
    }

    #[test]
    fn values_are_the_same_as_toml() {
        let source = r#"
            kick = "1.0"
            string = "a\tb"
            literal = 'c:\d'
            integer = 0x10
            float = 1.5
            boolean = true
            date = 2026-12-14T01:02:03Z
            array = [1, "two", { three = 3 }]
            dotted.key."with space" = 1

            [[badge]]
            id = "a"

            [[badge]]
            id = "b"

            [repo."~/repo/kick".variables]
            branch = "main"
        "#;

        assert_eq!(
            parse_table(source).unwrap(),
            toml::from_str::<toml::Table>(source).unwrap()
        );
    }

    #[test]
    fn errors_show_the_line() {
        let error = parse("a = 1\nb = = 2\n").unwrap_err().to_string();
        assert!(error.contains("line 2, column 5"), "{error}");
        assert!(error.contains("2 | b = = 2"), "{error}");
        assert!(error.contains("expected a value"), "{error}");
    }
}
