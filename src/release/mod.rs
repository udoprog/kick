use self::parser::Vars;
#[macro_use]
mod parser;

use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;

use chrono::{Datelike, Utc};
use clap::Parser;
use serde::Serialize;

use crate::ctxt::Ctxt;
use crate::env::Env;
use crate::error::{Context, Error, Message, Result};
use crate::model::Repo;

/// The base year. Cannot perform releases prior to this year.
const BASE_YEAR: u32 = 2000;
const LAST_YEAR: u32 = 2255;

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct ReleaseOpts {
    /// Define a version.
    ///
    /// Note that can also be defined through the KICK_VERSION environment
    /// variable. If a switch is specified at the same time the switch takes
    /// priority.
    ///
    /// This primarily supports plain versions, dates, or tags, such as 1.2.3,
    /// 2021-01-01, or nightly1 and will be coerced as appropriate into a target
    /// version specification depending in which type of package is being built.
    ///
    /// This also supports simple expressions such as $VALUE || %date which
    /// are evaluated left-to-right and picks the first non-empty version
    /// defined.
    ///
    /// A version can be prefixed with a name, like the `<crate>-<version>` tags
    /// made by `kick version --commit`. So `trug-0.1.4` is the version 0.1.4
    /// named `trug`, and is used as 0.1.4.
    ///
    /// For a full specification of the supported format, see the wobbly version
    /// specification:
    /// https://udoprog.github.io/kick/#/manual/reference/wobbly-versions
    #[clap(long)]
    version: Option<String>,
    /// Append additional components to the version.
    ///
    /// For example, if we start with a version like 1.2.3-beta1, appending fc39
    /// would result in 1.2.3-beta1.fc39.
    ///
    /// A component can only contain ascii letters and digits.
    ///
    /// Empty components will be ignored and invalid components will cause an
    /// error.
    #[clap(long)]
    append: Vec<String>,
    /// Define a custom variable in key=value form. Custom variables can be used
    /// in a version specification as the key specified. See --version for more
    /// information.
    #[clap(long)]
    define: Vec<String>,
    /// Never include a release prefix. Even if one is part of the input, it
    /// will be stripped.
    ///
    /// So for example a channel of v1.0.0 will become 1.0.0 with this option
    /// enabled.
    #[clap(long)]
    no_prefix: bool,
    /// Always ensure that the full version is included in the release string.
    ///
    /// This will pad any version seen with zeros. So 1.0 will become 1.0.0.
    #[clap(long)]
    full_version: bool,
}

impl ReleaseOpts {
    /// Release options which only define a version, which is used instead of
    /// `KICK_VERSION` if specified.
    pub(crate) fn with_version(version: Option<String>) -> Self {
        Self {
            version,
            ..Self::default()
        }
    }

