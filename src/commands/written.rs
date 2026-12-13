//! What steps write to files such as `$GITHUB_ENV`.

use crate::error::{Message, Result};
use crate::rstr::{RString, Secrets};

/// Parse what is written to `$GITHUB_ENV` and `$GITHUB_OUTPUT`, where every
/// entry is one of:
///
/// ```text
/// KEY=value
/// KEY<<DELIMITER
/// any number of lines
/// DELIMITER
/// ```
///
/// Lines only end with `\r\n` if `crlf` is set, and otherwise the `\r` is part
/// of the value.
pub(super) fn parse_key_values(
    contents: &str,
    crlf: bool,
    secrets: &Secrets,
) -> Result<Vec<(String, RString)>> {
    let mut out = Vec::new();
    let mut rest = contents;

    while let Some(line) = next_line(&mut rest, crlf) {
        if line.is_empty() {
            continue;
        }

        // A value may contain `<<`, and a delimiter may contain `=`.
        let (key, value) = match (line.split_once('='), line.split_once("<<")) {
            (Some((key, value)), Some((other, _))) if key.len() < other.len() => (key, value),
            (_, Some((key, delimiter))) if !delimiter.is_empty() => {
                (key, until(&mut rest, delimiter, crlf, secrets)?)
            }
            (Some((key, value)), None) => (key, value),
            _ => ("", ""),
        };

        if key.is_empty() {
            return Err(Message::InvalidKeyValueLine {
                line: secrets.redact(line).to_string(),
            }
            .into());
        }

        out.push((key.to_owned(), secrets.redact(value)));
    }

    Ok(out)
}

/// Parse what is written to `$GITHUB_PATH`, which is one path per line.
pub(super) fn parse_paths(contents: &str) -> Vec<String> {
    let lines = contents.lines().filter(|line| !line.is_empty());
    lines.map(str::to_owned).collect()
}

/// Take everything up to the line which is only the delimiter.
fn until<'a>(
    rest: &mut &'a str,
    delimiter: &str,
    crlf: bool,
    secrets: &Secrets,
) -> Result<&'a str> {
    let start = *rest;

    loop {
        let len = start.len().saturating_sub(rest.len());

        let Some(line) = next_line(rest, crlf) else {
            return Err(Message::MissingDelimiter {
                delimiter: secrets.redact(delimiter).to_string(),
            }
            .into());
        };

        if line == delimiter {
            let value = start.get(..len).unwrap_or_default();
            return Ok(value.strip_suffix('\n').map_or(value, |v| trim_cr(v, crlf)));
        }
    }
}

/// Take the next line without what ends it.
fn next_line<'a>(rest: &mut &'a str, crlf: bool) -> Option<&'a str> {
    if rest.is_empty() {
        return None;
    }

    let Some((line, tail)) = rest.split_once('\n') else {
        return Some(std::mem::take(rest));
    };

    *rest = tail;
    Some(trim_cr(line, crlf))
}

fn trim_cr(line: &str, crlf: bool) -> &str {
    line.strip_suffix('\r').filter(|_| crlf).unwrap_or(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(contents: &str, crlf: bool) -> Result<Vec<(String, String)>, String> {
        let mut secrets = Secrets::default();
        secrets.insert("hunter2");

        let values = parse_key_values(contents, crlf, &secrets).map_err(|e| e.to_string())?;
        let values = values.into_iter();
        Ok(values.map(|(k, v)| (k, v.to_string())).collect())
    }

    fn assert_parsed(contents: &str, crlf: bool, expected: &[(&str, &str)]) {
        let expected = expected.iter();
        let expected = expected.map(|&(k, v)| (k.to_owned(), v.to_owned()));
        assert_eq!(
            parse(contents, crlf),
            Ok(expected.collect()),
            "{contents:?}"
        );
    }

    #[test]
    fn values_are_kept_as_they_are() {
        assert_parsed("", false, &[]);
        assert_parsed("\n\nA=\nB= b c \n", false, &[("A", ""), ("B", " b c ")]);
        assert_parsed("A=b=c\nA=b<<c", false, &[("A", "b=c"), ("A", "b<<c")]);
    }

    #[test]
    fn values_of_several_lines() {
        assert_parsed(
            "A<<EOF\nb=c\n\n EOF\nD<<E\nEOF\nF=g\n",
            false,
            &[("A", "b=c\n\n EOF\nD<<E"), ("F", "g")],
        );

        assert_parsed("A<<EOF\nEOF\nB=c", false, &[("A", ""), ("B", "c")]);
        assert_parsed("A<<EOF\n\nEOF", false, &[("A", "")]);
        assert_parsed("A<<EOF\n\n\nEOF", false, &[("A", "\n")]);
        assert_parsed("A<<b=c\nd\nb=c\n", false, &[("A", "d")]);
    }

    #[test]
    fn carriage_returns_end_lines_if_asked_for() {
        let contents = "A=b\r\nC<<EOF\r\nd\r\ne\r\nEOF\r\n";
        assert_parsed(contents, true, &[("A", "b"), ("C", "d\r\ne")]);

        // The delimiter ends with one as well.
        assert_parsed(contents, false, &[("A", "b\r"), ("C", "d\r\ne\r")]);
        assert_eq!(parse_paths("/a b \r\n\n/c\n"), ["/a b ", "/c"]);
    }

    #[test]
    fn anything_else_is_an_error_without_secrets() {
        for (contents, got) in [
            ("A=b\nhunter2 c\n", "***"),
            ("=hunter2", "=***"),
            ("<<EOF\nEOF\n", "<<EOF"),
            ("A<<\nb\n", "A<<"),
            (" ", " "),
        ] {
            let error = parse(contents, false).unwrap_err();
            assert!(error.contains(got), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }

        for contents in ["A<<EOF", "A<<EOF\nb\n", "A<<EOF\nb\nEOF \n"] {
            let error = parse(contents, false).unwrap_err();
            assert_eq!(error, "Missing the delimiter `EOF`", "{contents:?}");
        }
    }
}
