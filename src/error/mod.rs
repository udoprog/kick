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
        self.messages().any(|message| {
            matches!(
                message,
                Message::ReportedPublishSkipped { .. }
                    | Message::ReportedStatus { .. }
                    | Message::ReportedStepStatus { .. }
                    | Message::ReportedCommandError { .. }
            )
        })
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

    /// Write a formatted error report with causes and hints.
    #[allow(dead_code)]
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
    HandlebarsTemplate(handlebars::TemplateError),
    HandlebarsRender(handlebars::RenderError),
    Minijinja(minijinja::Error),
    Semver(semver::Error),
    Url(url::ParseError),
    Reqwest(reqwest::Error),
    InvalidHeaderValue(reqwest::header::InvalidHeaderValue),
    MusliStorage(musli::storage::Error),
    NondestructiveToml(nondestructive::toml::Error),
    NondestructiveYaml(nondestructive::yaml::Error),
    TomlDe(toml::de::Error),
    TomlSer(toml::ser::Error),
    SerdeJson(serde_json::Error),
    Persist(tempfile::PersistError),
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
    Ctrlc(ctrlc::Error),
    TracingFilter(tracing_subscriber::filter::ParseError),
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{Context, Error, Message};

    #[test]
    fn error_is_two_pointers() {
        assert_eq!(size_of::<Error>(), 2 * size_of::<usize>());
    }

    #[test]
    fn formats_report_with_causes_and_blue_hints() {
        let err: Error = Err::<(), _>(io::Error::new(
            io::ErrorKind::NotFound,
            "No such file or directory",
        ))
        .context(Message::Spawning {
            program: String::from("cargo"),
            command: String::from("cargo upgrade"),
        })
        .unwrap_err();

        let mut plain = Vec::new();
        err.write_report(&mut plain, false).unwrap();
        assert_eq!(
            String::from_utf8(plain).unwrap(),
            "\
Error: Spawning `cargo upgrade`

Caused by:
    No such file or directory

Hint: make sure `cargo` is installed and available on your PATH
"
        );

        let mut colored = Vec::new();
        err.write_report(&mut colored, true).unwrap();
        assert_eq!(
            String::from_utf8(colored).unwrap(),
            "\
\x1b[1;31mError:\x1b[0m Spawning `cargo upgrade`

\x1b[90mCaused by:\x1b[0m
    No such file or directory

\x1b[1;34mHint:\x1b[0m make sure `cargo` is installed and available on your PATH
"
        );
    }
}