    /// Construct a release from provided arguments.
    pub(crate) fn version<'a>(&'a self, cx: &Ctxt<'a>, repo: &'a Repo) -> Result<Version<'a>> {
        let today = Date::today()?;

        if let Some(version) = self.try_env_argument(cx.env, today)? {
            return Ok(version);
        };

        let Some(version) = self.try_project(cx, repo, today)? else {
            return Err(Error::from(Message::ReleaseMissingVersion));
        };

        Ok(version)
    }

    /// Try to construct a kick version from `--version` or `KICK_VERSION`.
    pub(crate) fn try_env_argument<'a>(
        &'a self,
        env: &'a Env,
        today: Date,
    ) -> Result<Option<Version<'a>>> {
        let mut version = self.version.as_deref().filter(|c| !c.is_empty());

        if version.is_none() {
            version = env.kick_version.as_deref();
        }

        let span = tracing::info_span! {
            "release",
            GITHUB_EVENT_NAME = env.github_event_name.as_deref(),
            GITHUB_REF = env.github_ref.as_deref(),
            version,
        };

        let _span = span.entered();

        let Some(version) = version else {
            return Ok(None);
        };

        Ok(Some(self.parse_version(env, today, version)?))
    }

    /// Try to construct a kick version.
    pub(crate) fn try_project<'a>(
        &'a self,
        cx: &Ctxt<'a>,
        repo: &'a Repo,
        today: Date,
    ) -> Result<Option<Version<'a>>> {
        let Some(workspace) = repo.try_workspace(cx)? else {
            return Ok(None);
        };

        let package = workspace.primary_package()?.ensure_package()?;

        let Some(version) = package.resolved_version(workspace) else {
            return Ok(None);
        };

        let version = self.parse_version(cx.env, today, version)?;
        Ok(Some(version))
    }

    fn parse_version<'a>(
        &'a self,
        env: &'a Env,
        today: Date,
        version: &'a str,
    ) -> Result<Version<'a>> {
        let mut vars = Vars::new(today);

        for define in &self.define {
            let Some((key, value)) = define.split_once('=') else {
                return Err(Error::from(Message::ReleaseBadDefine {
                    define: define.clone(),
                }));
            };

            if value.chars().all(|c| matches!(c, ws!() | '-' | '.')) {
                continue;
            }

            vars.insert(key, value);
        }

        github_release(env, &mut vars);

        let mut prefixes = HashSet::new();
        prefixes.insert(String::from("v"));

        let Some(mut version) = self::parser::expr(version, &vars, &prefixes)? else {
            return Err(Error::from(Message::ReleaseUnknownRelease));
        };

        if self.no_prefix {
            version.prefix = None;
        }

        if self.full_version
            && let VersionKind::SemanticVersion(version) = &mut version.kind
        {
            version.pad();
        }

        for append in &self.append {
            let append = append.trim();

            if append.is_empty() {
                continue;
            }

            if !append.chars().all(|c| matches!(c, ident_cont!())) {
                return Err(Error::from(Message::ReleaseIllegalAppend {
                    append: append.to_owned(),
                }));
            }

            version.push(append);
        }

        Ok(version)
    }
}

/// A valid year-month-day combination.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(super) struct Date {
    year: u32,
    month: u32,
    day: u32,
}

impl Date {
    fn new(year: i32, month: u32, day: u32) -> Result<Self> {
        if chrono::NaiveDate::from_ymd_opt(year, month, day).is_none() {
            return Err(Error::from(Message::ReleaseInvalidDate {
                year,
                month,
                day,
            }));
        }

        if year < 0 {
            return Err(Error::from(Message::ReleaseNonPositiveYear { year }));
        }

        let year = year as u32;

        if !(BASE_YEAR..LAST_YEAR).contains(&year) {
            return Err(Error::from(Message::ReleaseYearRange {
                base: BASE_YEAR,
                last: LAST_YEAR,
                year,
            }));
        }

        Ok(Self { year, month, day })
    }

    pub(crate) fn today() -> Result<Self> {
        let now = Utc::now().naive_local().date();
        Self::new(now.year(), now.month(), now.day())
    }
}

impl fmt::Display for Date {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum VersionKind<'a> {
    SemanticVersion(SemanticVersion<'a>),
    Date(Date),
    Name(Tag<'a>),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "kebab-case")]
enum Tail<'a> {
    Hash(&'a str),
    Number(u32),
}

impl fmt::Display for Tail<'_> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tail::Hash(tail) => tail.fmt(f),
            Tail::Number(tail) => tail.fmt(f),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
struct Tag<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tail: Option<Tail<'a>>,
}

impl Tag<'_> {
    #[inline]
    fn is_pre(&self) -> bool {
        matches!(&self.tail, Some(Tail::Number(..)))
    }
}

impl fmt::Display for Tag<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(f)?;

        if let Some(tail) = &self.tail {
            tail.fmt(f)?;
        }

        Ok(())
    }
}

impl<'a> AsRef<Tag<'a>> for Tag<'a> {
    #[inline]
    fn as_ref(&self) -> &Tag<'a> {
        self
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub(super) struct Version<'a> {
    /// The name the version is prefixed with, as `trug` in `trug-0.1.4`.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<&'a str>,
    #[serde(flatten)]
    kind: VersionKind<'a>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    names: Vec<Tag<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    append: Vec<&'a str>,
}

