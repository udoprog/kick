#![allow(clippy::manual_is_ascii_check)]

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::str;

use super::{Date, SemanticVersion, Tag, Tail, Version, VersionKind};
use crate::error::{Context, Error, Message, Result};

const EOF: char = '\0';

enum Outcome<T> {
    Some(T),
    None,
    MissingVar,
}

impl<T> Outcome<T> {
    /// Map an outcome's inner value to a different type.
    fn map<U, F>(self, f: F) -> Outcome<U>
    where
        F: FnOnce(T) -> U,
    {
        match self {
            Outcome::Some(value) => Outcome::Some(f(value)),
            Outcome::None => Outcome::None,
            Outcome::MissingVar => Outcome::MissingVar,
        }
    }

    /// Coerce an outcome into an option.
    #[cfg(test)]
    fn some(self) -> Option<T> {
        match self {
            Outcome::Some(value) => Some(value),
            _ => None,
        }
    }
}

macro_rules! propagate {
    ($expr:expr) => {
        match $expr {
            Outcome::MissingVar => return Ok(Outcome::MissingVar),
            Outcome::Some(value) => Some(value),
            Outcome::None => None,
        }
    };
}

macro_rules! expect {
    ($slf:expr, $pat:pat) => {{
        let b = $slf.peek();

        if !matches!(b, $pat) {
            return Err(Error::from(Message::ReleaseExpected {
                expected: stringify!($pat),
                actual: b,
            }));
        }

        $slf.next();
        b
    }};
}

macro_rules! ws {
    () => {
        ' ' | '\t' | '\n' | '\r'
    };
}

macro_rules! ident_start {
    () => {
        'a'..='z' | 'A'..='Z'
    }
}

macro_rules! ident_cont {
    () => {
        'a'..='z' | 'A'..='Z' | '0'..='9'
    }
}

pub(super) struct Vars<'a> {
    today: Date,
    values: HashMap<&'a str, &'a str>,
}

impl<'a> Vars<'a> {
    pub(super) fn new(today: Date) -> Self {
        Vars {
            today,
            values: HashMap::new(),
        }
    }

    fn get(&self, name: &str) -> Option<&'a str> {
        self.values.get(name).copied()
    }

    pub(super) fn insert(&mut self, name: &'a str, value: &'a str) {
        self.values.insert(name, value);
    }
}

pub(super) fn expr<'a>(
    input: &'a str,
    vars: &Vars<'a>,
    prefixes: &HashSet<String>,
) -> Result<Option<Version<'a>>> {
    let mut parser = Parser::new(input, vars, prefixes);
    parser.expr()
}

#[cfg(test)]
fn parse<'a>(
    input: &'a str,
    vars: &'a Vars,
    prefixes: &HashSet<String>,
) -> Result<Option<Version<'a>>> {
    let mut parser = Parser::new(input, vars, prefixes);
    Ok(parser.release()?.some())
}

/// Test for an error about the value of a number or variable, rather than about
/// the input having some other form.
fn is_evaluation_error(error: &Error) -> bool {
    matches!(
        error.message(),
        Message::ReleaseNumericalOverflow { .. } | Message::ReleaseRecursiveVariable { .. }
    )
}

struct Parser<'vars, 'a, 'b> {
    data: &'a str,
    vars: &'vars Vars<'a>,
    index: usize,
    prefixes: &'b HashSet<String>,
    max_prefix: usize,
    /// The variables whose values are being parsed.
    active: Vec<&'a str>,
}

impl<'vars, 'a, 'b> Parser<'vars, 'a, 'b> {
    fn new(data: &'a str, vars: &'vars Vars<'a>, prefixes: &'b HashSet<String>) -> Self {
        let max_prefix = prefixes.iter().map(|s| s.len()).max().unwrap_or(0);

        Parser {
            data,
            vars,
            index: 0,
            prefixes,
            max_prefix,
            active: Vec::new(),
        }
    }

