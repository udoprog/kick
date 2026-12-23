use std::array;

use super::Syntax;

use Syntax::*;

const NUL: char = '\0';

#[derive(Debug, Clone, Copy)]
pub(super) struct Token {
    pub(super) len: usize,
    pub(super) syntax: Syntax,
}

pub(super) struct Lexer<'a> {
    source: &'a str,
    cursor: usize,
    /// Whether the last token was a dot, so that a keyword is a name.
    after_dot: bool,
}

/// Test if a character ends a number.
fn is_boundary(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '(' | ')' | '[' | ']' | '}' | ',' | '.' | '!' | '<' | '>' | '=' | '&' | '|'
        )
}

impl<'a> Lexer<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        Self {
            source,
            cursor: 0,
            after_dot: false,
        }
    }

    /// Peek `N` characters of input.
    fn peek<const N: usize>(&self) -> [char; N] {
        let s = self.source.get(self.cursor..).unwrap_or_default();
        let mut it = s.chars();
        array::from_fn(move |_| it.next().unwrap_or(NUL))
    }

    /// Step over the next character.
    fn step(&mut self, n: usize) {
        let Some(string) = self.source.get(self.cursor..) else {
            return;
        };

        for c in string.chars().take(n) {
            self.cursor = self.cursor.saturating_add(c.len_utf8());
        }
    }

    /// Step over a string, where `''` is a quote in one with single quotes.
    fn string(&mut self, delim: char) -> bool {
        self.step(1);

        loop {
            match self.peek() {
                [NUL, _] => return false,
                ['\'', '\''] if delim == '\'' => self.step(2),
                [c, _] => {
                    self.step(1);

                    if c == delim {
                        return true;
                    }
                }
            }
        }
    }

    /// Consume input for as long as it matches a condition.
    fn consume_while(&mut self, cond: fn(char) -> bool) {
        loop {
            let [c] = self.peek();

            if c == NUL || !cond(c) {
                break;
            }

            self.cursor = self.cursor.saturating_add(c.len_utf8());
        }
    }

    /// Get the next token.
    pub(super) fn next(&mut self) -> Token {
        let token = self.token();

        if token.syntax != Whitespace {
            self.after_dot = token.syntax == Dot;
        }

        token
    }

    fn token(&mut self) -> Token {
        let [a, b, c] = self.peek();
        let start = self.cursor;

        let syntax = match (a, b, c) {
            (NUL, _, _) => {
                return Token {
                    len: 0,
                    syntax: Syntax::Eof,
                };
            }
            (c, _, _) if c.is_whitespace() => {
                self.consume_while(char::is_whitespace);
                Whitespace
            }
            ('*', _, _) => {
                self.step(1);
                Star
            }
            (',', _, _) => {
                self.step(1);
                Comma
            }
            ('-' | '+' | '0'..='9', _, _) | ('.', '0'..='9', _) => {
                self.step(1);
                self.consume_while(|c| c == '.' || !is_boundary(c));
                Number
            }
            ('.', _, _) => {
                self.step(1);
                Dot
            }
            ('<', '=', _) => {
                self.step(2);
                LessEqual
            }
            ('<', _, _) => {
                self.step(1);
                Less
            }
            ('>', '=', _) => {
                self.step(2);
                GreaterEqual
            }
            ('>', _, _) => {
                self.step(1);
                Greater
            }
            ('&', '&', _) => {
                self.step(2);
                And
            }
            ('|', '|', _) => {
                self.step(2);
                Or
            }
            ('=', '=', _) => {
                self.step(2);
                Eq
            }
            ('!', '=', _) => {
                self.step(2);
                Neq
            }
            ('!', _, _) => {
                self.step(1);
                Not
            }
            ('(', _, _) => {
                self.step(1);
                OpenParen
            }
            (')', _, _) => {
                self.step(1);
                CloseParen
            }
            ('[', _, _) => {
                self.step(1);
                OpenIndex
            }
            (']', _, _) => {
                self.step(1);
                CloseIndex
            }
            ('a'..='z' | 'A'..='Z' | '_', _, _) => {
                self.consume_while(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-'));

                match self.source.get(start..self.cursor).unwrap_or_default() {
                    _ if self.after_dot => Ident,
                    "true" | "false" => Bool,
                    "nan" | "NaN" | "Infinity" => Number,
                    "null" => Null,
                    _ => Ident,
                }
            }
            ('\'', _, _) => {
                if self.string('\'') {
                    SingleString
                } else {
                    Error
                }
            }
            ('\"', _, _) => {
                if self.string('"') {
                    DoubleString
                } else {
                    Error
                }
            }
            ('$', '{', '{') => {
                self.step(3);
                OpenExpr
            }
            ('}', '}', _) => {
                self.step(2);
                CloseExpr
            }
            _ => {
                self.consume_while(|c| !c.is_whitespace());
                Error
            }
        };

        let len = self.cursor.saturating_sub(start);
        Token { len, syntax }
    }
}