impl<'a> Version<'a> {
    /// The name the version is prefixed with, as `trug` in `trug-0.1.4`.
    pub(crate) fn name(&self) -> Option<&'a str> {
        self.name
    }

    /// The tag of the version, which includes its name, like `trug-0.1.4`.
    pub(crate) fn tag(&self) -> String {
        match self.name {
            Some(name) => format!("{name}-{self}"),
            None => self.to_string(),
        }
    }

    /// Coerce into a semantic version, as used in a `Cargo.toml`, ignoring any
    /// prefix and padding a missing patch component with zero.
    pub(crate) fn semver(&self) -> Result<semver::Version> {
        let VersionKind::SemanticVersion(version) = &self.kind else {
            return Err(Error::from(Message::ReleaseNotSemver {
                version: self.to_string(),
            }));
        };

        let mut s = format!(
            "{}.{}.{}",
            version.major,
            version.minor,
            version.patch.unwrap_or_default()
        );

        for name in &self.names {
            s.push('-');
            s.push_str(&name.to_string());
        }

        for additional in &self.append {
            s.push('.');
            s.push_str(additional);
        }

        semver::Version::parse(&s).with_context(|| Message::ReleaseParseSemver {
            version: self.to_string(),
            rendered: s,
        })
    }

    /// Check if release is a pre-release.
    ///
    /// Any tag makes a semantic version a pre-release, while dates and names
    /// need one with a number.
    pub(crate) fn is_pre(&self) -> bool {
        if matches!(self.kind, VersionKind::SemanticVersion(..)) {
            return !self.names.is_empty();
        }

        if let Some(first) = self.names.first()
            && first.is_pre()
        {
            return true;
        }

        matches!(&self.kind, VersionKind::Name(name) if name.is_pre())
    }

    /// Append a verbatim component to the version.
    pub(crate) fn push(&mut self, part: &'a str) {
        self.append.push(part);
    }

    /// The tags and appended components of the version.
    ///
    /// In a semantic version like `1.0.0-rc.1`, the appended `1` is the number
    /// of the tag before it, so this gives the same as for `1.0.0-rc1`.
    fn components(&self) -> (Vec<Tag<'a>>, &[&'a str]) {
        let mut names = self.names.clone();

        if matches!(self.kind, VersionKind::SemanticVersion(..))
            && let Some(last) = names.last_mut()
            && last.tail.is_none()
            && let Some((first, rest)) = self.append.split_first()
            && let Ok(number) = first.parse()
        {
            last.tail = Some(Tail::Number(number));
            return (names, rest);
        }

        (names, &self.append)
    }

    /// Coerce into a debian version.
    pub(crate) fn debian_version(&self) -> Result<String> {
        self.package_version()
            .context(Message::ReleaseUnknownDebianVersion)
    }

    /// Coerce into an rpm version, which is the same as for debian, except that
    /// a name without a number, like `nightly`, is used as it is.
    pub(crate) fn rpm_version(&self) -> String {
        if let Some(version) = self.package_version() {
            return version;
        }

        self.to_string().replace('-', ".")
    }

    /// A version for package managers where `-` is not allowed and `~` sorts
    /// before the end of the version, or `None` for names without a number.
    fn package_version(&self) -> Option<String> {
        let (names, append) = self.components();

        let (base, (pre, other)) = match &self.kind {
            VersionKind::SemanticVersion(version) => {
                let (pre, other) = find_pre(&names);
                let mut other = other.into_iter();
                let pre = pre.or_else(|| other.next());
                (version.to_string(), (pre, other.collect()))
            }
            VersionKind::Date(date) => (
                format!("{}.{}.{}", date.year, date.month, date.day),
                find_pre(&names),
            ),
            VersionKind::Name(name) => {
                let (pre, other) = find_pre([name].into_iter().chain(&names));
                (String::from("0.0.0"), (Some(pre?), other))
            }
        };

        let mut out = base;

        if let Some(pre) = pre {
            out.push('~');
            out.push_str(&pre.to_string());
        }

        for name in other {
            out.push('.');
            out.push_str(&name.to_string());
        }

        for part in append.iter().filter(|part| !part.is_empty()) {
            out.push('.');
            out.push_str(part);
        }

        Some(out)
    }

    /// Ensures that the version is a valid ProductVersion, suitable for use in
    /// an MSI installer.
    ///
    /// See:
    /// <https://learn.microsoft.com/en-us/windows/win32/msi/productversion>.
    pub(crate) fn msi_version(&self) -> Result<String> {
        /// Validate a pre-release.
        fn validate_pre(pre: u32) -> Result<u32> {
            if pre >= 999 {
                return Err(Error::from(Message::ReleasePrereleaseTooLarge { pre }));
            }
            Ok(pre)
        }

        /// The last component of a version, which is made up of `value` and a
        /// pre-release.
        fn last(value: u32, pre: u32) -> Result<u32> {
            value
                .checked_mul(1000)
                .and_then(|value| value.checked_add(pre))
                .context(Message::ReleaseMsiPatchOutOfRange { value })
        }

        /// Calculate an MSI-safe version number.
        /// Unfortunately this enforces some unfortunate constraints on the available
        /// version range.
        ///
        /// The computed patch component must fit within 65535
        fn from_version(version: &SemanticVersion, pre: Option<u32>) -> Result<String> {
            if version.major > 255 {
                return Err(Error::from(Message::ReleaseMsiMajorOutOfRange {
                    value: version.major,
                }));
            }

            if version.minor > 255 {
                return Err(Error::from(Message::ReleaseMsiMinorOutOfRange {
                    value: version.minor,
                }));
            }

            let patch = version.patch.unwrap_or_default();

            if patch > 64 {
                return Err(Error::from(Message::ReleaseMsiPatchOutOfRange {
                    value: patch,
                }));
            }

            let pre = if let Some(pre) = pre {
                validate_pre(pre)?
            } else {
                999
            };

            let last = last(patch, pre)?;
            Ok(format!("{}.{}.{}", version.major, version.minor, last))
        }

        fn from_date_revision(ymd: Date, pre: Option<u32>) -> Result<String> {
            let pre = if let Some(pre) = pre {
                validate_pre(pre)?
            } else {
                999
            };

            let year = ymd
                .year
                .checked_sub(BASE_YEAR)
                .context(Message::ReleaseYearRange {
                    base: BASE_YEAR,
                    last: LAST_YEAR,
                    year: ymd.year,
                })?;

            Ok(format!("{year}.{}.{}", ymd.month, last(ymd.day, pre)?))
        }

        fn from_name(pre: Option<u32>) -> Result<String> {
            let pre = if let Some(pre) = pre {
                validate_pre(pre)?
            } else {
                999
            };

            Ok(format!("0.0.{pre}"))
        }

        match &self.kind {
            VersionKind::SemanticVersion(version) => {
                let (names, _) = self.components();

                // A pre-release without a number is older than numbered ones.
                let pre = find_pre_only(&names).or((!names.is_empty()).then_some(0));
                from_version(version, pre)
            }
            VersionKind::Date(date) => from_date_revision(*date, find_pre_only(&self.names)),
            VersionKind::Name(name) => {
                from_name(find_pre_only([name].into_iter().chain(&self.names)))
            }
        }
    }
}