    /// The input from `start` up to the current position.
    fn since(&self, start: usize) -> &'a str {
        self.data.get(start..self.index).unwrap_or_default()
    }

    /// The input from `start`.
    fn rest(&self, start: usize) -> &'a str {
        self.data.get(start..).unwrap_or_default()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), ws!()) {
            self.next();
        }
    }

    /// Parse `input`, which is the value of the variable `name`.
    fn parse<P, O>(&self, name: &'a str, input: &'a str, parse: P) -> Result<Outcome<O>>
    where
        P: FnOnce(&mut Parser<'vars, 'a, 'b>) -> Result<Outcome<O>>,
    {
        if self.active.contains(&name) {
            return Err(Error::from(Message::ReleaseRecursiveVariable {
                name: name.to_owned(),
            }));
        }

        let mut parser = Parser::new(input, self.vars, self.prefixes);
        parser.active.clone_from(&self.active);
        parser.active.push(name);
        parser.ws();
        let output = parse(&mut parser)?;
        parser.ws();

        if parser.peek() != EOF {
            return Err(Error::from(Message::ReleaseUnexpectedInput {
                input: parser.rest(parser.index).to_owned(),
            }));
        }

        Ok(output)
    }

    fn expand<P, O>(&mut self, parse: P) -> Result<Outcome<O>>
    where
        P: FnOnce(&mut Parser<'vars, 'a, 'b>) -> Result<Outcome<O>>,
    {
        let name = self.variable()?;

        let Some(value) = self.vars.get(name) else {
            return Ok(Outcome::MissingVar);
        };

        self.parse(name, value, parse)
    }

    fn peek(&mut self) -> char {
        let Some(s) = self.data.get(self.index..) else {
            return EOF;
        };

        let mut it = s.chars();
        it.next().unwrap_or(EOF)
    }

    fn peek2(&mut self) -> (char, char) {
        let Some(s) = self.data.get(self.index..) else {
            return (EOF, EOF);
        };

        let mut it = s.chars();

        let Some(a) = it.next() else {
            return (EOF, EOF);
        };

        let Some(b) = it.next() else {
            return (a, EOF);
        };

        (a, b)
    }

    fn next(&mut self) -> char {
        let b = self.peek();

        if b != EOF {
            self.index += b.len_utf8();
        }

        b
    }

    fn version(&mut self) -> Result<Outcome<SemanticVersion<'a>>> {
        let start = self.index;

        let major = self.number()?;
        expect!(self, '.');
        let minor = self.number()?;

        let patch = if self.peek() == '.' {
            let at = self.index;
            self.next();

            match self.number()? {
                Outcome::Some(patch) => Outcome::Some((self.index, Some(patch))),
                Outcome::None => {
                    // An appended component follows, like `fc39` in `1.2.fc39`.
                    if matches!(self.peek(), ident_start!()) {
                        self.index = at;
                    }

                    Outcome::Some((at, None))
                }
                Outcome::MissingVar => Outcome::MissingVar,
            }
        } else {
            Outcome::None
        };

        let (end, patch) = match propagate!(patch) {
            Some((at, patch)) => (at, patch),
            None => (self.index, None),
        };

        let major = propagate!(major).context(Message::ReleaseExpectedMajor)?;
        let minor = propagate!(minor).context(Message::ReleaseExpectedMinor)?;
        let original = self.data.get(start..end).unwrap_or_default();

        let original = if !original.contains('%') {
            Cow::Borrowed(original)
        } else if let Some(patch) = patch {
            Cow::Owned(format!("{major}.{minor}.{patch}"))
        } else {
            Cow::Owned(format!("{major}.{minor}"))
        };

        Ok(Outcome::Some(SemanticVersion {
            original,
            major,
            minor,
            patch,
        }))
    }

    fn date(&mut self) -> Result<Outcome<Date>> {
        let year = self.number()?;
        expect!(self, '-');
        let month = self.number()?;
        expect!(self, '-');
        let day = self.number()?;

        let year = propagate!(year).context(Message::ReleaseExpectedYear)?;
        let month = propagate!(month).context(Message::ReleaseExpectedMonth)?;
        let day = propagate!(day).context(Message::ReleaseExpectedDay)?;

        let Ok(year) = i32::try_from(year) else {
            return Err(Error::from(Message::ReleaseYearOutOfRange));
        };

        Ok(Outcome::Some(Date::new(year, month, day)?))
    }

    fn variable(&mut self) -> Result<&'a str> {
        expect!(self, '%');

        if self.peek() != '{' {
            return self.ident();
        }

        self.next();
        let start = self.index;

        while matches!(self.peek(), ident_cont!() | '-' | '_' | '.') {
            self.next();
        }

        let name = self.since(start);
        expect!(self, '}');
        Ok(name)
    }

    fn prefix(&mut self) -> Option<&'a str> {
        if self.prefixes.is_empty() {
            return None;
        }

        let start = self.index;

        while matches!(self.peek(), ident_start!()) {
            self.next();

            let value = self.since(start);

            if self.prefixes.contains(value) {
                return Some(value);
            }

            if self.index - start >= self.max_prefix {
                self.index = start;
                return None;
            }
        }

        self.index = start;
        None
    }

    /// Parse a `<name>-` prefix of a version like `trug-module-0.1.1`, where
    /// the name is made up of identifiers separated by `-`. It is only parsed
    /// when what follows is a semantic version or a date, optionally behind a
    /// prefix like `v`, so `nightly1` or `beta-patch1` are left alone.
    fn name(&mut self) -> Option<&'a str> {
        let start = self.index;

        while matches!(self.peek(), ident_start!()) {
            while matches!(self.peek(), ident_cont!() | '_') {
                self.next();
            }

            let end = self.index;

            if self.peek() != '-' {
                break;
            }

            self.next();
            let after = self.index;

            if self.is_version() {
                self.index = after;
                return self.data.get(start..end);
            }

            self.index = after;
        }

        self.index = start;
        None
    }

    /// Test if a semantic version or date follows, optionally behind a prefix,
    /// without consuming any input. One which can't be evaluated counts, so
    /// that parsing it reports why.
    fn is_version(&mut self) -> bool {
        fn test<T>(result: Result<Outcome<T>>) -> bool {
            match result {
                Ok(outcome) => matches!(outcome, Outcome::Some(..)),
                Err(error) => is_evaluation_error(&error),
            }
        }

        let start = self.index;
        self.prefix();

        let is_version = matches!(self.peek(), '0'..='9')
            && (test(self.version()) || {
                self.index = start;
                self.prefix();
                test(self.date())
            });

        self.index = start;
        is_version
    }

    fn channel_ident(&mut self) -> Option<&'a str> {
        let start = self.index;

        while matches!(self.peek(), ident_start!()) {
            if self.since(start) == "git" {
                break;
            }

            self.next();
        }

        if start == self.index {
            return None;
        }

        Some(self.since(start))
    }

    fn ident(&mut self) -> Result<&'a str> {
        let start = self.index;

        expect!(self, ident_start!());

        while let ident_cont!() = self.peek() {
            self.next();
        }

        if start == self.index {
            return Err(Error::from(Message::ReleaseEmptyIdentifier {
                input: self.rest(start).to_owned(),
            }));
        }

        Ok(self.since(start))
    }

    fn number(&mut self) -> Result<Outcome<u32>> {
        let start = self.index;

        if self.peek() == '%' {
            return self.expand(Parser::number);
        }

        // NB: Ignore zero-prefixing.
        if self.peek() == '0' {
            while self.peek() == '0' {
                self.next();
            }
        } else if !matches!(self.peek(), '1'..='9') {
            return Ok(Outcome::None);
        };

        Ok(Outcome::Some(self.number_rem(start)?))
    }

    fn hex(&mut self) -> Result<Outcome<&'a str>> {
        let start = self.index;

        if self.peek() == '%' {
            return self.expand(Parser::hex);
        }

        while self.peek().is_ascii_hexdigit() {
            self.next();
        }

        if start == self.index {
            return Ok(Outcome::None);
        }

        Ok(Outcome::Some(self.since(start)))
    }

    fn number_rem(&mut self, start: usize) -> Result<u32> {
        let mut number = 0u32;

        while let digit @ '0'..='9' = self.peek() {
            self.next();

            let digit = u32::from(digit as u8 - b'0');

            let Some(update) = number.checked_mul(10).and_then(|n| n.checked_add(digit)) else {
                return Err(Error::from(Message::ReleaseNumericalOverflow {
                    input: self.since(start).to_owned(),
                }));
            };

            number = update;
        }

        Ok(number)
    }

    fn maybe_channel(&mut self) -> Result<Outcome<Tag<'a>>> {
        if self.peek() == '-' {
            self.next();

            if matches!(self.peek(), EOF | ws!()) {
                return Ok(Outcome::None);
            }

            Ok(self.channel()?)
        } else {
            Ok(Outcome::None)
        }
    }

    fn channel(&mut self) -> Result<Outcome<Tag<'a>>> {
        if self.peek() == '%' {
            return self.expand(Parser::channel);
        }

        let start = self.index;

        let Some(name) = self.channel_ident() else {
            return Err(Error::from(Message::ReleaseEmptyVarIdentifier {
                input: self.rest(start).to_owned(),
            }));
        };

        self.make_name(name)
    }

    fn make_name(&mut self, name: &'a str) -> Result<Outcome<Tag<'a>>> {
        let tail = match name {
            "git" => propagate!(self.hex()?).map(Tail::Hash),
            _ => propagate!(self.number()?).map(Tail::Number),
        };

        Ok(Outcome::Some(Tag { name, tail }))
    }

    fn release(&mut self) -> Result<Outcome<Version<'a>>> {
        let name = self.name();
        let start = self.index;
        let mut prefix = self.prefix().map(move |prefix| (start, prefix));

        let mut release = 'release: {
            let kind = 'kind: {
                match self.peek() {
                    '%' => match self.variable()? {
                        "date" => break 'kind Outcome::Some(VersionKind::Date(self.vars.today)),
                        other => {
                            let Some(value) = self.vars.get(other) else {
                                break 'release Outcome::MissingVar;
                            };

                            break 'release self.parse(other, value, Parser::release)?;
                        }
                    },
                    '0'..='9' => {
                        let stored = self.index;

                        match self.version() {
                            Ok(Outcome::Some(version)) => {
                                break 'kind Outcome::Some(VersionKind::SemanticVersion(version));
                            }
                            Err(error) if is_evaluation_error(&error) => return Err(error),
                            _ => {}
                        }

                        self.index = stored;

                        match self.date() {
                            Ok(Outcome::Some(date)) => {
                                break 'kind Outcome::Some(VersionKind::Date(date));
                            }
                            Err(error) if is_evaluation_error(&error) => return Err(error),
                            _ => {}
                        }

                        self.index = stored;
                    }
                    _ => {}
                }

                let start = prefix.take().map(|(index, _)| index).unwrap_or(self.index);
                self.index = start;
                self.channel()?.map(VersionKind::Name)
            };

            let prefix = prefix.take().map(|(_, prefix)| prefix);

            kind.map(|kind| Version {
                name: None,
                prefix,
                kind,
                names: Vec::new(),
                append: Vec::new(),
            })
        };

        if let Some((_, prefix)) = prefix.take()
            && let Outcome::Some(release) = &mut release
        {
            release.prefix = Some(prefix);
        }

        if let Some(name) = name
            && let Outcome::Some(release) = &mut release
        {
            release.name = Some(name);
        }

        loop {
            let c = match self.maybe_channel()? {
                Outcome::Some(c) => c,
                Outcome::None => break,
                Outcome::MissingVar => continue,
            };

            if let Outcome::Some(release) = &mut release {
                release.names.push(c);
            }
        }

        while self.peek() == '.' {
            self.next();
            let start = self.index;

            while matches!(self.peek(), ident_cont!()) {
                self.next();
            }

            if let Outcome::Some(release) = &mut release {
                release.append.push(self.since(start));
            }
        }

        Ok(release)
    }

    fn expr(&mut self) -> Result<Option<Version<'a>>> {
        let mut first = None;
        let mut needs_or = false;

        while self.peek() != EOF {
            match self.peek2() {
                (ws!(), _) => {
                    self.ws();
                }
                ('|', '|') => {
                    self.next();
                    self.next();
                    needs_or = false;
                    continue;
                }
                ('-' | '.', _) if !needs_or => {
                    self.next();

                    while matches!(self.peek(), '-' | '.') {
                        self.next();
                    }

                    continue;
                }
                (ident_cont!() | '%', _) if !needs_or => {
                    let release = match self.release()? {
                        Outcome::Some(release) => release,
                        _ => continue,
                    };

                    if first.is_none() {
                        first = Some(release);
                    }

                    needs_or = true;
                }
                _ => {
                    return Err(Error::from(Message::ReleaseUnexpectedInput {
                        input: self.rest(self.index).to_owned(),
                    }));
                }
            }
        }

        Ok(first)
    }
}

