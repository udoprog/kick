use std::borrow::Cow;
use std::fmt;

use clap::ValueEnum;

macro_rules! base {
    ($($pat:pat_param)|*) => {
        'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '=' | '/' | ',' | '.' | '+' $(| $pat)*
    }
}

#[derive(Default, Debug, Clone, Copy, ValueEnum)]
pub(crate) enum Shell {
    #[default]
    Bash,
    Powershell,
}

impl Shell {
    /// The shell which is common on this system.
    pub(crate) fn native() -> Self {
        if cfg!(windows) {
            Self::Powershell
        } else {
            Self::Bash
        }
    }

    /// Like [`Shell::escape`], but control characters other than line breaks and
    /// tabs are also written as escape sequences, so that the result can be
    /// printed.
    pub(crate) fn quote<'a>(&self, source: &'a str) -> Cow<'a, str> {
        let is_control = |c: char| c.is_control() && !matches!(c, '\n' | '\t');

        if !source.contains(is_control) {
            return self.escape(source);
        }

        let mut out = String::new();

        match *self {
            Shell::Bash => {
                out.push_str("$'");

                for c in source.chars() {
                    match c {
                        '\'' => out.push_str("\\'"),
                        '\\' => out.push_str("\\\\"),
                        c if is_control(c) => {
                            out.push_str(&format!("\\u{:04x}", u32::from(c)));
                        }
                        c => out.push(c),
                    }
                }

                out.push('\'');
            }
            Shell::Powershell => {
                for c in self.escape_string(source).chars() {
                    if is_control(c) {
                        out.push_str(&format!("$([char]{})", u32::from(c)));
                    } else {
                        out.push(c);
                    }
                }
            }
        }

        Cow::Owned(out)
    }

    /// Escape a value so that the shell reads it back as a single, literal
    /// word, leaving values which need no quoting as they are.
    pub(crate) fn escape<'a>(&self, source: &'a str) -> Cow<'a, str> {
        let plain = match *self {
            Shell::Bash => source.chars().all(|c| matches!(c, base!())),
            Shell::Powershell => source.chars().all(|c| matches!(c, base!('\\' | ':'))),
        };

        if plain && !source.is_empty() {
            return Cow::Borrowed(source);
        }

        Cow::Owned(self.escape_string(source))
    }

    /// Escape a value so that the shell reads it back as a single, literal
    /// word, always quoting it.
    pub(crate) fn escape_string(&self, source: &str) -> String {
        let mut out = String::with_capacity(source.len() + 2);

        match *self {
            Shell::Bash => {
                // NB: Nothing is special inside single quotes, so the only
                // thing which needs care is the single quote itself, which
                // closes the quotes, adds an escaped quote and reopens them.
                out.push('\'');

                for c in source.chars() {
                    match c {
                        '\'' => out.push_str("'\\''"),
                        c => out.push(c),
                    }
                }

                out.push('\'');
            }
            Shell::Powershell => {
                out.push('"');

                for c in source.chars() {
                    match c {
                        '$' => out.push_str("`$"),
                        '`' => out.push_str("``"),
                        '"' => out.push_str("`\""),
                        '\'' => out.push_str("`'"),
                        '!' => out.push_str("`!"),
                        '\n' => out.push_str("`n"),
                        '\r' => out.push_str("`r"),
                        '\t' => out.push_str("`t"),
                        c => out.push(c),
                    }
                }

                out.push('"');
            }
        }

        out
    }

    /// Test if the environment literal needs to be escaped.
    pub(crate) fn is_env_literal(&self, s: &str) -> bool {
        match *self {
            Shell::Bash => s
                .chars()
                .all(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-')),
            Shell::Powershell => s
                .chars()
                .all(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_')),
        }
    }
}

impl fmt::Display for Shell {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Shell::Bash => write!(f, "bash"),
            Shell::Powershell => write!(f, "powershell"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Shell;

    /// Values with what they are quoted as for bash and PowerShell.
    const AWKWARD: &[(&str, &str, &str)] = &[
        ("", "''", r#""""#),
        ("plain", "'plain'", r#""plain""#),
        ("a b", "'a b'", r#""a b""#),
        ("it's", r"'it'\''s'", r#""it`'s""#),
        ("'", r"''\'''", r#""`'""#),
        ("''", r"''\'''\'''", r#""`'`'""#),
        ("'quoted'", r"''\''quoted'\'''", r#""`'quoted`'""#),
        (r#""double""#, r#"'"double"'"#, r#""`"double`"""#),
        ("hi!", "'hi!'", r#""hi`!""#),
        ("!!", "'!!'", r#""`!`!""#),
        ("$HOME", "'$HOME'", r#""`$HOME""#),
        ("${HOME}", "'${HOME}'", r#""`${HOME}""#),
        ("$(echo no)", "'$(echo no)'", r#""`$(echo no)""#),
        ("`echo no`", "'`echo no`'", r#""``echo no``""#),
        (r"back\slash", r"'back\slash'", r#""back\slash""#),
        (r"\", r"'\'", r#""\""#),
        (r"trailing\", r"'trailing\'", r#""trailing\""#),
        ("new\nline", "'new\nline'", r#""new`nline""#),
        ("\n", "'\n'", r#""`n""#),
        ("tab\there", "'tab\there'", r#""tab`there""#),
        (
            "carriage\rreturn",
            "'carriage\rreturn'",
            r#""carriage`rreturn""#,
        ),
        ("glob * ? [a]", "'glob * ? [a]'", r#""glob * ? [a]""#),
        ("~", "'~'", r#""~""#),
        ("a;b|c&d<e>f", "'a;b|c&d<e>f'", r#""a;b|c&d<e>f""#),
        ("# comment", "'# comment'", r##""# comment""##),
        (
            "unicode: åäö ✓ 日本",
            "'unicode: åäö ✓ 日本'",
            r#""unicode: åäö ✓ 日本""#,
        ),
        (
            "mixed 'single' \"double\" $var `cmd` \\ ! \n\t end",
            "'mixed '\\''single'\\'' \"double\" $var `cmd` \\ ! \n\t end'",
            r#""mixed `'single`' `"double`" `$var ``cmd`` \ `! `n`t end""#,
        ),
    ];

    /// Check a value against what it is quoted as, where `escape` leaves the
    /// `plain` ones as they are.
    fn check(shell: Shell, value: &str, quoted: &str, plain: &[&str]) {
        assert_eq!(shell.escape_string(value), quoted, "{shell}: {value:?}");

        let escaped = if plain.contains(&value) {
            value
        } else {
            quoted
        };

        assert_eq!(shell.escape(value), escaped, "{shell}: {value:?}");
    }

    #[test]
    fn bash_awkward() {
        for (value, bash, _) in AWKWARD {
            check(Shell::Bash, value, bash, &["plain"]);
        }
    }

    #[test]
    fn powershell_awkward() {
        let plain = ["plain", r"back\slash", r"\", r"trailing\"];

        for (value, _, powershell) in AWKWARD {
            check(Shell::Powershell, value, powershell, &plain);
        }
    }

    #[test]
    fn bash_escape() {
        let shell = Shell::Bash;
        assert_eq!(shell.escape("plain/path-1.0"), "plain/path-1.0");
        assert_eq!(shell.escape(""), "''");
        assert_eq!(shell.escape("a b"), "'a b'");
        assert_eq!(shell.escape("it's"), r"'it'\''s'");
        assert_eq!(shell.escape("hi!"), "'hi!'");
        assert_eq!(shell.escape("$HOME"), "'$HOME'");
        assert_eq!(shell.escape("a\tb"), "'a\tb'");
        assert_eq!(shell.escape_string("plain"), "'plain'");
    }

    #[test]
    fn powershell_escape() {
        let shell = Shell::Powershell;
        assert_eq!(shell.escape(r"C:\dir\file-1.0"), r"C:\dir\file-1.0");
        assert_eq!(shell.escape(""), "\"\"");
        assert_eq!(shell.escape("a b"), "\"a b\"");
        assert_eq!(shell.escape("a`b"), "\"a``b\"");
        assert_eq!(shell.escape("$HOME"), "\"`$HOME\"");
        assert_eq!(shell.escape("say \"hi\""), "\"say `\"hi`\"\"");
        assert_eq!(shell.escape("it's"), "\"it`'s\"");
        assert_eq!(shell.escape_string("plain"), "\"plain\"");
        assert_eq!(shell.escape_string(""), "\"\"");
        assert_eq!(shell.escape_string("`"), "\"``\"");
        assert_eq!(shell.escape_string(r"C:\x"), "\"C:\\x\"");
    }
}
