//! A small Rust source parser which finds the items declared in a module file.
//!
//! It only looks at item headers and into the containers needed to find items
//! and members: inline module bodies, impl blocks, trait bodies, enum
//! variants and struct fields. Everything else is skipped as a balanced token
//! tree, and input it does not understand is skipped up to the next item.

use std::collections::HashSet;
use std::rc::Rc;

use syntree::{Builder, FlavorDefault, Node, Tree};

use super::cfg;

/// Nesting of inline modules and impl blocks beyond which bodies are skipped.
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Syntax {
    Whitespace,
    Comment,
    Ident,
    Lifetime,
    Literal,
    Punct,
    OpenParen,
    CloseParen,
    OpenBracket,
    CloseBracket,
    OpenBrace,
    CloseBrace,
    Root,
    Attribute,
    Visibility,
    Name,
    /// The name of the macro a macro invocation invokes.
    MacroName,
    /// A balanced token tree which is not looked into.
    Group,
    /// The items of an inline module, an impl block or a trait.
    Block,
    Variants,
    Variant,
    Fields,
    Field,
    ImplTrait,
    SelfType,
    UsePath,
    Rename,
    Fn,
    Struct,
    Enum,
    Union,
    Trait,
    TypeAlias,
    Const,
    Static,
    Mod,
    Impl,
    MacroRules,
    /// A declarative macro of the unstable `macro name(..) { .. }` form, as
    /// the standard library declares its built-in derive and attribute
    /// macros with.
    Macro,
    Use,
    ExternCrate,
    /// An item-position macro invocation, whose `{ .. }` body is parsed as
    /// items.
    MacroCall,
    /// Anything else, such as macro invocations.
    Other,
}

use Syntax::*;

#[derive(Debug, Clone, Copy)]
struct Tok {
    syntax: Syntax,
    start: usize,
    end: usize,
}

impl Tok {
    fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

struct Lexer<'a> {
    source: &'a str,
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn rest(&self) -> &'a str {
        self.source.get(self.pos..).unwrap_or_default()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn peek2(&self) -> Option<char> {
        self.rest().chars().nth(1)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos = self.pos.saturating_add(c.len_utf8());
        Some(c)
    }

    fn eat_while(&mut self, f: impl std::ops::Fn(char) -> bool) {
        while self.peek().is_some_and(&f) {
            self.bump();
        }
    }

    fn string(&mut self) {
        while let Some(c) = self.bump() {
            match c {
                '\\' => {
                    self.bump();
                }
                '"' => break,
                _ => {}
            }
        }
    }

    /// A raw string, positioned after the `r`.
    fn raw_string(&mut self) {
        let mut hashes = 0usize;

        while self.peek() == Some('#') {
            self.bump();
            hashes = hashes.saturating_add(1);
        }

        self.bump();

        while let Some(c) = self.bump() {
            if c == '"' {
                let rest = self.rest();
                let closing = rest
                    .len()
                    .saturating_sub(rest.trim_start_matches('#').len());

                if closing >= hashes {
                    self.pos = self.pos.saturating_add(hashes);
                    break;
                }
            }
        }
    }

    /// A character literal, positioned after the opening quote.
    fn char(&mut self) {
        while let Some(c) = self.bump() {
            match c {
                '\\' => {
                    self.bump();
                }
                '\'' | '\n' => break,
                _ => {}
            }
        }
    }