#[test]
fn parsing() {
    use crate::release::Tail;

    macro_rules! semver {
        ($major:expr, $minor:expr) => {
            SemanticVersion {
                original: Cow::Borrowed(concat!($major, ".", $minor)),
                major: $major,
                minor: $minor,
                patch: None,
            }
        };

        ($major:expr, $minor:expr, $patch:expr) => {
            SemanticVersion {
                original: Cow::Borrowed(concat!($major, ".", $minor, ".", $patch)),
                major: $major,
                minor: $minor,
                patch: Some($patch),
            }
        };
    }

    macro_rules! date {
        ($year:expr, $month:expr, $day:expr) => {
            Date {
                year: $year,
                month: $month,
                day: $day,
            }
        };
    }

    macro_rules! tag {
        ($name:expr, {$hash:expr}) => {
            Tag {
                name: $name,
                tail: Some(Tail::Hash($hash)),
            }
        };

        ($name:expr, $number:expr) => {
            Tag {
                name: $name,
                tail: Some(Tail::Number($number)),
            }
        };

        ($name:expr) => {
            Tag {
                name: $name,
                tail: None,
            }
        };
    }

    let mut vars = Vars {
        today: Date::new(2023, 1, 1).unwrap(),
        values: HashMap::new(),
    };

    vars.insert("fc39", "1.2.3-patch2.fc39");
    vars.insert("sha", "99aabbcceeff");
    vars.insert("channel", "patch");
    vars.insert("channel.2", "patch1");

    let mut prefixes = HashSet::new();
    prefixes.insert(String::from("v"));

    macro_rules! parse {
        ($input:expr) => {
            parse($input, &vars, &prefixes).unwrap()
        };
    }

    macro_rules! expr {
        ($input:expr) => {
            expr($input, &vars, &prefixes).unwrap()
        };
    }

    assert_eq!(
        parse!("1.2"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::SemanticVersion(semver!(1, 2)),
            names: Vec::new(),
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("1.2."),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::SemanticVersion(semver!(1, 2)),
            names: Vec::new(),
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("1.2.3"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::SemanticVersion(semver!(1, 2, 3)),
            names: Vec::new(),
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("0000001.000000000.000003"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::SemanticVersion(SemanticVersion {
                original: Cow::Borrowed("0000001.000000000.000003"),
                ..semver!(1, 0, 3)
            }),
            names: Vec::new(),
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("v1.2.3"),
        Some(Version {
            name: None,
            prefix: Some("v"),
            kind: VersionKind::SemanticVersion(semver!(1, 2, 3)),
            names: Vec::new(),
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("v1.2.3-pre1"),
        Some(Version {
            name: None,
            prefix: Some("v"),
            kind: VersionKind::SemanticVersion(semver!(1, 2, 3)),
            names: vec![tag!("pre", 1)],
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("2023-1-1"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Date(date!(2023, 1, 1)),
            names: Vec::new(),
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("2023-01-01"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Date(date!(2023, 1, 1)),
            names: Vec::new(),
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("2023-1-1-pre1"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Date(date!(2023, 1, 1)),
            names: vec![tag!("pre", 1)],
            append: Vec::new()
        })
    );

    assert_eq!(
        parse!("%date-pre1"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Date(date!(2023, 1, 1)),
            names: vec![tag!("pre", 1)],
            append: Vec::new()
        })
    );

    assert_eq!(
        expr!("|| %date-pre1\n|| "),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Date(date!(2023, 1, 1)),
            names: vec![tag!("pre", 1)],
            append: Vec::new()
        })
    );

    assert_eq!(
        expr!(" ||   || 1.2.3- ||"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::SemanticVersion(semver!(1, 2, 3)),
            names: Vec::new(),
            append: Vec::new()
        })
    );

    assert_eq!(
        expr!("%fc39-patch1"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::SemanticVersion(semver!(1, 2, 3)),
            names: vec![tag!("patch", 2), tag!("patch", 1)],
            append: vec!["fc39"]
        })
    );

    assert_eq!(
        expr!("name-patch1"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Name(tag!("name")),
            names: vec![tag!("patch", 1)],
            append: Vec::new(),
        })
    );

    assert_eq!(
        expr!("name-patch1"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Name(tag!("name")),
            names: vec![tag!("patch", 1)],
            append: Vec::new(),
        })
    );

    assert_eq!(
        expr!("name-gitffcc11"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Name(tag!("name")),
            names: vec![tag!("git", { "ffcc11" })],
            append: Vec::new(),
        })
    );

    assert_eq!(
        expr!("name-git%sha"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::Name(tag!("name")),
            names: vec![tag!("git", { "99aabbcceeff" })],
            append: Vec::new(),
        })
    );

    assert_eq!(
        expr!("1.2.3-%channel"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::SemanticVersion(semver!(1, 2, 3)),
            names: vec![tag!("patch")],
            append: Vec::new(),
        })
    );

    assert_eq!(
        expr!("1.2.3-%{channel.2}"),
        Some(Version {
            name: None,
            prefix: None,
            kind: VersionKind::SemanticVersion(semver!(1, 2, 3)),
            names: vec![tag!("patch", 1)],
            append: Vec::new(),
        })
    );
}

