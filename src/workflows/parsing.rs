use Syntax::{Eof, Whitespace};
use anyhow::Result;
use syntree::{Builder, Error};

use super::Syntax;
use super::lexer::{Lexer, Token};

/// Parser and lexer baked into one.
pub(super) struct Parser<'a> {
    lexer: Lexer<'a>,
    pub(super) tree: Builder<Syntax>,
    // One token of lookahead.
    buf: Option<Token>,
}

impl<'a> Parser<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        Self {
            lexer: Lexer::new(source),
            tree: Builder::new(),
            buf: None,
        }
    }

    /// Peek the next token.
    pub(super) fn peek(&mut self) -> Result<Token, Error> {
        // Fill up buffer.
        self.fill()?;

        if let Some(tok) = self.buf {
            return Ok(tok);
        }

        Ok(Token {
            len: 0,
            syntax: Eof,
        })
    }

    /// Test if the parser is currently at EOF.
    pub(super) fn is_eof(&mut self) -> Result<bool, Error> {
        Ok(self.peek()?.syntax == Eof)
    }

    /// Try to eat the given sequence of syntax as the given node `what`.
    pub(super) fn eat(&mut self, what: Syntax) -> Result<bool, Error> {
        if self.peek()?.syntax != what {
            return Ok(false);
        }

        let tok = self.step()?;
        self.tree.token(tok.syntax, tok.len)?;
        Ok(true)
    }

    /// Consume a token.
    pub(super) fn token(&mut self) -> Result<(), Error> {
        let tok = self.step()?;
        self.tree.token(tok.syntax, tok.len)?;
        Ok(())
    }

    /// Bump the current input as the given syntax.
    pub(super) fn bump(&mut self, what: Syntax) -> Result<(), Error> {
        let tok = self.step()?;
        self.tree.open(what)?;
        self.tree.token(tok.syntax, tok.len)?;
        self.tree.close()?;
        Ok(())
    }

    /// Advance until one of `any` matches.
    pub(super) fn advance_until<C>(&mut self, mut c: C) -> Result<(), Error>
    where
        C: FnMut(Syntax) -> bool,
    {
        // Consume until we see another Number (or EOF) for some primitive
        // error recovery.
        loop {
            let t = self.peek()?;

            if t.syntax == Eof || c(t.syntax) {
                break;
            }

            self.tree.token(t.syntax, t.len)?;
            self.step()?;
        }

        Ok(())
    }

    /// Consume the head token.
    pub(super) fn step(&mut self) -> Result<Token, Error> {
        let tok = self.peek()?;
        self.buf.take();
        Ok(tok)
    }

    fn fill(&mut self) -> Result<(), Error> {
        while self.buf.is_none() {
            let tok = self.lexer.next();

            if tok.syntax == Eof {
                break;
            };

            // Consume whitespace transparently.
            if matches!(tok.syntax, Whitespace) {
                self.tree.token(tok.syntax, tok.len)?;
                continue;
            }

            self.buf = Some(tok);
        }

        Ok(())
    }
}