    fn block_comment(&mut self) {
        let mut depth = 1usize;

        while let Some(c) = self.bump() {
            match c {
                '/' if self.peek() == Some('*') => {
                    self.bump();
                    depth = depth.saturating_add(1);
                }
                '*' if self.peek() == Some('/') => {
                    self.bump();
                    depth = depth.saturating_sub(1);

                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }

    fn starts_raw_string(s: &str) -> bool {
        s.trim_start_matches('#').starts_with('"')
    }

    /// A literal with a prefix, positioned after the prefix character `c`.
    fn prefixed(&mut self, c: char) -> bool {
        let rest = self.rest();

        if c == 'r' {
            if Self::starts_raw_string(rest) {
                self.raw_string();
                return true;
            }

            return false;
        }

        if rest.starts_with('"') {
            self.bump();
            self.string();
            return true;
        }

        if c == 'b' && rest.starts_with('\'') {
            self.bump();
            self.char();
            return true;
        }

        if rest.strip_prefix('r').is_some_and(Self::starts_raw_string) {
            self.bump();
            self.raw_string();
            return true;
        }

        false
    }

    /// A lifetime or a character literal, positioned after the quote.
    fn quote(&mut self) -> Syntax {
        match (self.peek(), self.peek2()) {
            (Some('\\'), _) => {
                self.char();
                Literal
            }
            (Some(_), Some('\'')) => {
                self.bump();
                self.bump();
                Literal
            }
            (Some(c), _) if is_ident_start(c) => {
                self.eat_while(is_ident_continue);
                Lifetime
            }
            _ => Punct,
        }
    }

    fn next(&mut self) -> Option<Tok> {
        let start = self.pos;
        let c = self.bump()?;

        let syntax = match c {
            c if c.is_whitespace() => {
                self.eat_while(char::is_whitespace);
                Whitespace
            }
            '/' if self.peek() == Some('/') => {
                self.eat_while(|c| c != '\n');
                Comment
            }
            '/' if self.peek() == Some('*') => {
                self.bump();
                self.block_comment();
                Comment
            }
            '"' => {
                self.string();
                Literal
            }
            '\'' => self.quote(),
            'r' if self.peek() == Some('#') && self.peek2().is_some_and(is_ident_start) => {
                self.bump();
                self.eat_while(is_ident_continue);
                Ident
            }
            'b' | 'c' | 'r' if self.prefixed(c) => Literal,
            c if is_ident_start(c) => {
                self.eat_while(is_ident_continue);
                Ident
            }
            c if c.is_ascii_digit() => {
                self.eat_while(is_ident_continue);

                if self.peek() == Some('.') && self.peek2().is_some_and(|c| c.is_ascii_digit()) {
                    self.bump();
                    self.eat_while(is_ident_continue);
                }

                Literal
            }
            '(' => OpenParen,
            ')' => CloseParen,
            '[' => OpenBracket,
            ']' => CloseBracket,
            '{' => OpenBrace,
            '}' => CloseBrace,
            ':' if self.peek() == Some(':') => {
                self.bump();
                Punct
            }
            '-' | '=' if self.peek() == Some('>') => {
                self.bump();
                Punct
            }
            _ => Punct,
        };

        Some(Tok {
            syntax,
            start,
            end: self.pos,
        })
    }
}

fn is_open(syntax: Syntax) -> bool {
    matches!(syntax, OpenParen | OpenBracket | OpenBrace)
}

fn is_close(syntax: Syntax) -> bool {
    matches!(syntax, CloseParen | CloseBracket | CloseBrace)
}

type Result<T, E = syntree::Error> = std::result::Result<T, E>;

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Tok>,
    pos: usize,
    tree: Builder<Syntax>,
}

impl<'a> Parser<'a> {
    /// The `n`th significant token from the current position.
    fn nth(&self, n: usize) -> Option<Tok> {
        self.tokens
            .get(self.pos..)?
            .iter()
            .filter(|t| !matches!(t.syntax, Whitespace | Comment))
            .nth(n)
            .copied()
    }

    fn peek(&self) -> Option<Syntax> {
        Some(self.nth(0)?.syntax)
    }

    fn text(&self, tok: Tok) -> &'a str {
        self.source.get(tok.start..tok.end).unwrap_or_default()
    }

    fn nth_is(&self, n: usize, s: &str) -> bool {
        self.nth(n)
            .is_some_and(|t| matches!(t.syntax, Ident | Punct) && self.text(t) == s)
    }

    fn is(&self, s: &str) -> bool {
        self.nth_is(0, s)
    }

    fn trivia(&mut self) -> Result<()> {
        while let Some(tok) = self.tokens.get(self.pos).copied() {
            if !matches!(tok.syntax, Whitespace | Comment) {
                break;
            }

            self.tree.trivia(tok.syntax, tok.len())?;
            self.pos = self.pos.saturating_add(1);
        }

        Ok(())
    }

    fn bump(&mut self) -> Result<()> {
        self.trivia()?;

        if let Some(tok) = self.tokens.get(self.pos).copied() {
            self.tree.token(tok.syntax, tok.len())?;
            self.pos = self.pos.saturating_add(1);
        }

        Ok(())
    }

    fn open(&mut self, syntax: Syntax) -> Result<()> {
        self.trivia()?;
        self.tree.open(syntax)?;
        Ok(())
    }

    /// Skip a balanced token tree, positioned at its opening delimiter.
    fn group(&mut self) -> Result<()> {
        self.open(Group)?;
        let mut depth = 0usize;

        while let Some(syntax) = self.peek() {
            self.bump()?;

            if is_open(syntax) {
                depth = depth.saturating_add(1);
            } else if is_close(syntax) {
                depth = depth.saturating_sub(1);
            }

            if depth == 0 {
                break;
            }
        }

        self.tree.close()?;
        Ok(())
    }

    /// Skip to the end of an item, which is a `;` or a `{ .. }` block.
    fn skip_rest(&mut self) -> Result<()> {
        while let Some(syntax) = self.peek() {
            match syntax {
                OpenBrace => return self.group(),
                OpenParen | OpenBracket => self.group()?,
                syntax if is_close(syntax) => break,
                _ if self.is(";") => return self.bump(),
                _ => self.bump()?,
            }
        }

        Ok(())
    }

    /// Skip the rest of a balanced token tree, up to and including the
    /// delimiter which closes it.
    fn skip_to_close(&mut self) -> Result<()> {
        while let Some(syntax) = self.peek() {
            match syntax {
                syntax if is_open(syntax) => self.group()?,
                syntax if is_close(syntax) => return self.bump(),
                _ => self.bump()?,
            }
        }

        Ok(())
    }

    /// Skip to the end of an item which ends with a `;`.
    fn skip_to_semi(&mut self) -> Result<()> {
        while let Some(syntax) = self.peek() {
            match syntax {
                syntax if is_open(syntax) => self.group()?,
                syntax if is_close(syntax) => break,
                _ if self.is(";") => return self.bump(),
                _ => self.bump()?,
            }
        }

        Ok(())
    }

    fn name(&mut self) -> Result<()> {
        if self.peek() == Some(Ident) {
            self.open(Name)?;
            self.bump()?;
            self.tree.close()?;
        }

        Ok(())
    }

    /// An outer `#[..]` or inner `#![..]` attribute.
    fn attribute(&mut self, inner: bool) -> Result<bool> {
        let bracket = if inner {
            self.nth_is(1, "!") && self.nth(2).is_some_and(|t| t.syntax == OpenBracket)
        } else {
            self.nth(1).is_some_and(|t| t.syntax == OpenBracket)
        };

        if !self.is("#") || !bracket {
            return Ok(false);
        }

        self.open(Attribute)?;
        self.bump()?;

        if inner {
            self.bump()?;
        }

        self.group()?;
        self.tree.close()?;
        Ok(true)
    }

    fn attributes(&mut self) -> Result<()> {
        while self.attribute(false)? {}
        Ok(())
    }

    fn visibility(&mut self) -> Result<()> {
        if self.is("pub") {
            self.open(Visibility)?;
            self.bump()?;

            if self.peek() == Some(OpenParen) {
                self.group()?;
            }

            self.tree.close()?;
        }

        Ok(())
    }

    fn items(&mut self, depth: usize, block: bool) -> Result<()> {
        while let Some(syntax) = self.peek() {
            match syntax {
                CloseBrace if block => break,
                syntax if is_close(syntax) => self.bump()?,
                _ => self.item(depth)?,
            }
        }

        Ok(())
    }

    /// The items of an inline module or impl block, positioned at the `{`.
    fn block(&mut self, depth: usize) -> Result<()> {
        if depth >= MAX_DEPTH {
            return self.group();
        }

        self.open(Block)?;
        self.bump()?;
        self.items(depth.saturating_add(1), true)?;

        if self.peek() == Some(CloseBrace) {
            self.bump()?;
        }

        self.tree.close()?;
        Ok(())
    }

    fn kind(&mut self) -> Result<Syntax> {
        loop {
            let Some(tok) = self.nth(0) else {
                return Ok(Other);
            };

            if tok.syntax != Ident {
                return Ok(Other);
            }

            let kind = match self.text(tok) {
                "unsafe" | "async" | "default" | "auto" | "safe" => None,
                "extern" => {
                    self.bump()?;

                    if self.peek() == Some(Literal) {
                        self.bump()?;
                    }

                    if self.is("crate") {
                        return Ok(ExternCrate);
                    }

                    continue;
                }
                "const"
                    if ["fn", "unsafe", "async", "extern", "trait", "impl"]
                        .iter()
                        .any(|s| self.nth_is(1, s)) =>
                {
                    None
                }
                "const" => Some(Const),
                "static" => Some(Static),
                "fn" => Some(Fn),
                "struct" => Some(Struct),
                "enum" => Some(Enum),
                "trait" => Some(Trait),
                "type" => Some(TypeAlias),
                "mod" => Some(Mod),
                "impl" => Some(Impl),
                "use" => Some(Use),
                "union" if self.nth(1).is_some_and(|t| t.syntax == Ident) => Some(Union),
                "macro_rules" if self.nth_is(1, "!") => Some(MacroRules),
                "macro" if self.nth(1).is_some_and(|t| t.syntax == Ident) => Some(Macro),
                _ if self.macro_call().is_some() => Some(MacroCall),
                _ => return Ok(Other),
            };

            match kind {
                Some(kind) => return Ok(kind),
                None => self.bump()?,
            }
        }
    }

    /// The number of tokens of the path and `!` of a macro invocation, such
    /// as `path::name! { .. }` or `name!();`.
    fn macro_call(&self) -> Option<usize> {
        let mut n = 0usize;

        loop {
            if self.nth(n)?.syntax != Ident {
                return None;
            }

            if self.nth_is(n.checked_add(1)?, "::") {
                n = n.checked_add(2)?;
                continue;
            }

            let bang = n.checked_add(1)?;

            if self.nth_is(bang, "!") && is_open(self.nth(bang.checked_add(1)?)?.syntax) {
                return bang.checked_add(1);
            }

            return None;
        }
    }

    fn item(&mut self, depth: usize) -> Result<()> {
        self.trivia()?;
        let c = self.tree.checkpoint()?;

        // Inner attributes are items of their own.
        if self.attribute(true)? {
            self.tree.close_at(c, Other)?;
            return Ok(());
        }

        self.attributes()?;
        self.visibility()?;
        let kind = self.kind()?;

        match kind {
            Fn => {
                self.bump()?;
                self.name()?;
                self.skip_rest()?;
            }
            Trait => {
                self.bump()?;
                self.name()?;
                self.trait_rest(depth)?;
            }
            Struct | Union => {
                self.bump()?;
                self.name()?;
                self.struct_rest()?;
            }
            Enum => {
                self.bump()?;
                self.name()?;
                self.enum_rest()?;
            }
            Const | TypeAlias => {
                self.bump()?;
                self.name()?;
                self.skip_to_semi()?;
            }
            Static => {
                self.bump()?;

                if self.is("mut") {
                    self.bump()?;
                }

                self.name()?;
                self.skip_to_semi()?;
            }
            Mod => {
                self.bump()?;
                self.name()?;

                if self.peek() == Some(OpenBrace) {
                    self.block(depth)?;
                } else {
                    self.skip_rest()?;
                }
            }
            Impl => {
                self.bump()?;
                self.impl_rest(depth)?;
            }
            MacroRules => {
                self.bump()?;
                self.bump()?;
                self.name()?;

                if self.peek() == Some(OpenBrace)
                    && self.nth(1).is_some_and(|t| t.syntax == OpenParen)
                    && self.nth(2).is_some_and(|t| t.syntax == CloseParen)
                    && self.nth_is(3, "=>")
                    && self.nth(4).is_some_and(|t| t.syntax == OpenBrace)
                {
                    // A first rule which takes no arguments, whose expansion
                    // is parsed as items for invocations such as `name!();`.
                    for _ in 0..4 {
                        self.bump()?;
                    }

                    self.block(depth)?;
                    self.skip_to_close()?;
                } else if self.peek().is_some_and(is_open) {
                    self.group()?;
                }

                if self.is(";") {
                    self.bump()?;
                }
            }
            Macro => {
                self.bump()?;
                self.name()?;

                // The arguments of a single rule, then its body or the
                // rules.
                if self.peek() == Some(OpenParen) {
                    self.group()?;
                }

                if self.peek().is_some_and(is_open) {
                    self.group()?;
                }
            }
            Use => {
                self.bump()?;
                self.use_rest()?;
            }
            ExternCrate => {
                self.bump()?;
                self.use_rest()?;
            }
            MacroCall => {
                // The path up to its last segment, which names the macro.
                for _ in 0..self.macro_call().unwrap_or_default().saturating_sub(2) {
                    self.bump()?;
                }

                if self.peek() == Some(Ident) {
                    self.open(MacroName)?;
                    self.bump()?;
                    self.tree.close()?;
                }

                self.bump()?;

                if self.peek() == Some(OpenBrace) {
                    self.block(depth)?;
                } else {
                    self.skip_rest()?;
                }
            }
            _ => self.skip_rest()?,
        }

        self.tree.close_at(c, kind)?;
        Ok(())
    }

    /// The header and items of a trait, positioned after its name.
    fn trait_rest(&mut self, depth: usize) -> Result<()> {
        while let Some(syntax) = self.peek() {
            match syntax {
                OpenBrace => return self.block(depth),
                OpenParen | OpenBracket => self.group()?,
                syntax if is_close(syntax) => break,
                _ if self.is(";") => return self.bump(),
                _ => self.bump()?,
            }
        }

        Ok(())
    }

    fn struct_rest(&mut self) -> Result<()> {
        while let Some(syntax) = self.peek() {
            match syntax {
                OpenBrace => return self.fields(),
                OpenParen | OpenBracket => self.group()?,
                syntax if is_close(syntax) => break,
                _ if self.is(";") => return self.bump(),
                _ => self.bump()?,
            }
        }

        Ok(())
    }

    fn enum_rest(&mut self) -> Result<()> {
        while let Some(syntax) = self.peek() {
            match syntax {
                OpenBrace => return self.variants(),
                OpenParen | OpenBracket => self.group()?,
                syntax if is_close(syntax) => break,
                _ if self.is(";") => return self.bump(),
                _ => self.bump()?,
            }
        }

        Ok(())
    }

    fn fields(&mut self) -> Result<()> {
        self.open(Fields)?;
        self.bump()?;

        while let Some(syntax) = self.peek() {
            if syntax == CloseBrace {
                self.bump()?;
                break;
            }

            self.open(Field)?;
            self.attributes()?;
            self.visibility()?;
            self.name()?;

            // Commas inside generic arguments of the field type are skipped by
            // counting angle brackets.
            let mut angle = 0usize;

            while let Some(syntax) = self.peek() {
                match syntax {
                    CloseBrace => break,
                    syntax if is_open(syntax) => self.group()?,
                    _ if angle == 0 && self.is(",") => {
                        self.bump()?;
                        break;
                    }
                    _ => {
                        if self.is("<") {
                            angle = angle.saturating_add(1);
                        } else if self.is(">") {
                            angle = angle.saturating_sub(1);
                        }

                        self.bump()?;
                    }
                }
            }

            self.tree.close()?;
        }

        self.tree.close()?;
        Ok(())
    }

    fn variants(&mut self) -> Result<()> {
        self.open(Variants)?;
        self.bump()?;

        while let Some(syntax) = self.peek() {
            if syntax == CloseBrace {
                self.bump()?;
                break;
            }

            self.open(Variant)?;
            self.attributes()?;
            self.name()?;

            while let Some(syntax) = self.peek() {
                match syntax {
                    CloseBrace => break,
                    syntax if is_open(syntax) => self.group()?,
                    _ if self.is(",") => {
                        self.bump()?;
                        break;
                    }
                    _ => self.bump()?,
                }
            }

            self.tree.close()?;
        }

        self.tree.close()?;
        Ok(())
    }

    /// The header and items of an impl block, positioned after `impl`.
    fn impl_rest(&mut self, depth: usize) -> Result<()> {
        let mut angle = 0usize;

        if self.is("<") {
            while let Some(syntax) = self.peek() {
                if is_open(syntax) {
                    self.group()?;
                    continue;
                }

                if is_close(syntax) {
                    break;
                }

                if self.is("<") {
                    angle = angle.saturating_add(1);
                } else if self.is(">") {
                    angle = angle.saturating_sub(1);
                }

                self.bump()?;

                if angle == 0 {
                    break;
                }
            }
        }

        if self.is("!") {
            self.bump()?;
        }

        self.trivia()?;
        let mut c = self.tree.checkpoint()?;
        angle = 0;

        while let Some(syntax) = self.peek() {
            match syntax {
                OpenBrace => break,
                OpenParen | OpenBracket => self.group()?,
                syntax if is_close(syntax) => break,
                _ if angle == 0 && (self.is(";") || self.is("where")) => break,
                _ if angle == 0 && self.is("for") && !self.nth_is(1, "<") => {
                    self.tree.close_at(c, ImplTrait)?;
                    self.bump()?;
                    self.trivia()?;
                    c = self.tree.checkpoint()?;
                }
                _ => {
                    if self.is("<") {
                        angle = angle.saturating_add(1);
                    } else if self.is(">") {
                        angle = angle.saturating_sub(1);
                    }

                    self.bump()?;
                }
            }
        }

        self.tree.close_at(c, SelfType)?;

        while let Some(syntax) = self.peek() {
            match syntax {
                OpenBrace => return self.block(depth),
                OpenParen | OpenBracket => self.group()?,
                syntax if is_close(syntax) => break,
                _ if self.is(";") => return self.bump(),
                _ => self.bump()?,
            }
        }

        Ok(())
    }

    /// The tree of a use declaration, positioned after `use`.
    fn use_rest(&mut self) -> Result<()> {
        self.open(UsePath)?;

        while let Some(tok) = self.nth(0) {
            let path = match tok.syntax {
                Ident => self.text(tok) != "as",
                Punct => self.text(tok) == "::",
                _ => false,
            };

            if !path {
                break;
            }

            self.bump()?;
        }

        self.tree.close()?;

        if self.is("as") {
            self.bump()?;
            self.open(Rename)?;

            if self.peek() == Some(Ident) || self.is("_") {
                self.bump()?;
            }

            self.tree.close()?;
        }

        self.skip_to_semi()
    }
}

/// A parsed module file.
pub(super) struct File {
    source: String,
    tree: Tree<Syntax, FlavorDefault>,
    /// The features `#[cfg(..)]` attributes are evaluated against, if they
    /// are evaluated.
    features: Option<Rc<HashSet<String>>>,
}

type N<'a> = Node<'a, Syntax, FlavorDefault>;

/// Parse the items of a module file.
pub(super) fn parse(source: String) -> Result<File> {
    let mut lexer = Lexer {
        source: &source,
        pos: 0,
    };

    let mut tokens = Vec::new();

    while let Some(tok) = lexer.next() {
        tokens.push(tok);
    }

    let mut parser = Parser {
        source: &source,
        tokens,
        pos: 0,
        tree: Builder::new(),
    };

    parser.open(Root)?;
    parser.items(0, false)?;
    parser.tree.close()?;
    parser.trivia()?;

    let tree = parser.tree.build()?;
    Ok(File {
        source,
        tree,
        features: None,
    })
}

fn strip_raw(ident: &str) -> &str {
    ident.strip_prefix("r#").unwrap_or(ident)
}

impl File {
    /// Evaluate `#[cfg(..)]` attributes against `features`, so that items
    /// whose predicate is false are not items of the file.
    pub(super) fn with_features(self, features: Rc<HashSet<String>>) -> Self {
        Self {
            features: Some(features),
            ..self
        }
    }

