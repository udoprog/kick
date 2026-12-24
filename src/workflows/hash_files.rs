#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use regex::RegexBuilder;
use sha2::{Digest, Sha256};

use crate::error::{Context, Message, Result};

const FOLLOW: &str = "--follow-symbolic-links";

/// Hash the files in `workspace` which match the patterns like GitHub does,
/// which is the hash of the hash of each file. It is empty without any.
///
/// Patterns can start with the path of the workspace, also as `seen` by
/// expressions.
pub(super) fn hash_files(workspace: &Path, seen: Option<&str>, args: &[String]) -> Result<String> {
    let workspace_text = workspace.to_string_lossy();
    let roots = [Some(&*workspace_text), seen];
    let roots = roots.into_iter().flatten().collect::<Vec<_>>();
    let patterns = Patterns::parse(&roots, args)?;

    let mut hash = Sha256::new();
    let mut is_empty = true;

    patterns.walk(workspace, &mut |path| {
        hash.update(hash_file(path)?);
        is_empty = false;
        Ok(())
    })?;

    if is_empty {
        return Ok(String::new());
    }

    let mut hex = String::new();

    for byte in hash.finalize() {
        // NB: Writing to a string never fails.
        _ = write!(hex, "{byte:02x}");
    }

    Ok(hex)
}

#[allow(
    clippy::disallowed_methods,
    reason = "the steps of a workflow write the files"
)]
fn hash_file(path: &Path) -> Result<[u8; 32]> {
    struct Hasher(Sha256);

    impl io::Write for Hasher {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut hasher = Hasher(Sha256::new());
    let mut file = fs::File::open(path).with_context(|| Message::OpeningFile(path.to_owned()))?;
    io::copy(&mut file, &mut hasher).with_context(|| Message::ReadingFile(path.to_owned()))?;
    Ok(hasher.0.finalize().into())
}

/// The patterns given to `hashFiles`, where later ones win over earlier ones.
struct Patterns {
    patterns: Vec<Pattern>,
    /// Whether to follow symbolic links to directories.
    follow: bool,
}

impl Patterns {
    fn parse(roots: &[&str], args: &[String]) -> Result<Self> {
        let mut args = args;
        let mut follow = false;

        if let [first, rest @ ..] = args
            && first.starts_with("--")
        {
            if !first.eq_ignore_ascii_case(FOLLOW) {
                return Err(Message::WorkflowHashFilesOption {
                    option: first.clone(),
                }
                .into());
            }

            follow = true;
            args = rest;
        }

        let lines = args.iter().flat_map(|arg| arg.lines()).map(str::trim);
        let lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
        let patterns = lines.map(|line| Pattern::parse(roots, line));

        Ok(Self {
            patterns: patterns.collect::<Result<_>>()?,
            follow,
        })
    }

    /// Test if a file is matched.
    fn is_match(&self, names: &[String]) -> bool {
        let mut is_match = false;

        for pattern in &self.patterns {
            if is_match == pattern.negate && pattern.is_match(names) {
                is_match = !pattern.negate;
            }
        }

        is_match
    }

    /// Test if there might be something in a directory which is matched.
    fn is_match_in(&self, names: &[String]) -> bool {
        let mut patterns = self.patterns.iter().filter(|pattern| !pattern.negate);
        patterns.any(|pattern| is_match_in(&pattern.segments, names))
    }

    /// Where to look for files, in order. The order is part of the hash.
    fn starts(&self) -> Vec<Vec<String>> {
        let patterns = self.patterns.iter().filter(|pattern| !pattern.negate);
        let all = patterns.map(Pattern::start).collect::<Vec<_>>();
        let mut starts = Vec::new();

        for start in &all {
            let is_inside = |other: &Vec<String>| other != start && start.starts_with(other);

            if !starts.contains(start) && !all.iter().any(is_inside) {
                starts.push(start.clone());
            }
        }

        starts
    }

    /// Call `found` with every file which is matched.
    fn walk(&self, root: &Path, found: &mut dyn FnMut(&Path) -> Result<()>) -> Result<()> {
        for mut names in self.starts() {
            let mut path = root.to_owned();
            path.extend(&names);
            self.visit(&path, &mut names, &mut Vec::new(), found)?;
        }

        Ok(())
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "the steps of a workflow write the files"
    )]
    fn visit(
        &self,
        path: &Path,
        names: &mut Vec<String>,
        parents: &mut Vec<PathBuf>,
        found: &mut dyn FnMut(&Path) -> Result<()>,
    ) -> Result<()> {
        let is_match = self.is_match(names);
        let is_match_in = self.is_match_in(names);

        if !is_match && !is_match_in {
            return Ok(());
        }

        let metadata = if self.follow {
            fs::metadata(path)
        } else {
            fs::symlink_metadata(path)
        };

        let metadata = match metadata {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(error) => {
                return Err(error).with_context(|| Message::ReadingMetadata(path.to_owned()));
            }
        };

        if !metadata.is_dir() {
            // A link to a directory which isn't followed is not a file.
            if is_match && !path.is_dir() {
                found(path)?;
            }

            return Ok(());
        }

        if !is_match_in {
            return Ok(());
        }

        if self.follow {
            let real = path
                .canonicalize()
                .with_context(|| Message::CanonicalizingPath(path.to_owned()))?;

            // The link leads back to a directory it is in.
            if parents.contains(&real) {
                return Ok(());
            }

            parents.push(real);
        }

        let listing = || Message::ListingDir(path.to_owned());
        let entries = fs::read_dir(path).with_context(listing)?;

        let entries = entries.map(|entry| Ok(entry.with_context(listing)?.file_name()));
        let mut entries = entries.collect::<Result<Vec<_>>>()?;
        entries.sort();

        for name in entries {
            names.push(name.to_string_lossy().into_owned());
            self.visit(&path.join(&name), names, parents, found)?;
            names.pop();
        }

        if self.follow {
            parents.pop();
        }

        Ok(())
    }
}

