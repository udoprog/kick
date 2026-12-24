#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io;
use std::path::Path;

use relative_path::{RelativePath, RelativePathBuf};
use terrarium::{FileType, Filesystem};

use crate::error::{Error, Message, Result};

/// A compiled glob expression.
pub(crate) struct Glob<'a> {
    fs: &'a Filesystem,
    root: &'a Path,
    components: Vec<Component<'a>>,
}

impl<'a> Glob<'a> {
    /// Construct a new glob pattern, which fails if it can't be parsed.
    ///
    /// Only `pattern` has wildcards, never `root`.
    pub(crate) fn new<R, P>(fs: &'a Filesystem, root: &'a R, pattern: &'a P) -> Result<Self>
    where
        R: ?Sized + AsRef<Path>,
        P: ?Sized + AsRef<RelativePath>,
    {
        let pattern = pattern.as_ref();
        let components =
            compile_pattern(pattern).ok_or_else(|| invalid_pattern(pattern.as_str()))?;

        Ok(Self {
            fs,
            root: root.as_ref(),
            components,
        })
    }

    /// Whether the pattern has a wildcard, and so can match any number of
    /// files.
    pub(crate) fn has_wildcard(&self) -> bool {
        self.components
            .iter()
            .any(|c| matches!(c, Component::Fragment(..) | Component::StarStar))
    }

    /// Construct a new matcher.
    pub(crate) fn matcher(&self) -> Matcher<'_> {
        Matcher {
            fs: self.fs,
            root: self.root,
            queue: VecDeque::from([Pending {
                path: RelativePathBuf::new(),
                rest: self.components.as_ref(),
                walked: false,
            }]),
        }
    }
}

/// A path which the components in `rest` remain to be matched under.
struct Pending<'a> {
    path: RelativePathBuf,
    rest: &'a [Component<'a>],
    /// The path was found through `**`, so that any literal components after it
    /// are looked for in every directory, and most of them don't exist.
    walked: bool,
}

pub(crate) struct Matcher<'a> {
    fs: &'a Filesystem,
    root: &'a Path,
    queue: VecDeque<Pending<'a>>,
}