    fn text(&self, node: N<'_>) -> &str {
        self.source.get(node.range()).unwrap_or_default()
    }

    fn root(&self) -> Option<Scope<'_>> {
        let node = self.tree.children().find_map(|e| e.into_node())?;
        Some(Scope { file: self, node })
    }

    /// The scope of the inline module at `path` in the file, the file itself
    /// when it is empty.
    pub(super) fn scope<S>(&self, path: &[S]) -> Option<Scope<'_>>
    where
        S: AsRef<str>,
    {
        let mut scope = self.root()?;

        for name in path {
            scope = scope.items().find_map(|item| {
                (item.kind() == Mod && item.name() == Some(name.as_ref()))
                    .then(|| item.block())
                    .flatten()
            })?;
        }

        Some(scope)
    }

    /// The items the `macro_rules!` macro `name` declared at the root of the
    /// file expands to when invoked without arguments.
    pub(super) fn macro_expansion(&self, name: &str) -> Option<Scope<'_>> {
        let node = self
            .root()?
            .items()
            .filter(|item| item.kind() == MacroRules && item.name() == Some(name))
            .find_map(|item| item.child(Block))?;

        Some(Scope { file: self, node })
    }

    /// The impl blocks for the type named `ty` anywhere in the file.
    fn impls(&self, ty: &str) -> impl Iterator<Item = Item<'_>> {
        self.tree
            .walk()
            .filter_map(|e| e.into_node())
            .filter(|node| node.value() == Impl)
            .map(|node| Item { file: self, node })
            .filter(|item| item.is_cfg_enabled())
            .filter(move |item| item.self_type() == Some(ty))
    }

    /// The members named `name` of the impl blocks for the type named `ty`
    /// anywhere in the file.
    pub(super) fn impl_members(&self, ty: &str, name: &str) -> Vec<Member> {
        let mut members = Vec::new();

        for imp in self.impls(ty) {
            imp.impl_members(name, &mut members);
        }

        members
    }
}

