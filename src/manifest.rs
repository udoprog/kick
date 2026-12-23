//! Reading the `Kick.toml` files which configure kick.
//!
//! Files are read as [`nondestructive`] documents, so that one which has been
//! read can also be edited while keeping how it is written.
//!
//! The format of a file is set by its root `kick` key, see [`ManifestVersion`].

use std::fmt;
use std::str::FromStr;

use nondestructive::toml::Document;

use crate::error::{Context, Error, Message, Result};

pub(crate) use self::detect::{Detected, detect};
pub(crate) use self::handlebars::{Syntax, convert as convert_template};
pub(crate) use self::value::{Table, Value};

mod detect;
pub(crate) mod fix;
mod handlebars;
mod value;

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

/// Parse a TOML file, where an error shows the line it is on.
pub(crate) fn parse(source: &str) -> Result<Document> {
    nondestructive::toml::from_slice(source).map_err(|error| {
        let at = source.floor_char_boundary(error.span().start);
        let before = source.get(..at).unwrap_or(source);

        let lines = before.matches('\n').count();
        let start = before.rsplit('\n').next().unwrap_or(before);
        let text = source.lines().nth(lines).unwrap_or_default();

        Error::new(Message::ParsingManifest {
            line: lines.saturating_add(1),
            column: start.chars().count().saturating_add(1),
            text: text.to_owned(),
            detail: error.kind().to_string(),
        })
    })
}

/// Parse a TOML file into a table, which is independent of the document.
pub(crate) fn parse_table(source: &str) -> Result<Table> {
    settings(&parse(source)?)
}

/// All the keys in the root of a document.
pub(crate) fn settings(doc: &Document) -> Result<Table> {
    Ok(match Value::new(doc.as_ref())? {
        Value::Table(table) => table,
        _ => Table::new(),
    })
}

/// The settings in the root of a configuration file, without its version.
pub(crate) fn root(doc: &Document) -> Result<Table> {
    let mut table = settings(doc)?;
    table.remove(VERSION_KEY);
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::{ManifestVersion, parse, root};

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
        assert_eq!(root(&doc).unwrap().keys().collect::<Vec<_>>(), ["license"]);
    }

    #[test]
    fn errors_show_the_line() {
        let error = parse("a = 1\nb = = 2\n").unwrap_err().to_string();
        assert!(error.contains("line 2, column 5"), "{error}");
        assert!(error.contains("2 | b = = 2"), "{error}");
        assert!(error.contains("expected a value"), "{error}");
    }
}