impl fmt::Display for Version<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(prefix) = self.prefix {
            prefix.fmt(f)?;
        }

        match &self.kind {
            VersionKind::SemanticVersion(version) => {
                version.fmt(f)?;
            }
            VersionKind::Date(date) => {
                date.fmt(f)?;
            }
            VersionKind::Name(name) => {
                name.fmt(f)?;
            }
        }

        for name in &self.names {
            write!(f, "-{name}")?;
        }

        for additional in &self.append {
            write!(f, ".{additional}")?;
        }

        Ok(())
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub(super) struct SemanticVersion<'a> {
    #[serde(skip)]
    original: Cow<'a, str>,
    major: u32,
    minor: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch: Option<u32>,
}

impl SemanticVersion<'_> {
    /// Pad a version without a patch component with a zero, so that `1.0`
    /// becomes `1.0.0`.
    fn pad(&mut self) {
        if self.patch.is_none() {
            self.patch = Some(0);
            self.original = Cow::Owned(format!("{}.0", self.original));
        }
    }
}

impl fmt::Display for SemanticVersion<'_> {
    #[inline]
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.original.fmt(fmt)
    }
}

impl AsRef<[u8]> for SemanticVersion<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.original.as_bytes()
    }
}

impl AsRef<OsStr> for SemanticVersion<'_> {
    #[inline]
    fn as_ref(&self) -> &OsStr {
        OsStr::new(self.original.as_ref())
    }
}