/// The items of a module.
#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    file: &'a File,
    node: N<'a>,
}

impl<'a> Scope<'a> {
    /// The items of the module, including those inside the bodies of
    /// item-position macro invocations, and those a macro invocation without
    /// arguments such as `name!();` expands to when `name` is a `macro_rules!`
    /// in the file whose first rule takes no arguments. Other invocations
    /// without arguments are items of their own.
    pub(super) fn items(self) -> impl Iterator<Item = Item<'a>> {
        let file = self.file;
        // The bodies being looked into, with the name of the macro each is
        // the expansion of.
        let mut stack = vec![(self.node.children(), None)];

        std::iter::from_fn(move || {
            loop {
                let (children, _) = stack.last_mut()?;

                let Some(e) = children.next() else {
                    stack.pop();
                    continue;
                };

                let Some(node) = e.into_node() else {
                    continue;
                };

                if !(Item { file, node }).is_cfg_enabled() {
                    continue;
                }

                match node.value() {
                    Group => {}
                    MacroCall => {
                        let item = Item { file, node };
                        let block = item.child(Block);

                        // Arguments in parentheses or brackets are a group.
                        let empty = block
                            .is_none_or(|b| b.children().all(|e| e.into_node().is_none()))
                            && item.child(Group).is_none_or(|g| {
                                let text = file.text(g);
                                text.get(1..text.len().saturating_sub(1))
                                    .is_none_or(|inner| inner.trim().is_empty())
                            });

                        if !empty {
                            if let Some(block) = block {
                                stack.push((block.children(), None));
                            }

                            continue;
                        }

                        let Some(name) = item.macro_name() else {
                            continue;
                        };

                        match macro_expansion(file, node, name) {
                            // A macro which invokes itself is expanded once.
                            Some(body) => {
                                if !stack.iter().any(|(_, n)| *n == Some(name)) {
                                    stack.push((body.children(), Some(name)));
                                }
                            }
                            // A macro defined elsewhere, such as in a
                            // `#[macro_use]` module, is for the caller to
                            // expand.
                            None => return Some(item),
                        }
                    }
                    _ => return Some(Item { file, node }),
                }
            }
        })
    }

    /// The members named `name` of the type `ty` declared in this scope:
    /// its variants or fields, the items of a trait, and the items of its
    /// impl blocks in the file.
    pub(super) fn members(self, ty: &str, name: &str) -> Vec<Member> {
        let mut members = Vec::new();

        for item in self.items().filter(|item| item.name() == Some(ty)) {
            match item.kind() {
                Enum if item.variants().any(|v| v == name) => members.push(Member::Variant),
                Struct | Union if item.fields().any(|(field, public)| public && field == name) => {
                    members.push(Member::Field)
                }
                Trait => {
                    let Some(block) = item.block() else {
                        continue;
                    };

                    for item in block.items().filter(|item| item.name() == Some(name)) {
                        let member = match item.kind() {
                            Fn if item.has_body() => Member::Method,
                            Fn => Member::RequiredMethod,
                            Const => Member::Const,
                            TypeAlias => Member::Type,
                            _ => continue,
                        };

                        if !members.contains(&member) {
                            members.push(member);
                        }
                    }
                }
                _ => {}
            }
        }

        for member in self.file.impl_members(ty, name) {
            if !members.contains(&member) {
                members.push(member);
            }
        }

        members
    }
}