struct Pattern {
    /// Whether it leaves out what it matches.
    negate: bool,
    /// Whether it only matches directories, and so what is in them.
    is_directory: bool,
    segments: Vec<Segment>,
}

impl Pattern {
    fn parse(roots: &[&str], line: &str) -> Result<Self> {
        let mut source = line;
        let mut negate = false;

        while let Some(rest) = source.strip_prefix('!') {
            negate = !negate;
            source = rest.trim();
        }

        let slashes = |path: &str| {
            if cfg!(windows) {
                path.replace('\\', "/")
            } else {
                path.to_owned()
            }
        };

        let source = slashes(source);

        let in_root = roots.iter().find_map(|root| {
            let rest = source.strip_prefix(slashes(root).trim_end_matches('/'))?;
            (rest.is_empty() || rest.starts_with('/')).then_some(rest)
        });

        // As documented, a pattern which starts with a slash is also relative
        // to the repository.
        let path = in_root.unwrap_or(&source);
        let path = path.strip_prefix("./").unwrap_or(path);
        let path = if path == "." { "" } else { path };

        let mut segments = Vec::new();

        for segment in path.split('/').filter(|segment| !segment.is_empty()) {
            if matches!(segment, "." | "..") {
                return Err(Message::WorkflowHashFilesRelative {
                    pattern: line.to_owned(),
                }
                .into());
            }

            segments.push(Segment::parse(segment));
        }

        Ok(Self {
            negate,
            is_directory: path.ends_with('/'),
            segments,
        })
    }

    /// The directories which lead up to the first wildcard.
    fn start(&self) -> Vec<String> {
        let names = self.segments.iter().map_while(|segment| match segment {
            Segment::Literal(name) => Some(name.clone()),
            _ => None,
        });

        names.collect()
    }

    fn is_match(&self, names: &[String]) -> bool {
        is_match(&self.segments, names, self.is_directory)
    }
}

/// Test if the segments match the names, or a directory which leads to them.
fn is_match(segments: &[Segment], names: &[String], is_directory: bool) -> bool {
    match segments {
        [] => !is_directory || !names.is_empty(),
        [Segment::Any, segments @ ..] => {
            let mut tails = (0..=names.len()).filter_map(|n| names.get(n..));
            tails.any(|names| is_match(segments, names, is_directory))
        }
        [segment, segments @ ..] => names.split_first().is_some_and(|(name, names)| {
            segment.is_match(name) && is_match(segments, names, is_directory)
        }),
    }
}

/// Test if the segments might match something in the directory `names`.
fn is_match_in(segments: &[Segment], names: &[String]) -> bool {
    match (segments, names) {
        ([], _) | (_, []) | ([Segment::Any, ..], _) => true,
        ([segment, segments @ ..], [name, names @ ..]) => {
            segment.is_match(name) && is_match_in(segments, names)
        }
    }
}

enum Segment {
    /// Any number of directories.
    Any,
    Literal(String),
    Wildcard(regex::Regex),
}

impl Segment {
    fn parse(source: &str) -> Self {
        if source == "**" {
            return Self::Any;
        }

        let mut literal = String::new();
        let mut is_literal = true;
        let mut regex = String::from("^");
        let mut it = source.chars();

        while let Some(c) = it.next() {
            let class = if c == '[' {
                parse_class(it.as_str())
            } else {
                None
            };

            let c = match (c, class) {
                (_, Some((class, rest))) => {
                    regex.push_str(&class);
                    is_literal = false;
                    it = rest.chars();
                    continue;
                }
                ('*' | '?', _) => {
                    regex.push_str(if c == '*' { ".*" } else { "." });
                    is_literal = false;
                    continue;
                }
                ('\\', _) if !cfg!(windows) => it.next().unwrap_or(c),
                (c, _) => c,
            };

            literal.push(c);
            regex.push_str(&regex::escape(c.encode_utf8(&mut [0; 4])));
        }

        if is_literal {
            return Self::Literal(literal);
        }

        regex.push('$');

        let regex = RegexBuilder::new(&regex)
            .case_insensitive(cfg!(windows))
            .dot_matches_new_line(true)
            .build();

        // Such as `[z-a]`, which can't match anything but itself.
        regex.map_or_else(|_| Self::Literal(source.to_owned()), Self::Wildcard)
    }

    fn is_match(&self, name: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Literal(literal) if cfg!(windows) => {
                literal.to_lowercase() == name.to_lowercase()
            }
            Self::Literal(literal) => literal == name,
            Self::Wildcard(regex) => regex.is_match(name),
        }
    }
}

/// Parse a set of characters after its `[` into a regular expression, returning
/// what comes after it.
fn parse_class(source: &str) -> Option<(String, &str)> {
    let body = source.strip_prefix(['!', '^']);
    let mut class = String::from(if body.is_some() { "[^" } else { "[" });
    let mut it = body.unwrap_or(source).chars();
    let mut is_first = true;

    loop {
        let mut c = it.next()?;

        if c == ']' && !is_first {
            class.push(']');
            return Some((class, it.as_str()));
        }

        let is_range = c == '-';

        if c == '\\' && !cfg!(windows) {
            c = it.next()?;
        }

        if c.is_ascii_punctuation() && !is_range {
            class.push('\\');
        }

        class.push(c);
        is_first = false;
    }
}
