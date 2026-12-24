mod hints;
mod message;

use std::char::DecodeUtf16Error;
use std::fmt;
use std::io;
use std::num::ParseIntError;
use std::str::Utf8Error;
use std::string::FromUtf8Error;
use std::sync::Arc;

pub(crate) use because::Context;

pub(crate) use self::message::Message;

/// Result type used across `kick`.
pub(crate) type Result<T, E = Error> = std::result::Result<T, E>;

/// Typed error returned across `kick`.
#[derive(because::Error)]
pub(crate) struct Error {
    #[error(boxed)]
    message: Box<Message>,
    source: Option<Box<Source>>,
}

impl Error {
    /// Construct an error with a message and no underlying source.
    pub(crate) fn new(message: Message) -> Self {
        Self {
            message: Box::new(message),
            source: None,
        }
    }

    /// Construct an error with a message and what caused it.
    pub(crate) fn with_source(message: Message, source: impl Into<Source>) -> Self {
        Self {
            message: Box::new(message),
            source: Some(Box::new(source.into())),
        }
    }

    /// The outermost typed message of this error.
    pub(crate) fn message(&self) -> &Message {
        &self.message
    }

    /// The immediate typed source of this error, if any.
    #[allow(dead_code)]
    pub(crate) fn source_kind(&self) -> Option<&Source> {
        self.source.as_deref()
    }

    /// Iterate over every typed [`Message`] in the nested [`Error`] chain,
    /// starting with `self`.
    pub(crate) fn messages(&self) -> impl Iterator<Item = &Message> {
        let mut next = Some(self);

        std::iter::from_fn(move || {
            let current = next?;
            next = next_error(current);
            Some(current.message())
        })
    }

    /// The innermost non-[`Error`] [`Source`] in the chain, if any.
    pub(crate) fn leaf_source(&self) -> Option<&Source> {
        let mut current = self;

        loop {
            match current.source.as_deref() {
                Some(Source::Error(inner)) => current = inner,
                Some(Source::Shared(shared)) => current = shared.0.as_ref(),
                other => return other,
            }
        }
    }

    /// Whether this failure has already been rendered cleanly to the user, so
    /// callers should record the failure without logging a duplicate `ERROR`
    /// line.
    pub(crate) fn is_reported(&self) -> bool {
        let mut next = Some(self);

        while let Some(error) = next {
            match error.message() {
                Message::ReportedPublishSkipped { .. }
                | Message::ReportedStatus { .. }
                | Message::ReportedStepStatus { .. }
                | Message::ReportedCommandError { .. } => return true,
                // NB: The step which failed shows its status and what the
                // command printed, so only a cause beyond that is news.
                Message::DeployStepFailed { .. } | Message::DeployFailedAtEnd { .. }
                    if error.source.is_none() =>
                {
                    return true;
                }
                _ => {}
            }

            next = next_error(error);
        }

        false
    }

    /// Iterate over every `std::error::Error` in the chain, starting with `self`.
    pub(crate) fn chain(&self) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
        let mut next: Option<&(dyn std::error::Error + 'static)> = Some(self);

        std::iter::from_fn(move || {
            let current = next?;
            next = current.source();
            Some(current)
        })
    }

    /// Return the innermost error in the chain.
    #[allow(dead_code)]
    pub(crate) fn root_cause(&self) -> &(dyn std::error::Error + 'static) {
        self.chain().last().unwrap_or(self)
    }

