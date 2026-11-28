//! Evaluation of `#[cfg(..)]` predicates against the features docs.rs builds
//! the documented crate with.

use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok<'a> {
    Ident(&'a str),
    Str(&'a str),
    Open,
    Close,
    Comma,
    Eq,
}

fn tokenize(s: &str) -> Option<Vec<Tok<'_>>> {
    let mut out = Vec::new();
    let mut rest = s;

    loop {
        rest = rest.trim_start();

        let Some(c) = rest.chars().next() else {
            return Some(out);
        };

        let (tok, len) = match c {
            '(' => (Tok::Open, 1),
            ')' => (Tok::Close, 1),
            ',' => (Tok::Comma, 1),
            '=' => (Tok::Eq, 1),
            '"' => {
                let end = rest.get(1..)?.find('"')?;
                (
                    Tok::Str(rest.get(1..end.checked_add(1)?)?),
                    end.checked_add(2)?,
                )
            }
            c if c.is_alphabetic() || c == '_' => {
                let end = rest
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                let ident = rest.get(..end)?;
                (Tok::Ident(ident.strip_prefix("r#").unwrap_or(ident)), end)
            }
            _ => return None,
        };

        out.push(tok);
        rest = rest.get(len..)?;
    }
}

struct Parser<'a, 'b> {
    toks: &'b [Tok<'a>],
    pos: usize,
    features: &'b HashSet<String>,
}

impl<'a> Parser<'a, '_> {
    fn peek(&self) -> Option<Tok<'a>> {
        self.toks.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<Tok<'a>> {
        let tok = self.peek()?;
        self.pos = self.pos.checked_add(1)?;
        Some(tok)
    }

    fn expect(&mut self, tok: Tok<'a>) -> Option<()> {
        (self.bump()? == tok).then_some(())
    }

    /// A comma separated list of predicates in parentheses.
    fn list(&mut self) -> Option<Vec<Option<bool>>> {
        self.expect(Tok::Open)?;
        let mut values = Vec::new();

        loop {
            if self.peek()? == Tok::Close {
                self.bump()?;
                return Some(values);
            }

            values.push(self.predicate()?);

            match self.bump()? {
                Tok::Comma => {}
                Tok::Close => return Some(values),
                _ => return None,
            }
        }
    }

    /// A predicate, `Some(None)` when its value is not known.
    fn predicate(&mut self) -> Option<Option<bool>> {
        let Tok::Ident(name) = self.bump()? else {
            return None;
        };

        match (name, self.peek()) {
            ("all", Some(Tok::Open)) => Some(all(self.list()?)),
            ("any", Some(Tok::Open)) => Some(any(self.list()?)),
            ("not", Some(Tok::Open)) => match self.list()?.as_slice() {
                [value] => Some(value.map(|v| !v)),
                _ => None,
            },
            (_, Some(Tok::Eq)) => {
                self.bump()?;

                let Tok::Str(value) = self.bump()? else {
                    return None;
                };

                Some((name == "feature").then(|| self.features.contains(value)))
            }
            ("test", _) => Some(Some(false)),
            ("docsrs", _) => Some(Some(true)),
            _ => Some(None),
        }
    }
}

fn all(values: Vec<Option<bool>>) -> Option<bool> {
    if values.contains(&Some(false)) {
        Some(false)
    } else if values.contains(&None) {
        None
    } else {
        Some(true)
    }
}

fn any(values: Vec<Option<bool>>) -> Option<bool> {
    if values.contains(&Some(true)) {
        Some(true)
    } else if values.contains(&None) {
        None
    } else {
        Some(false)
    }
}

/// Whether the arguments of a `cfg` attribute, such as `(feature = "x")`,
/// hold with `features` enabled, on docs.rs. Predicates other than features,
/// `test` (false) and `docsrs` (true) are unknown, and so is a predicate
/// which cannot be parsed: only a predicate known to be false is false.
pub(super) fn is_enabled(args: &str, features: &HashSet<String>) -> bool {
    let Some(toks) = tokenize(args) else {
        return true;
    };

    let mut parser = Parser {
        toks: &toks,
        pos: 0,
        features,
    };

    let value = match parser.list() {
        Some(values) if parser.pos == toks.len() => match values.as_slice() {
            [value] => *value,
            _ => None,
        },
        _ => None,
    };

    value != Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_predicates() {
        let features = HashSet::from(["a".to_owned(), "b".to_owned()]);

        for (args, expected) in [
            (r#"(feature = "a")"#, true),
            (r#"(feature = "c")"#, false),
            (r#"(all(feature = "a", feature = "b"))"#, true),
            (r#"(all(feature = "a", feature = "c"))"#, false),
            (r#"(any(feature = "c", feature = "b"))"#, true),
            (r#"(any(feature = "c", feature = "d"))"#, false),
            (r#"(not(feature = "a"))"#, false),
            (r#"(all(not(feature = "c"), feature = "a"))"#, true),
            ("(test)", false),
            ("(not(test))", true),
            ("(docsrs)", true),
            ("(not(docsrs))", false),
            // Other predicates are unknown, and so visible either way.
            (r#"(target_os = "windows")"#, true),
            (r#"(not(target_os = "windows"))"#, true),
            ("(not(unix))", true),
            (r#"(all(unix, feature = "c"))"#, false),
            (r#"(any(unix, feature = "c"))"#, true),
            ("(any())", false),
            ("(all())", true),
            // Unparseable predicates are visible.
            ("(feature = )", true),
            ("(not(a, b))", true),
            ("garbage", true),
        ] {
            assert_eq!(is_enabled(args, &features), expected, "{args}");
        }
    }
}