/// A member of a type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Member {
    /// A method with a body: an inherent method, an implemented trait method
    /// or a provided method of a trait.
    Method,
    /// A method of a trait without a default body.
    RequiredMethod,
    Const,
    Type,
    Variant,
    Field,
}

/// The expansion of an argument-less invocation of the `macro_rules!` macro
/// `name` at `node`, found in the modules of the file which enclose it.
fn macro_expansion<'a>(file: &'a File, node: N<'a>, name: &str) -> Option<N<'a>> {
    node.ancestors()
        .filter(|n| matches!(n.value(), Root | Block))
        .flat_map(|n| n.children().filter_map(|e| e.into_node()))
        .filter(|&node| node.value() == MacroRules)
        .map(|node| Item { file, node })
        .filter(|item| item.name() == Some(name))
        .find_map(|item| item.child(Block))
}

/// The kind of procedural macro a function defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProcMacro<'a> {
    /// A derive macro, with the name it is used by.
    Derive(&'a str),
    /// An attribute macro, named after the function.
    Attr,
    /// A function-like macro, named after the function.
    Bang,
}

/// One path of a `use` declaration, with brace groups expanded.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct UseTree<'a> {
    /// The segments of the path. A path starting with `::` starts with a
    /// `"::"` segment.
    pub(super) path: Vec<&'a str>,
    pub(super) rename: Option<&'a str>,
    /// Whether the path ends in `*`.
    pub(super) glob: bool,
}