    /// Format the full error chain on one line (`outer: inner: innermost`).
    pub(crate) fn display_chain(&self) -> DisplayChain<'_> {
        DisplayChain(self)
    }

    /// Derive actionable hints from the typed messages and causes in this error.
    pub(crate) fn hints(&self) -> Vec<String> {
        hints::collect_hints(self)
    }

    /// The plain error report with causes and hints.
    #[cfg(test)]
    pub(crate) fn report(&self) -> String {
        let mut out = Vec::new();
        self.write_report(&mut out, false).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// Write a formatted error report with causes and hints.
    #[cfg(test)]
    pub(crate) fn write_report(&self, out: &mut impl io::Write, colored: bool) -> io::Result<()> {
        if colored {
            write!(out, "\x1b[1;31mError:\x1b[0m ")?;
        } else {
            write!(out, "Error: ")?;
        }
        writeln!(out, "{self}")?;

        let causes: Vec<&(dyn std::error::Error + 'static)> = self.chain().skip(1).collect();

        if !causes.is_empty() {
            writeln!(out)?;

            if colored {
                writeln!(out, "\x1b[90mCaused by:\x1b[0m")?;
            } else {
                writeln!(out, "Caused by:")?;
            }

            if causes.len() == 1 {
                writeln!(out, "    {}", causes[0])?;
            } else {
                for (index, cause) in causes.iter().enumerate() {
                    writeln!(out, "    {index}: {cause}")?;
                }
            }
        }

        let hints = self.hints();

        if !hints.is_empty() {
            writeln!(out)?;

            for hint in hints {
                if colored {
                    write!(out, "\x1b[1;34mHint:\x1b[0m ")?;
                } else {
                    write!(out, "Hint: ")?;
                }
                writeln!(out, "{hint}")?;
            }
        }

        Ok(())
    }
}

/// How fanfare is to tell kick's errors: with their hints, and only those for
/// failures which kick already showed.
pub(crate) fn errors() -> fanfare::Errors {
    fanfare::Errors::new().on(|error: &Error, report| {
        for hint in error.hints() {
            report.hint(hint);
        }

        if error.is_reported() {
            report.already_shown();
        }
    })
}

/// Formats an [`Error`] and all its causes separated by `": "`.
pub(crate) struct DisplayChain<'a>(&'a Error);

impl fmt::Display for DisplayChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut iter = self.0.chain();

        if let Some(first) = iter.next() {
            write!(f, "{first}")?;
        }

        for cause in iter {
            write!(f, ": {cause}")?;
        }

        Ok(())
    }
}

fn next_error(error: &Error) -> Option<&Error> {
    match error.source.as_deref()? {
        Source::Error(inner) => Some(inner),
        Source::Shared(shared) => next_error(shared.0.as_ref()),
        _ => None,
    }
}

/// A cloneable [`Error`] whose underlying cause chain is shared via [`Arc`].
#[derive(Debug, Clone)]
pub(crate) struct SharedError(Arc<Error>);

impl From<Error> for SharedError {
    fn from(error: Error) -> Self {
        Self(Arc::new(error))
    }
}

impl From<SharedError> for Error {
    fn from(error: SharedError) -> Self {
        let source = error
            .0
            .source
            .is_some()
            .then(|| Box::new(Source::Shared(SharedCause(Arc::clone(&error.0)))));

        Self {
            message: error.0.message.clone(),
            source,
        }
    }
}

/// Wrapper exposing the cause of a shared [`Error`] without repeating its
/// outermost message.
#[derive(Debug, Clone)]
pub(crate) struct SharedCause(Arc<Error>);

impl fmt::Display for SharedCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(source) = std::error::Error::source(self.0.as_ref()) {
            fmt::Display::fmt(source, f)
        } else {
            Ok(())
        }
    }
}

impl std::error::Error for SharedCause {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(self.0.as_ref()).and_then(std::error::Error::source)
    }
}

/// Underlying causes wrapped by [`Error`].
#[derive(Debug, because::Source)]
pub(crate) enum Source {
    Error(Error),
    Shared(SharedCause),
    Io(io::Error),
    JoinPaths(std::env::JoinPathsError),
    Utf8(Utf8Error),
    FromUtf8(FromUtf8Error),
    DecodeUtf16(DecodeUtf16Error),
    ParseInt(ParseIntError),
    Minijinja(minijinja::Error),
    Semver(semver::Error),
    Url(url::ParseError),
    Reqwest(reqwest::Error),
    InvalidHeaderValue(reqwest::header::InvalidHeaderValue),
    MusliStorage(musli::storage::Error),
    NondestructiveToml(nondestructive::toml::Error),
    NondestructiveYaml(nondestructive::yaml::Error),
    SerdeJson(serde_json::Error),
    Persist(tempfile::PersistError),
    PersistTemp(crate::fs::PersistError),
    PathPersist(tempfile::PathPersistError),
    BstrUtf8(bstr::Utf8Error),
    WorkflowExpr(crate::workflows::ExprError),
    TokioJoin(tokio::task::JoinError),
    Gix(gix::Error),
    Dylib(dylib::Error),
    Kolli(kolli::Error),
    Zip(zip::result::ZipError),
    ZipDateTime(zip::result::DateTimeRangeError),
    RelativeFromPath(relative_path::FromPathError),
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{Context, Error, Message};

