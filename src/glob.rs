#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fs::{self, FileType};
use std::io;
use std::mem;
use std::path::Path;

use relative_path::{RelativePath, RelativePathBuf};

/// A compiled glob expression.
pub(crate) struct Glob<'a> {
    root: &'a Path,
    components: Vec<Component<'a>>,
}

impl<'a> Glob<'a> {
    /// Construct a new glob pattern.
    pub(crate) fn new<R, P>(root: &'a R, pattern: &'a P) -> Self
    where
        R: ?Sized + AsRef<Path>,
        P: ?Sized + AsRef<RelativePath>,
    {
        let components = compile_pattern(pattern);

        Self {
            root: root.as_ref(),
            components,
        }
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
        for (name, _) in read_dir(&current.to_path(self.root))? {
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
            for (name, file_type) in read_dir(&dir.to_path(self.root))? {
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
        match fs::symlink_metadata(path.to_path(self.root)) {
            Ok(..) => Ok(true),
            Err(e) if is_missing(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// The entries of the directory at `path` sorted by name, which are none if it
/// is not a directory. Names which are not UTF-8 are left out.
fn read_dir(path: &Path) -> io::Result<Vec<(String, FileType)>> {
    let dir = match fs::read_dir(path) {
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
                        path = path.join(normal);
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
    Normal(&'a str),
    /// Normal component, compiled into a fragment.
    Fragment(Fragment<'a>),
    /// `**` component, which keeps expanding.
    StarStar,
}

fn compile_pattern<P>(pattern: &P) -> Vec<Component<'_>>
where
    P: ?Sized + AsRef<RelativePath>,
{
    let pattern = pattern.as_ref();

    let mut output = Vec::new();

    for c in pattern.components() {
        output.push(match c {
            relative_path::Component::CurDir => continue,
            relative_path::Component::ParentDir => Component::ParentDir,
            relative_path::Component::Normal("**") => Component::StarStar,
            relative_path::Component::Normal(normal) => {
                let fragment = Fragment::parse(normal);

                if let Some(normal) = fragment.as_literal() {
                    Component::Normal(normal)
                } else {
                    Component::Fragment(fragment)
                }
            }
        });
    }

    output
}

#[derive(Debug, Clone, Copy)]
enum Part<'a> {
    Star,
    Literal(&'a str),
}

/// A match fragment.
#[derive(Debug, Clone)]
pub(crate) struct Fragment<'a> {
    parts: Box<[Part<'a>]>,
}

impl<'a> Fragment<'a> {
    pub(crate) fn parse(mut string: &'a str) -> Fragment<'a> {
        let mut parts = Vec::new();
        // Prevent to wildcards in a row.
        let mut star = true;

        while let Some(n) = string.find('*') {
            if n > 0 {
                parts.push(Part::Literal(&string[..n]));
                star = true;
            }

            if mem::take(&mut star) {
                parts.push(Part::Star);
            }

            string = &string[n + '*'.len_utf8()..];
        }

        if !string.is_empty() {
            parts.push(Part::Literal(string));
        }

        Fragment {
            parts: parts.into_boxed_slice(),
        }
    }

    /// Test if the given string matches the current fragment.
    pub(crate) fn is_match(&self, mut string: &str) -> bool {
        let mut parts = self.as_parts();
        // The parts after the last wildcard, and the string they were last
        // tried on.
        let mut retry = None;

        loop {
            match parts {
                [Part::Star] => return true,
                [Part::Star, rest @ ..] => {
                    retry = Some((rest, string));
                    parts = rest;
                    continue;
                }
                [Part::Literal(literal), rest @ ..] => {
                    if let Some(remainder) = string.strip_prefix(literal) {
                        string = remainder;
                        parts = rest;
                        continue;
                    }
                }
                [] => {
                    if string.is_empty() {
                        return true;
                    }
                }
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

    /// Get parts of the fragment.
    fn as_parts(&self) -> &[Part<'a>] {
        &self.parts
    }

    /// Treat the fragment as a single normal component.
    fn as_literal(&self) -> Option<&'a str> {
        if let [Part::Literal(one)] = self.as_parts() {
            Some(one)
        } else {
            None
        }
    }
}