impl<'a> Matcher<'a> {
    /// Perform an expansion in the filesystem.
    fn expand_filesystem(
        &mut self,
        current: &RelativePath,
        fragment: &Fragment<'_>,
        rest: &'a [Component<'a>],
        walked: bool,
    ) -> io::Result<()> {
        for (name, _) in read_dir(self.fs, &current.to_path(self.root))? {
            if fragment.is_match(&name) {
                self.queue.push_back(Pending {
                    path: current.join(name),
                    rest,
                    walked,
                });
            }
        }

        Ok(())
    }

    /// Perform star star expansion.
    ///
    /// Links to directories are matched but not entered, since they can lead
    /// back to a parent directory.
    fn walk(&mut self, current: RelativePathBuf, rest: &'a [Component<'a>]) -> io::Result<()> {
        let mut dirs = VecDeque::from([current.clone()]);

        self.queue.push_back(Pending {
            path: current,
            rest,
            walked: true,
        });

        while let Some(dir) = dirs.pop_front() {
            for (name, file_type) in read_dir(self.fs, &dir.to_path(self.root))? {
                let path = dir.join(name);

                if file_type.is_dir() {
                    dirs.push_back(path.clone());
                } else if !rest.is_empty() {
                    continue;
                }

                self.queue.push_back(Pending {
                    path,
                    rest,
                    walked: true,
                });
            }
        }

        Ok(())
    }

    fn exists(&self, path: &RelativePath) -> io::Result<bool> {
        match self.fs.symlink_metadata(path.to_path(self.root)) {
            Ok(..) => Ok(true),
            Err(e) if is_missing(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// The entries of the directory at `path` sorted by name, which are none if it
/// is not a directory. Names which are not UTF-8 are left out.
fn read_dir(fs: &Filesystem, path: &Path) -> io::Result<Vec<(String, FileType)>> {
    let dir = match fs.read_dir(path) {
        Ok(dir) => dir,
        Err(e) if is_missing(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };

    let mut entries = Vec::new();

    for e in dir {
        let e = e?;

        let Ok(name) = e.file_name().into_string() else {
            tracing::debug!(path = ?e.path(), "Ignoring name which is not UTF-8");
            continue;
        };

        entries.push((name, e.file_type()?));
    }

    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(entries)
}

/// Test if an error means that there is nothing at a path, or that one of its
/// parents is a file.
fn is_missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

impl Iterator for Matcher<'_> {
    type Item = io::Result<RelativePathBuf>;

    fn next(&mut self) -> Option<Self::Item> {
        'outer: loop {
            let Pending {
                mut path,
                rest: mut components,
                walked,
            } = self.queue.pop_front()?;

            while let [first, rest @ ..] = components {
                match first {
                    Component::ParentDir => {
                        path = path.join(relative_path::Component::ParentDir);
                    }
                    Component::Normal(normal) => {
                        path = path.join(&**normal);
                    }
                    Component::Fragment(fragment) => {
                        if let Err(e) = self.expand_filesystem(&path, fragment, rest, walked) {
                            return Some(Err(e));
                        }

                        continue 'outer;
                    }
                    Component::StarStar => {
                        if let Err(e) = self.walk(path, rest) {
                            return Some(Err(e));
                        }

                        continue 'outer;
                    }
                }

                components = rest;
            }

            if walked {
                match self.exists(&path) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => return Some(Err(e)),
                }
            }

            return Some(Ok(path));
        }
    }
}

#[derive(Clone)]
enum Component<'a> {
    /// Parent directory.
    ParentDir,
    /// A normal component.
    Normal(Cow<'a, str>),
    /// Normal component, compiled into a fragment.
    Fragment(Fragment<'a>),
    /// `**` component, which keeps expanding.
    StarStar,
}

/// Compile the components of a pattern, which is `None` if one of them is not
/// valid.
fn compile_pattern(pattern: &RelativePath) -> Option<Vec<Component<'_>>> {
    let mut output = Vec::new();

    for c in pattern.components() {
        output.push(match c {
            relative_path::Component::CurDir => continue,
            relative_path::Component::ParentDir => Component::ParentDir,
            relative_path::Component::Normal("**") => Component::StarStar,
            relative_path::Component::Normal(normal) => {
                match Fragment::compile(normal)?.into_literal() {
                    Ok(literal) => Component::Normal(literal),
                    Err(fragment) => Component::Fragment(fragment),
                }
            }
        });
    }

    Some(output)
}

#[derive(Debug, Clone)]
enum Part<'a> {
    /// `*`, any number of characters.
    Star,
    /// `?`, a single character.
    Any,
    /// `[..]`, a single character which is in one of the inclusive ranges, or
    /// in none of them if it is negated with `[!..]`.
    Set {
        negated: bool,
        ranges: Box<[(char, char)]>,
    },
    Literal(Cow<'a, str>),
}

/// A match fragment.
///
/// Apart from `**`, which is the same as `*` here, this follows the rules of
/// the `glob` crate which Cargo uses.
#[derive(Debug, Clone)]
pub(crate) struct Fragment<'a> {
    parts: Box<[Part<'a>]>,
}

impl<'a> Fragment<'a> {
    pub(crate) fn parse(string: &'a str) -> Result<Fragment<'a>> {
        Self::compile(string).ok_or_else(|| invalid_pattern(string))
    }

    /// Compile a fragment, which is `None` if a `[` in it is not closed.
    fn compile(mut string: &'a str) -> Option<Fragment<'a>> {
        let mut parts = Vec::new();

        while let Some(n) = string.find(['*', '?', '[']) {
            let (literal, rest) = string.split_at_checked(n)?;
            push_literal(&mut parts, literal);

            if let Some(rest) = rest.strip_prefix('[') {
                string = parse_set(&mut parts, rest)?;
            } else if let Some(rest) = rest.strip_prefix('?') {
                parts.push(Part::Any);
                string = rest;
            } else {
                // Prevent two wildcards in a row.
                if !matches!(parts.last(), Some(Part::Star)) {
                    parts.push(Part::Star);
                }

                string = rest.strip_prefix('*')?;
            }
        }

        push_literal(&mut parts, string);

        Some(Fragment {
            parts: parts.into_boxed_slice(),
        })
    }

    /// Test if the given string matches the current fragment.
    pub(crate) fn is_match(&self, mut string: &str) -> bool {
        let mut parts = &self.parts[..];
        // The parts after the last wildcard, and the string they were last
        // tried on.
        let mut retry = None;

        loop {
            let (remainder, rest) = match parts {
                [Part::Star] => return true,
                [Part::Star, rest @ ..] => {
                    retry = Some((rest, string));
                    parts = rest;
                    continue;
                }
                [Part::Literal(literal), rest @ ..] => (string.strip_prefix(&**literal), rest),
                [Part::Any, rest @ ..] => (strip_char(string, |_| true), rest),
                [Part::Set { negated, ranges }, rest @ ..] => {
                    let is_match = |c| {
                        let is_in = ranges.iter().any(|&(start, end)| start <= c && c <= end);
                        is_in != *negated
                    };

                    (strip_char(string, is_match), rest)
                }
                [] => {
                    if string.is_empty() {
                        return true;
                    }

                    (None, parts)
                }
            };

            if let Some(remainder) = remainder {
                string = remainder;
                parts = rest;
                continue;
            }

            // Let the last wildcard match one more character.
            let Some((rest, tried)) = retry else {
                return false;
            };

            let mut chars = tried.chars();

            if chars.next().is_none() {
                return false;
            }

            parts = rest;
            string = chars.as_str();
            retry = Some((rest, string));
        }
    }

    /// The only name which the fragment matches, or the fragment itself if it
    /// can match others.
    fn into_literal(self) -> std::result::Result<Cow<'a, str>, Self> {
        if let [Part::Literal(literal)] = &self.parts[..] {
            Ok(literal.clone())
        } else {
            Err(self)
        }
    }
}

fn push_literal<'a>(parts: &mut Vec<Part<'a>>, literal: &'a str) {
    if literal.is_empty() {
        return;
    }

    if let Some(Part::Literal(last)) = parts.last_mut() {
        last.to_mut().push_str(literal);
    } else {
        parts.push(Part::Literal(Cow::Borrowed(literal)));
    }
}

/// Parse the rest of a set, after its `[`, and return what comes after it.
///
/// A set of a single character is how special characters are escaped, so it is
/// the same as that character.
fn parse_set<'a>(parts: &mut Vec<Part<'a>>, string: &'a str) -> Option<&'a str> {
    let (negated, string) = match string.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, string),
    };

    // The first character is always part of the set, even if it is a `]`.
    let first = string.chars().next()?;
    let len = string.get(first.len_utf8()..)?.find(']')?;
    let (set, rest) = string.split_at_checked(first.len_utf8().checked_add(len)?)?;
    let rest = rest.strip_prefix(']')?;

    if !negated && set.len() == first.len_utf8() {
        push_literal(parts, set);
        return Some(rest);
    }

    let chars = set.chars().collect::<Vec<_>>();
    let mut chars = &chars[..];
    let mut ranges = Vec::new();

    loop {
        chars = match chars {
            [start, '-', end, rest @ ..] => {
                ranges.push((*start, *end));
                rest
            }
            [c, rest @ ..] => {
                ranges.push((*c, *c));
                rest
            }
            [] => break,
        };
    }

    parts.push(Part::Set {
        negated,
        ranges: ranges.into_boxed_slice(),
    });

    Some(rest)
}

/// Strip the first character of `string` if it matches.
fn strip_char(string: &str, is_match: impl FnOnce(char) -> bool) -> Option<&str> {
    let mut chars = string.chars();
    is_match(chars.next()?).then_some(chars.as_str())
}

fn invalid_pattern(pattern: &str) -> Error {
    Error::new(Message::InvalidPattern {
        pattern: pattern.to_owned(),
    })
}