/// Define a github release.
fn github_release<'a>(env: &'a Env, vars: &mut Vars<'a>) {
    if let Some(tag) = env.github_tag() {
        vars.insert("github.tag", tag);
    }

    if let Some(head) = env.github_head() {
        vars.insert("github.head", head);
    }

    if let Some(sha) = env.github_sha.as_deref() {
        vars.insert("github.sha", sha);
    }
}

/// Find the first plausible pre-release version in the version string.
fn find_pre_only<'a, I>(names: I) -> Option<u32>
where
    I: IntoIterator,
    I::Item: AsRef<Tag<'a>>,
{
    for name in names {
        if let Some(Tail::Number(number)) = name.as_ref().tail {
            return Some(number);
        }
    }

    None
}

/// Find pre-release including full name.
fn find_pre<'a, I>(names: I) -> (Option<Tag<'a>>, Vec<Tag<'a>>)
where
    I: IntoIterator,
    I::Item: AsRef<Tag<'a>>,
{
    let mut found = None;
    let mut other = Vec::new();

    for name in names {
        let name = *name.as_ref();

        if found.is_none() && matches!(name.tail, Some(Tail::Number(..))) {
            found = Some(name);
            continue;
        }

        other.push(name);
    }

    (found, other)
}

#[cfg(test)]
mod tests {
    use super::{Date, ReleaseOpts};
    use crate::env::Env;
    use crate::testing::with_repo;

    /// The version of a release which gets it from the project.
    fn project_version(files: &[(&str, &str)]) -> crate::error::Result<String> {
        with_repo("[repo.app]\n", files, |cx, repo| {
            let opts = ReleaseOpts::default();
            Ok(opts.version(cx, repo)?.to_string())
        })
    }