impl<'a> UseTree<'a> {
    /// The name the use path binds, if it binds one.
    pub(super) fn name(&self) -> Option<&'a str> {
        if self.glob {
            return None;
        }

        match self.rename {
            Some("_") => None,
            Some(rename) => Some(rename),
            None => self.path.last().copied(),
        }
    }
}

/// An item declaration.
#[derive(Clone, Copy)]
pub(super) struct Item<'a> {
    file: &'a File,
    node: N<'a>,
}

impl<'a> Item<'a> {
    fn child(self, syntax: Syntax) -> Option<N<'a>> {
        self.node
            .children()
            .filter_map(|e| e.into_node())
            .find(|n| n.value() == syntax)
    }

    fn idents(self, node: N<'a>) -> impl Iterator<Item = &'a str> {
        node.children()
            .filter_map(|e| e.into_token())
            .filter(|t| t.value() == Ident)
            .filter_map(|t| self.file.source.get(t.range()))
            .map(strip_raw)
    }

    pub(super) fn kind(self) -> Syntax {
        self.node.value()
    }

    pub(super) fn name(self) -> Option<&'a str> {
        Some(strip_raw(self.file.text(self.child(Name)?)))
    }

    /// Whether the item is visible as `pub`, without restrictions.
    pub(super) fn is_public(self) -> bool {
        self.child(Visibility)
            .is_some_and(|v| self.file.text(v) == "pub")
    }

    /// The contents of the attributes of the item.
    fn attributes(self) -> impl Iterator<Item = &'a str> {
        self.node
            .children()
            .filter_map(|e| e.into_node())
            .filter(|n| n.value() == Attribute)
            .filter_map(|n| {
                let text = self.file.text(n).strip_prefix('#')?.trim_start();
                let text = text.strip_prefix('!').unwrap_or(text).trim_start();
                Some(text.strip_prefix('[')?.strip_suffix(']')?.trim())
            })
    }

    /// The arguments of the attribute `name`, such as `(Name)` or `= ".."`,
    /// or an empty string when it has none.
    pub(super) fn attribute(self, name: &str) -> Option<&'a str> {
        self.attributes().find_map(|a| {
            let rest = a.strip_prefix(name)?;
            (!rest.starts_with(is_ident_continue)).then_some(rest.trim_start())
        })
    }

    /// Whether the `#[cfg(..)]` attributes of the item hold with the features
    /// of the file, always true when they are not evaluated.
    pub(super) fn is_cfg_enabled(self) -> bool {
        let Some(features) = &self.file.features else {
            return true;
        };

        self.attributes().all(|a| {
            a.strip_prefix("cfg")
                .map(str::trim_start)
                .filter(|args| args.starts_with('('))
                .is_none_or(|args| cfg::is_enabled(args, features))
        })
    }

    /// Whether the item carries `#[doc(no_inline)]`.
    /// Whether the item has `#[doc(inline)]`, `Some(true)`, or
    /// `#[doc(no_inline)]`, `Some(false)`.
    pub(super) fn doc_inline(self) -> Option<bool> {
        self.attributes().find_map(|a| {
            let args = a
                .strip_prefix("doc")
                .map(str::trim_start)
                .and_then(|a| a.strip_prefix('('))?;

            args.split([',', ')']).find_map(|arg| match arg.trim() {
                "inline" => Some(true),
                "no_inline" => Some(false),
                _ => None,
            })
        })
    }

    /// The name of the macro a macro invocation invokes.
    pub(super) fn macro_name(self) -> Option<&'a str> {
        Some(strip_raw(self.file.text(self.child(MacroName)?)))
    }

    pub(super) fn is_macro_use(self) -> bool {
        self.attribute("macro_use").is_some()
    }

    pub(super) fn is_macro_export(self) -> bool {
        self.attribute("macro_export").is_some()
    }

    /// The procedural macro a function defines, from its
    /// `#[proc_macro_derive(Name, ..)]`, `#[proc_macro_attribute]` or
    /// `#[proc_macro]` attribute.
    pub(super) fn proc_macro(self) -> Option<ProcMacro<'a>> {
        if let Some(args) = self.attribute("proc_macro_derive") {
            let args = args.strip_prefix('(')?;
            let end = args.find([',', ')'])?;
            let name = strip_raw(args.get(..end)?.trim());
            return (!name.is_empty()).then_some(ProcMacro::Derive(name));
        }

        if self.attribute("proc_macro_attribute").is_some() {
            return Some(ProcMacro::Attr);
        }

        if self.attribute("proc_macro").is_some() {
            return Some(ProcMacro::Bang);
        }

        None
    }

    /// The macro a `macro name(..) { .. }` item defines. Built into the
    /// compiler with `#[rustc_builtin_macro]` and taking an item, as with
    /// `macro Debug($item:item)`, it is a derive macro when its name starts
    /// in upper case and an attribute macro otherwise, as with `test`. The
    /// rest are function-like.
    pub(super) fn decl_macro(self) -> Option<ProcMacro<'a>> {
        if self.kind() != Macro {
            return None;
        }

        let args = self
            .node
            .children()
            .filter_map(|e| e.into_node())
            .find(|n| n.value() == Group)
            .map(|n| self.file.text(n))
            .unwrap_or_default();

        let takes_item = args
            .strip_prefix('(')
            .and_then(|a| a.strip_suffix(')'))
            .is_some_and(|a| {
                let a = a.split_whitespace().collect::<String>();
                a.strip_prefix('$')
                    .and_then(|a| a.split_once(':'))
                    .is_some_and(|(var, frag)| {
                        var.starts_with(is_ident_start)
                            && var.chars().all(is_ident_continue)
                            && frag == "item"
                    })
            });

        if self.attribute("rustc_builtin_macro").is_some() && takes_item {
            let name = self.name()?;

            if name.starts_with(|c: char| c.is_ascii_uppercase()) {
                return Some(ProcMacro::Derive(name));
            }

            return Some(ProcMacro::Attr);
        }

        Some(ProcMacro::Bang)
    }

    /// The value of a `#[path = ".."]` attribute.
    pub(super) fn path_attribute(self) -> Option<&'a str> {
        let value = self.attribute("path")?.strip_prefix('=')?.trim();
        value.strip_prefix('"')?.strip_suffix('"')
    }

    /// Whether a function has a `{ .. }` body, as opposed to ending in `;`.
    fn has_body(self) -> bool {
        self.node
            .children()
            .filter_map(|e| e.into_node())
            .next_back()
            .is_some_and(|n| n.value() == Group && self.file.text(n).starts_with('{'))
    }

    /// The items of an inline module, impl block or trait.
    pub(super) fn block(self) -> Option<Scope<'a>> {
        Some(Scope {
            file: self.file,
            node: self.child(Block)?,
        })
    }

    /// Add the members named `name` of an impl block to `members`: its
    /// functions and constants which are public or implement a trait, and
    /// its associated types.
    pub(super) fn impl_members(self, name: &str, members: &mut Vec<Member>) {
        let is_trait = self.child(ImplTrait).is_some();

        let Some(block) = self.block() else {
            return;
        };

        for item in block.items().filter(|item| item.name() == Some(name)) {
            let member = match item.kind() {
                Fn if is_trait || item.is_public() => Member::Method,
                Const if is_trait || item.is_public() => Member::Const,
                TypeAlias => Member::Type,
                _ => continue,
            };

            if !members.contains(&member) {
                members.push(member);
            }
        }
    }

    /// The path of the type of an impl block, such as `["crate", "ty",
    /// "Type"]` for `impl crate::ty::Type<T>`, without its generic
    /// arguments. A path starting with `::` starts with a `"::"` segment.
    pub(super) fn self_type_path(self) -> Vec<&'a str> {
        let mut path = Vec::new();

        let Some(node) = self.child(SelfType) else {
            return path;
        };

        for e in node.children() {
            let Some(token) = e.into_token() else {
                break;
            };

            let text = self.file.source.get(token.range()).unwrap_or_default();

            match token.value() {
                Ident if !matches!(text, "mut" | "dyn" | "const") => path.push(strip_raw(text)),
                Punct if text == "::" && path.is_empty() => path.push("::"),
                Punct if text == "<" => break,
                _ => {}
            }
        }

        path
    }

    /// The name of the type of an impl block.
    pub(super) fn self_type(self) -> Option<&'a str> {
        let node = self.child(SelfType)?;
        let mut name = None;

        for e in node.children() {
            let Some(token) = e.into_token() else {
                break;
            };

            let text = self.file.source.get(token.range()).unwrap_or_default();

            match token.value() {
                Ident if !matches!(text, "mut" | "dyn" | "const") => name = Some(strip_raw(text)),
                Punct if text == "<" => break,
                _ => {}
            }
        }

        name
    }

    pub(super) fn variants(self) -> impl Iterator<Item = &'a str> {
        self.members(Variants, Variant).map(|(name, _)| name)
    }

    /// The named fields of a struct or union, and whether they are public.
    pub(super) fn fields(self) -> impl Iterator<Item = (&'a str, bool)> {
        self.members(Fields, Field)
    }

    fn members(self, outer: Syntax, inner: Syntax) -> impl Iterator<Item = (&'a str, bool)> {
        self.child(outer)
            .into_iter()
            .flat_map(|n| n.children())
            .filter_map(|e| e.into_node())
            .filter(move |n| n.value() == inner)
            .filter_map(move |node| {
                let item = Item {
                    file: self.file,
                    node,
                };
                Some((item.name()?, item.is_public()))
            })
    }

    /// The paths of a use declaration, one per name it binds or glob it
    /// imports, with `{ .. }` groups expanded. An `extern crate` declaration
    /// has one path, which starts with `"::"`.
    pub(super) fn use_trees(self) -> Vec<UseTree<'a>> {
        let mut trees = Vec::new();

        let Some(use_path) = self.child(UsePath) else {
            return trees;
        };

        let mut path = Vec::new();

        // `extern crate name as alias;` names a crate, as `use ::name as
        // alias;` does, unless it is `extern crate self as alias;`.
        if self.kind() == ExternCrate {
            if self.idents(use_path).next() != Some("self") {
                path.push("::");
            }
        } else if use_path
            .children()
            .find(|e| !matches!(e.value(), Whitespace | Comment))
            .is_some_and(|e| self.file.source.get(e.range()) == Some("::"))
        {
            path.push("::");
        }

        path.extend(self.idents(use_path));

        if let Some(group) = self.child(Group) {
            self.use_group(group, &path, &mut trees);
            return trees;
        }

        let glob = self
            .node
            .children()
            .any(|e| e.value() == Punct && self.file.source.get(e.range()) == Some("*"));

        let rename = self.child(Rename).map(|n| strip_raw(self.file.text(n)));

        trees.push(UseTree { path, rename, glob });
        trees
    }

    /// Expand the `{ .. }` group of a use declaration under `prefix`. The
    /// group is a flat sequence of tokens, nested braces included.
    fn use_group(self, group: N<'a>, prefix: &[&'a str], trees: &mut Vec<UseTree<'a>>) {
        let mut path = prefix.to_vec();
        let mut rename = None;
        let mut glob = false;
        let mut after_as = false;
        // The length of the prefix of each open brace group.
        let mut stack = Vec::new();

        let mut emit = |path: &mut Vec<&'a str>,
                        rename: &mut Option<&'a str>,
                        glob: &mut bool,
                        base: usize| {
            if path.len() > base || *glob {
                let mut tree = path.clone();

                // `self` in a group names the prefix itself.
                if tree.len() == base.saturating_add(1) && tree.last() == Some(&"self") {
                    tree.pop();
                }

                trees.push(UseTree {
                    path: tree,
                    rename: rename.take(),
                    glob: std::mem::take(glob),
                });
            }

            *rename = None;
            *glob = false;
        };

        for e in group.walk() {
            let text = self.file.source.get(e.range()).unwrap_or_default();

            match e.value() {
                OpenBrace => stack.push(path.len()),
                CloseBrace => {
                    let Some(base) = stack.pop() else {
                        break;
                    };

                    emit(&mut path, &mut rename, &mut glob, base);
                    path.truncate(stack.last().copied().unwrap_or(base));
                    after_as = false;

                    if stack.is_empty() {
                        break;
                    }
                }
                Punct if text == "," => {
                    let base = stack.last().copied().unwrap_or(prefix.len());
                    emit(&mut path, &mut rename, &mut glob, base);
                    path.truncate(base);
                    after_as = false;
                }
                Punct if text == "*" => glob = true,
                Ident if text == "as" => after_as = true,
                Ident if after_as => {
                    rename = Some(strip_raw(text));
                    after_as = false;
                }
                Ident => path.push(strip_raw(text)),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