    #[test]
    fn error_is_two_pointers() {
        assert_eq!(size_of::<Error>(), 2 * size_of::<usize>());
    }

    fn not_found() -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, "No such file or directory")
    }

    fn spawning() -> Message {
        Message::Spawning {
            program: String::from("cargo"),
            command: String::from("cargo upgrade"),
        }
    }

    #[track_caller]
    fn assert_report(error: &Error, plain: &str, colored: &str) {
        for (is_colored, expected) in [(false, plain), (true, colored)] {
            let mut out = Vec::new();
            error.write_report(&mut out, is_colored).unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), expected);
        }
    }

    #[test]
    fn report_without_cause_or_hint() {
        assert_report(
            &Error::new(Message::MissingStdin),
            "Error: Missing stdin\n",
            "\x1b[1;31mError:\x1b[0m Missing stdin\n",
        );
    }

    #[test]
    fn report_with_hints_only() {
        let error = Error::new(Message::UnmatchedPathFilters {
            root: "/src".into(),
            unmatched: vec![String::from("nope")],
            repos: vec!["a".into()],
        });

        assert_report(
            &error,
            "\
Error: The `-p`/`--path` filter `nope` does not match any repo configured in `/src/Kick.toml`

Hint: `-p` takes a directory inside of a repo, or a repo path relative to `/src` which supports the wildcards `*`, `?` and `[..]`, such as `a`
Hint: use `--all` to run over every repo, or `--set` to select repos by set
",
            "\
\x1b[1;31mError:\x1b[0m The `-p`/`--path` filter `nope` does not match any repo configured in `/src/Kick.toml`

\x1b[1;34mHint:\x1b[0m `-p` takes a directory inside of a repo, or a repo path relative to `/src` which supports the wildcards `*`, `?` and `[..]`, such as `a`
\x1b[1;34mHint:\x1b[0m use `--all` to run over every repo, or `--set` to select repos by set
",
        );
    }

    #[test]
    fn report_with_one_cause() {
        let error = Err::<(), _>(io::Error::other("broken"))
            .context(Message::WaitingForCommand)
            .unwrap_err();

        assert_report(
            &error,
            "\
Error: Waiting for command

Caused by:
    broken
",
            "\
\x1b[1;31mError:\x1b[0m Waiting for command

\x1b[90mCaused by:\x1b[0m
    broken
",
        );
    }

    #[test]
    fn report_with_one_cause_and_hint() {
        let error = Err::<(), _>(not_found()).context(spawning()).unwrap_err();

        assert_report(
            &error,
            "\
Error: Spawning `cargo upgrade`

Caused by:
    No such file or directory

Hint: make sure `cargo` is installed and available on your PATH
",
            "\
\x1b[1;31mError:\x1b[0m Spawning `cargo upgrade`

\x1b[90mCaused by:\x1b[0m
    No such file or directory

\x1b[1;34mHint:\x1b[0m make sure `cargo` is installed and available on your PATH
",
        );
    }

    #[test]
    fn report_with_several_causes_and_hint() {
        let error = Err::<(), _>(not_found())
            .context(spawning())
            .context(Message::LoadingKickConfig)
            .unwrap_err();

        assert_report(
            &error,
            "\
Error: Loading kick configuration

Caused by:
    0: Spawning `cargo upgrade`
    1: No such file or directory

Hint: make sure `cargo` is installed and available on your PATH
",
            "\
\x1b[1;31mError:\x1b[0m Loading kick configuration

\x1b[90mCaused by:\x1b[0m
    0: Spawning `cargo upgrade`
    1: No such file or directory

\x1b[1;34mHint:\x1b[0m make sure `cargo` is installed and available on your PATH
",
        );
    }
}