    #[test]
    fn version_of_the_project() {
        let member = "[package]\nname = \"tool\"\nversion.workspace = true\n";

        let version = project_version(&[(
            "Cargo.toml",
            "[package]\nname = \"tool\"\nversion = \"0.1.0\"\n",
        )]);
        assert_eq!(version.unwrap(), "0.1.0");

        let version = project_version(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"tool\"]\n\n[workspace.package]\nversion = \"1.2.3\"\n",
            ),
            ("tool/Cargo.toml", member),
        ]);
        assert_eq!(version.unwrap(), "1.2.3");

        // The workspace has no version to inherit.
        let version = project_version(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"tool\"]\n"),
            ("tool/Cargo.toml", member),
        ]);
        let error = version.unwrap_err().to_string();
        assert!(error.contains("Could not determine version"), "{error}");
    }

    fn version(version: &str, full_version: bool) -> String {
        let opts = ReleaseOpts {
            full_version,
            ..ReleaseOpts::default()
        };

        let env = Env::new();
        let today = Date::today().unwrap();
        opts.parse_version(&env, today, version)
            .unwrap()
            .to_string()
    }

    #[test]
    fn full_version_pads() {
        assert_eq!(version("1.0", false), "1.0");
        assert_eq!(version("1.0", true), "1.0.0");
        assert_eq!(version("v1.2", true), "v1.2.0");
        assert_eq!(version("1.2.3", true), "1.2.3");
        assert_eq!(version("1.2-beta1", true), "1.2.0-beta1");
    }

    fn parse(input: &str) -> (Option<String>, String, String, String) {
        let opts = ReleaseOpts::default();
        let env = Env::new();
        let today = Date::today().unwrap();
        let version = opts.parse_version(&env, today, input).unwrap();
        (
            version.name().map(str::to_owned),
            version.to_string(),
            version.tag(),
            version.semver().unwrap().to_string(),
        )
    }

    #[test]
    fn named_versions() {
        let (name, version, tag, semver) = parse("trug-0.1.4");
        assert_eq!(name.as_deref(), Some("trug"));
        assert_eq!(version, "0.1.4");
        assert_eq!(tag, "trug-0.1.4");
        assert_eq!(semver, "0.1.4");

        let (name, version, tag, semver) = parse("trug-module-v1.2-beta1");
        assert_eq!(name.as_deref(), Some("trug-module"));
        assert_eq!(version, "v1.2-beta1");
        assert_eq!(tag, "trug-module-v1.2-beta1");
        assert_eq!(semver, "1.2.0-beta1");

        let (name, version, tag, semver) = parse("v1.2.3");
        assert_eq!(name, None);
        assert_eq!(version, "v1.2.3");
        assert_eq!(tag, "v1.2.3");
        assert_eq!(semver, "1.2.3");
    }

    #[test]
    fn package_versions() {
        let opts = ReleaseOpts::default();
        let env = Env::new();
        let today = Date::today().unwrap();

        for (input, pre, deb, msi) in [
            ("1.0.0", false, "1.0.0", "1.0.999"),
            ("1.0.0-rc1", true, "1.0.0~rc1", "1.0.1"),
            ("1.0.0-rc.1", true, "1.0.0~rc1", "1.0.1"),
            ("1.0.0-beta", true, "1.0.0~beta", "1.0.0"),
            ("1.0.0-beta.1", true, "1.0.0~beta1", "1.0.1"),
            ("1.0.0-beta.2", true, "1.0.0~beta2", "1.0.2"),
            ("1.0.0-beta.2.3", true, "1.0.0~beta2.3", "1.0.2"),
            ("1.0.0-beta.fc39", true, "1.0.0~beta.fc39", "1.0.0"),
            ("1.0.0-rc1.fc39", true, "1.0.0~rc1.fc39", "1.0.1"),
            ("1.0.0-rc.1.fc39", true, "1.0.0~rc1.fc39", "1.0.1"),
            ("1.0.0-foo-rc.1", true, "1.0.0~rc1.foo", "1.0.1"),
            ("1.0.0-foo-bar", true, "1.0.0~foo.bar", "1.0.0"),
            ("1.0.0-gitffcc11", true, "1.0.0~gitffcc11", "1.0.0"),
            ("1.0.0.fc39", false, "1.0.0.fc39", "1.0.999"),
            ("1.2.fc39", false, "1.2.fc39", "1.2.999"),
            ("2026-12-22", false, "2026.12.22", "26.12.22999"),
            ("2026-12-22-rc1", true, "2026.12.22~rc1", "26.12.22001"),
            ("2026-12-22-beta", false, "2026.12.22.beta", "26.12.22999"),
            ("2026-12-22-rc.1", false, "2026.12.22.rc.1", "26.12.22999"),
            ("2026-12-22.fc39", false, "2026.12.22.fc39", "26.12.22999"),
            ("nightly1", true, "0.0.0~nightly1", "0.0.1"),
            ("nightly1.fc39", true, "0.0.0~nightly1.fc39", "0.0.1"),
        ] {
            let version = opts.parse_version(&env, today, input).unwrap();
            assert_eq!(version.to_string(), input);
            assert_eq!(version.is_pre(), pre, "{input}");
            assert_eq!(version.debian_version().unwrap(), deb, "{input}");
            assert_eq!(version.rpm_version(), deb, "{input}");
            assert_eq!(version.msi_version().unwrap(), msi, "{input}");
        }

        let version = opts.parse_version(&env, today, "nightly").unwrap();
        assert!(!version.is_pre());
        assert!(version.debian_version().is_err());
        assert_eq!(version.rpm_version(), "nightly");
        assert_eq!(version.msi_version().unwrap(), "0.0.999");
    }

    #[test]
    fn named_version_serializes_name() {
        let opts = ReleaseOpts::default();
        let env = Env::new();
        let today = Date::today().unwrap();
        let version = opts.parse_version(&env, today, "trug-0.1.4").unwrap();
        let value = serde_json::to_value(&version).unwrap();
        assert_eq!(value["name"], "trug");
    }
}