#[test]
fn names() {
    let mut vars = Vars::new(Date::new(2023, 1, 1).unwrap());
    vars.insert("github.tag", "trug-module-0.1.1");

    let mut prefixes = HashSet::new();
    prefixes.insert(String::from("v"));

    let parse = |input| {
        expr(input, &vars, &prefixes)
            .unwrap_or_else(|e| panic!("{input}: {e}"))
            .unwrap()
    };

    let cases = [
        ("trug-0.1.4", Some("trug"), "0.1.4"),
        ("trug-module-0.1.1", Some("trug-module"), "0.1.1"),
        ("trug_module-0.1.1", Some("trug_module"), "0.1.1"),
        ("trug2-0.1", Some("trug2"), "0.1"),
        ("trug-v1.2.3-beta1", Some("trug"), "v1.2.3-beta1"),
        ("trug-2023-02-01", Some("trug"), "2023-02-01"),
        ("trug-1.2.3-beta1.fc39", Some("trug"), "1.2.3-beta1.fc39"),
        ("%{github.tag} || %date", Some("trug-module"), "0.1.1"),
        // Unchanged forms.
        ("0.1.4", None, "0.1.4"),
        ("v1.2.3", None, "v1.2.3"),
        ("2023-02-01", None, "2023-02-01"),
        ("nightly1", None, "nightly1"),
        ("nightly", None, "nightly"),
        ("trug-nightly", None, "trug-nightly"),
        ("beta-patch1", None, "beta-patch1"),
        ("name-git99aabbcc", None, "name-git99aabbcc"),
        ("1.2.3-patch2", None, "1.2.3-patch2"),
        ("%date", None, "2023-01-01"),
    ];

    for (input, name, version) in cases {
        let v = parse(input);
        assert_eq!(v.name, name, "{input}");
        assert_eq!(v.to_string(), version, "{input}");
    }
}

#[cfg(test)]
fn eval(input: &str, defines: &[(&str, &str)]) -> Result<String> {
    let mut vars = Vars::new(Date::new(2023, 1, 1)?);

    for &(key, value) in defines {
        vars.insert(key, value);
    }

    let prefixes = HashSet::from([String::from("v")]);
    let version = expr(input, &vars, &prefixes)?;
    Ok(version.map(|v| v.to_string()).unwrap_or_default())
}

#[test]
fn number_overflow() {
    assert_eq!(eval("1.2.4294967295", &[]).unwrap(), "1.2.4294967295");

    for (input, number) in [
        ("1.2.4294967296", "4294967296"),
        ("trug-1.2.4294967296", "4294967296"),
        ("1.2.42949672950", "42949672950"),
        ("nightly4294967296", "4294967296"),
        ("4294967296-01-01", "4294967296"),
    ] {
        let error = eval(input, &[]).unwrap_err();

        assert!(
            matches!(error.message(), Message::ReleaseNumericalOverflow { input } if input == number),
            "{input}: {error}"
        );
    }
}

#[test]
fn recursive_variables() {
    let defines = [("a", "%a"), ("b", "%c"), ("c", "%{b}"), ("d", "%b")];

    for (input, variable) in [
        ("%a", "a"),
        ("%b", "b"),
        ("%d", "b"),
        ("1.%{a}.0", "a"),
        ("1.2.%b", "b"),
        ("trug-1.%{a}.0", "a"),
        ("2023-%{a}-01", "a"),
        ("1.2.3-%a", "a"),
        ("1.2.3-rc%a", "a"),
        ("name-git%a", "a"),
    ] {
        let error = eval(input, &defines).unwrap_err();

        assert!(
            matches!(error.message(), Message::ReleaseRecursiveVariable { name } if name == variable),
            "{input}: {error}"
        );
    }

    // Using a variable more than once is not recursion.
    let defines = [("n", "1"), ("m", "%n")];
    assert_eq!(eval("1.%{n}.%{m}-rc%n", &defines).unwrap(), "1.1.1-rc1");
}

#[test]
fn variables_in_version() {
    let defines = [("minor", "5"), ("patch", "007")];

    for (input, expected) in [
        ("1.%{minor}.0", "1.5.0"),
        ("1.%minor", "1.5"),
        ("1.%{minor}.", "1.5"),
        ("v1.2.%patch", "v1.2.7"),
        ("trug-1.%{minor}.0-rc1", "1.5.0-rc1"),
        ("01.02.03", "01.02.03"),
    ] {
        assert_eq!(eval(input, &defines).unwrap(), expected, "{input}");
    }
}

#[test]
fn appended_without_patch() {
    for (input, expected) in [
        ("1.2.fc39", "1.2.fc39"),
        ("1.2.fc39.x86", "1.2.fc39.x86"),
        ("trug-v1.2.fc39", "v1.2.fc39"),
        ("1.2.", "1.2"),
        ("1.2.-beta1", "1.2-beta1"),
        ("1.2. || 1.3", "1.2"),
    ] {
        assert_eq!(eval(input, &[]).unwrap(), expected, "{input}");
    }
}
