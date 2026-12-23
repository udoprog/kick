//! Conversion of the handlebars templates used by configuration files without a
//! version to minijinja.
//!
//! This covers the parts of handlebars which make sense in a configuration
//! file. Anything else, such as partials, is an error.

use std::fmt::Write;
use std::mem;

use crate::error::{Error, Message, Result};
use crate::templates::quoted;
use crate::utils::{split_after, split_before};

/// Variables which are always defined in the templates that can use them.
const DEFINED: &[&str] = &[
    "badges",
    "body",
    "ci_name",
    "header_marker",
    "package",
    "random",
    "rust_versions",
    "weekly_name",
    "wordmark",
];

/// Words which cannot be used as the name of a variable in minijinja.
const RESERVED: &[&str] = &[
    "and", "else", "false", "False", "if", "in", "is", "none", "None", "not", "or", "true", "True",
];

/// What a template is a template of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Syntax {
    Text,
    /// A GitHub workflow, where `${{ .. }}` is an expression which is part of
    /// the workflow.
    Workflow,
}

/// Convert a handlebars template.
pub(crate) fn convert(source: &str, syntax: Syntax) -> Result<String> {
    let mut converter = Converter {
        source,
        before: "",
        rest: source,
        syntax,
        out: String::with_capacity(source.len()),
        blocks: Vec::new(),
    };

    converter.run().map_err(|reason| {
        Error::new(Message::ConvertingTemplate {
            line: converter.before.matches('\n').count().saturating_add(1),
            reason,
        })
    })?;

    Ok(converter.out)
}

/// An open block.
struct Block {
    /// The name of the helper, which is what closes the block.
    name: &'static str,
    /// The variable which `this` refers to inside of the block, if the block
    /// changes it.
    item: Option<String>,
    /// The name given to the item with `as |name|`.
    param: Option<String>,
}

/// A tag in the source.
struct Tag<'a> {
    /// What is inside of the delimiters.
    content: &'a str,
    /// Whether this is a `{{{ .. }}}`, which is always a value.
    is_value: bool,
    trim_start: bool,
    trim_end: bool,
    /// What comes after the tag.
    rest: &'a str,
}

struct Converter<'a> {
    source: &'a str,
    /// What comes before the tag being converted.
    before: &'a str,
    /// The source from the tag being converted.
    rest: &'a str,
    syntax: Syntax,
    out: String,
    blocks: Vec<Block>,
}

impl<'a> Converter<'a> {
    fn run(&mut self) -> Result<(), String> {
        while let Some((mut text, tag)) = split_before(self.rest, "{{") {
            self.move_to(tag)?;

            // A backslash escapes the tag, unless it is escaped itself.
            if let Some(escaped) = text.strip_suffix('\\') {
                self.text(escaped);
                text = "";

                if !escaped.ends_with('\\') {
                    let rest = tag.trim_start_matches('{');
                    self.text(tag.strip_suffix(rest).unwrap_or(tag));
                    self.move_to(rest)?;
                    continue;
                }
            }

            self.text(text);

            if self.syntax == Syntax::Workflow && text.ends_with('$') {
                let (expression, rest) = split_after(tag, "}}").ok_or("unclosed `${{`")?;
                self.out.push_str(expression);
                self.move_to(rest)?;
                continue;
            }

            let rest = if tag.starts_with("{{{{") {
                self.raw()?
            } else {
                self.tag()?
            };

            self.move_to(rest)?;
        }

        self.text(self.rest);

        if let Some(block) = self.blocks.last() {
            self.before = self.source;
            return Err(format!("missing `{{{{/{}}}}}`", block.name));
        }

        Ok(())
    }

    /// Continue with `rest`, which is the end of the source.
    fn move_to(&mut self, rest: &'a str) -> Result<(), String> {
        self.before = self
            .source
            .strip_suffix(rest)
            .ok_or("lost the position in the template")?;
        self.rest = rest;
        Ok(())
    }

    /// Write text, escaping what minijinja would treat as a tag.
    fn text(&mut self, mut text: &str) {
        if text.starts_with(['{', '%', '#']) {
            self.separate();
        }

        while let Some((before, rest)) = text.split_once('{') {
            self.out.push_str(before);

            let tag = [('{', "{{"), ('%', "{%"), ('#', "{#")]
                .into_iter()
                .find_map(|(c, open)| Some((open, rest.strip_prefix(c)?)));

            if let Some((open, rest)) = tag {
                self.separate();
                _ = write!(self.out, "{{{{ {} }}}}", quoted(open));
                text = rest;
            } else {
                self.out.push('{');
                text = rest;
            }
        }

        self.out.push_str(text);
    }

    /// Escape a brace at the end of the output, which would otherwise become
    /// part of the tag which is written next.
    fn separate(&mut self) {
        if self.out.ends_with('{') {
            self.out.pop();
            _ = write!(self.out, "{{{{ {} }}}}", quoted("{"));
        }
    }

    /// Convert the raw block at the current position, returning what comes after
    /// it.
    fn raw(&mut self) -> Result<&'a str, String> {
        let (name, rest) = self
            .rest
            .strip_prefix("{{{{")
            .and_then(|rest| rest.split_once("}}}}"))
            .ok_or("unclosed `{{{{`")?;

        if name.trim() != "raw" {
            return Err(format!("unsupported raw block `{{{{{{{{{name}}}}}}}}}`"));
        }

        let (content, close) = rest.split_once("{{{{/").ok_or("missing `{{{{/raw}}}}`")?;
        let (_, end) = close.split_once("}}}}").ok_or("unclosed `{{{{/`")?;

        // The expressions of a workflow do not have to be raw.
        let plain = content.replace("${{", "");
        let is_plain = self.syntax == Syntax::Workflow
            && !["{{", "{%", "{#"].iter().any(|tag| plain.contains(tag));

        if is_plain && !content.contains('\n') {
            self.out.push_str(content);
        } else {
            let mut content = content;
            self.separate();

            // NB: The newline after the opening tag is never kept.
            if let Some(blank) = blank_line(rest) {
                content = content.strip_prefix(blank).unwrap_or(content);

                self.out.push_str(match self.starts_line() {
                    true => "{% raw %}",
                    false => "{%+ raw %}",
                });
            } else {
                self.out.push_str("{%+ raw +%}");
            }

            self.out.push_str(content);

            if let Some(blank) = blank_line(end)
                && content
                    .rsplit_once('\n')
                    .is_some_and(|(_, line)| line.trim().is_empty())
            {
                self.out.push_str("{% endraw %}");
                return Ok(end.strip_prefix(blank).unwrap_or(end));
            }

            self.out.push_str("{%+ endraw +%}");
        }

        Ok(end)
    }

    /// Test if there is only whitespace before the current position on its line.
    fn starts_line(&self) -> bool {
        let line = self.before.rsplit('\n').next().unwrap_or(self.before);
        line.trim().is_empty()
    }

    /// Convert the tag at the current position, returning what comes after it.
    fn tag(&mut self) -> Result<&'a str, String> {
        let tag = self.read_tag()?;
        let content = tag.content.trim();

        if tag.is_value {
            return self.interpolate(&tag);
        }

        if let Some(comment) = content.strip_prefix('!') {
            let comment = comment
                .strip_prefix("--")
                .map(|c| c.strip_suffix("--").unwrap_or(c))
                .unwrap_or(comment);

            let comment = comment.trim().replace("#}", "# }");
            return Ok(self.block(&tag, "{#", &comment, "#}"));
        }

        if content.starts_with(['>', '*']) || content.starts_with("#>") || content.starts_with("#*")
        {
            return Err(format!("unsupported tag `{{{{{content}}}}}`"));
        }

        if let Some(content) = content.strip_prefix('#') {
            let statement = self.open(content)?;
            return Ok(self.block(&tag, "{%", &statement, "%}"));
        }

        if let Some(name) = content.strip_prefix('/') {
            let name = name.trim();

            let block = match self.blocks.pop() {
                Some(block) if block.name == name => block,
                _ => return Err(format!("unexpected `{{{{/{name}}}}}`")),
            };

            let statement = match block.name {
                "each" => "endfor",
                _ => "endif",
            };

            return Ok(self.block(&tag, "{%", statement, "%}"));
        }

        if content == "^" || content == "else" || content.starts_with("else ") {
            let statement = self.otherwise(content)?;
            return Ok(self.block(&tag, "{%", &statement, "%}"));
        }

        if content.starts_with('^') {
            return Err(format!("unsupported tag `{{{{{content}}}}}`"));
        }

        self.interpolate(&tag)
    }

    /// Write a value, returning what to continue with.
    fn interpolate(&mut self, tag: &Tag<'a>) -> Result<&'a str, String> {
        let expr = self.expression(tag.content)?;

        let (open, close) = match (tag.trim_start, tag.trim_end) {
            (false, false) => ("{{", "}}"),
            (true, false) => ("{{- ", "}}"),
            (false, true) => ("{{", " -}}"),
            (true, true) => ("{{- ", " -}}"),
        };

        self.separate();

        // NB: `{{-` would trim whitespace, and `{{{` start a map.
        let space = if expr.starts_with(['-', '{']) {
            " "
        } else {
            ""
        };
        _ = write!(self.out, "{open}{space}{expr}{close}");
        Ok(tag.rest)
    }

    /// Read the tag at the current position.
    fn read_tag(&self) -> Result<Tag<'a>, String> {
        let is_comment = ["{{!--", "{{~!--"].iter().any(|s| self.rest.starts_with(s));

        if is_comment {
            // NB: The dashes are part of the content.
            let (content, trim_end, rest) = [("--}}", "}}", false), ("--~}}", "~}}", true)]
                .into_iter()
                .filter_map(|(end, close, trim_end)| {
                    let (content, rest) = split_after(self.rest, end)?;
                    Some((content.strip_suffix(close)?, trim_end, rest))
                })
                .min_by_key(|(content, ..)| content.len())
                .ok_or("unclosed comment")?;

            let content = content.strip_prefix("{{").unwrap_or(content);
            let trimmed = content.trim_start_matches('~');

            return Ok(Tag {
                content: trimmed,
                is_value: false,
                trim_start: content.starts_with('~'),
                trim_end,
                rest,
            });
        }

        let (body, close, is_value) = match self.rest.strip_prefix("{{{") {
            Some(body) => (body, "}}}", true),
            None => (
                self.rest.strip_prefix("{{").unwrap_or(self.rest),
                "}}",
                false,
            ),
        };

        let is_comment = body.trim_start_matches('~').starts_with('!');

        let mut quote = None;
        let mut chars = body.chars();

        let (end, rest) = loop {
            let end = chars.as_str();
            let c = chars.next().ok_or("unclosed `{{`")?;

            match quote {
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None if matches!(c, '"' | '\'') && !is_comment => quote = Some(c),
                None => {
                    if let Some(rest) = end.strip_prefix(close) {
                        break (end, rest);
                    }
                }
            }
        };

        let content = body.strip_suffix(end).unwrap_or(body);
        let trimmed = content.strip_prefix('~');
        let trim_start = trimmed.is_some();
        let content = trimmed.unwrap_or(content);
        let trimmed = content.strip_suffix('~');

        Ok(Tag {
            trim_start,
            trim_end: trimmed.is_some(),
            is_value,
            content: trimmed.unwrap_or(content),
            rest,
        })
    }

    /// Write a block or comment, returning what to continue with.
    ///
    /// Both engines remove the whole line of a tag which is alone on it. But
    /// minijinja also removes the newline after and the indentation before a
    /// tag which is not, which has to be turned off.
    fn block(&mut self, tag: &Tag<'a>, open: &str, statement: &str, close: &str) -> &'a str {
        let blank = blank_line(tag.rest);
        let starts_line = self.starts_line();
        let is_alone = starts_line && blank.is_some();
        let is_indented = self.before.ends_with([' ', '\t']);

        let start = match () {
            () if tag.trim_start => "-",
            () if starts_line && !is_alone && is_indented => "+",
            () => "",
        };

        let end = match () {
            () if tag.trim_end => "-",
            () if !is_alone && blank == Some("") && !tag.rest.is_empty() => "+",
            () => "",
        };

        self.separate();

        let space = if statement.is_empty() { "" } else { " " };
        _ = write!(self.out, "{open}{start}{space}{statement} {end}{close}");

        // Whitespace after the tag would otherwise be kept along with the
        // newline.
        match blank {
            Some(blank) if is_alone && !tag.trim_end => {
                tag.rest.strip_prefix(blank).unwrap_or(tag.rest)
            }
            _ => tag.rest,
        }
    }

    /// Open a block, returning the statement which does.
    fn open(&mut self, content: &str) -> Result<String, String> {
        let (content, param) = match content.split_once(" as ") {
            Some((content, param)) => {
                let names = param.trim().trim_matches('|').trim();

                if names.is_empty() || names.contains(char::is_whitespace) {
                    return Err(format!("unsupported block parameters `{param}`"));
                }

                (content, Some(names.to_owned()))
            }
            None => (content, None),
        };

        let (name, arg) = content
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((content.trim(), ""));

        let (name, statement, item) = match name {
            "if" => ("if", format!("if {}", self.condition(arg)?), None),
            "unless" => {
                let mut expr = self.condition(arg)?;

                if expr.contains(' ') {
                    expr = format!("({expr})");
                }

                ("unless", format!("if not {expr}"), None)
            }
            "each" => {
                let list = self.expression(arg)?;
                let item = param.clone().unwrap_or_else(|| self.item_name(&list));
                // NB: Nothing is iterated over if the list is missing.
                let statement = match self.is_optional(arg) {
                    true => format!("for {item} in {list} | default([])"),
                    false => format!("for {item} in {list}"),
                };
                ("each", statement, Some(item))
            }
            "with" => {
                let expr = self.expression(arg)?;
                ("with", format!("if {}", self.condition(arg)?), Some(expr))
            }
            name => return Err(format!("unsupported block `{{{{#{name}}}}}`")),
        };

        self.blocks.push(Block { name, item, param });
        Ok(statement)
    }

    /// Convert an `{{else}}`.
    fn otherwise(&mut self, content: &str) -> Result<String, String> {
        let Some(mut block) = self.blocks.pop() else {
            return Err(format!("unexpected `{{{{{content}}}}}`"));
        };

        // `this` is what it was outside of the block.
        block.item = None;
        block.param = None;

        let chained = content.strip_prefix("else ").map(str::trim);

        let statement = match chained {
            None => Ok(String::from("else")),
            Some(chained) => match chained.split_once(char::is_whitespace) {
                Some(("if", arg)) if matches!(block.name, "if" | "unless") => {
                    self.condition(arg).map(|c| format!("elif {c}"))
                }
                _ => Err(format!("unsupported tag `{{{{{content}}}}}`")),
            },
        };

        self.blocks.push(block);
        statement
    }

    /// The name of the variable for the items of a list.
    fn item_name(&self, list: &str) -> String {
        let last = list.rsplit('.').next().unwrap_or_default();

        let name = match last.strip_suffix('s') {
            Some(name) if is_identifier(name) && !RESERVED.contains(&name) => name,
            _ => "item",
        };

        let is_used = |name: &str| {
            DEFINED.contains(&name) || self.blocks.iter().any(|b| b.item.as_deref() == Some(name))
        };

        let mut out = name.to_owned();
        let mut n = 2u32;

        while is_used(&out) {
            out = format!("{name}{n}");
            n = n.saturating_add(1);
        }

        out
    }

    /// Test if an argument is a variable which might not be defined.
    fn is_optional(&self, arg: &str) -> bool {
        let arg = arg.trim();

        self.blocks.iter().all(|b| b.item.is_none())
            && is_identifier(arg)
            && !RESERVED.contains(&arg)
            && !DEFINED.contains(&arg)
    }

    /// Convert an expression which is tested.
    fn condition(&self, arg: &str) -> Result<String, String> {
        let expr = self.expression(arg)?;

        // NB: Testing something undefined is an error in minijinja.
        if self.is_optional(arg) {
            return Ok(format!("{expr} is defined and {expr}"));
        }

        Ok(expr)
    }

    /// Convert an expression, which is either a value or a call to a helper.
    fn expression(&self, source: &str) -> Result<String, String> {
        let source = source.trim();
        let source = source.strip_prefix('&').unwrap_or(source);
        let tokens = tokenize(source)?;

        match &tokens[..] {
            [] => Err(String::from("expected an expression")),
            [value] => match value.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
                Some(inner) => self.expression(inner),
                None => self.value(value),
            },
            [name, args @ ..] => self.call(name, args),
        }
    }

    /// Convert a value, which is nested if it is in parentheses.
    fn value(&self, token: &str) -> Result<String, String> {
        if let Some(inner) = token.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
            let expr = self.expression(inner)?;

            return Ok(match expr.contains(' ') {
                true => format!("({expr})"),
                false => expr,
            });
        }

        if let Some(string) = token
            .strip_prefix(['"', '\''])
            .and_then(|t| t.strip_suffix(['"', '\'']))
        {
            return Ok(quoted(string));
        }

        if token == "null" {
            return Ok(String::from("none"));
        }

        if matches!(token, "true" | "false") || token.parse::<f64>().is_ok() {
            return Ok(token.to_owned());
        }

        if token.contains('=') {
            return Err(format!("unsupported argument `{token}`"));
        }

        self.path(token)
    }

    fn call(&self, name: &str, args: &[&str]) -> Result<String, String> {
        let values = args
            .iter()
            .map(|arg| self.value(arg))
            .collect::<Result<Vec<_>, _>>()?;

        let operator = match name {
            "eq" => "==",
            "ne" => "!=",
            "gt" => ">",
            "gte" => ">=",
            "lt" => "<",
            "lte" => "<=",
            "and" => "and",
            "or" => "or",
            _ => "",
        };

        match (name, &values[..]) {
            ("literal", [value]) => Ok(value.clone()),
            ("dash_escape", [value]) => Ok(format!("{value} | dash_escape")),
            ("len", [value]) => Ok(format!("{value} | length")),
            ("not", [value]) => Ok(format!("not {value}")),
            ("lookup", [value, key]) => Ok(format!("{value}[{key}]")),
            (_, [a, b]) if !operator.is_empty() => Ok(format!("{a} {operator} {b}")),
            _ => Err(format!(
                "unsupported helper `{name}` with {} arguments",
                args.len()
            )),
        }
    }

    /// Convert the path of a variable.
    fn path(&self, source: &str) -> Result<String, String> {
        match source {
            "@index" => return Ok(String::from("loop.index0")),
            "@first" => return Ok(String::from("loop.first")),
            "@last" => return Ok(String::from("loop.last")),
            _ => {}
        }

        let mut items = self
            .blocks
            .iter()
            .filter_map(|b| b.item.as_deref())
            .collect::<Vec<_>>();

        let mut rest = source;

        if let Some(path) = rest.strip_prefix("@root") {
            items.clear();
            rest = path.trim_start_matches(['.', '/']);
        }

        while let Some(path) = rest.strip_prefix("..") {
            if items.pop().is_none() {
                return Err(format!("`{source}` refers outside of the template"));
            }

            rest = path.trim_start_matches('/');
        }

        let mut out = items.last().copied().unwrap_or_default().to_owned();

        for prefix in ["this", "."] {
            if let Some(path) = rest.strip_prefix(prefix)
                && (path.is_empty() || path.starts_with(['.', '/']) || prefix == ".")
            {
                rest = path.trim_start_matches(['.', '/']);
                break;
            }
        }

        let segments = segments(rest)?;

        if let Some(first) = segments.first()
            && self
                .blocks
                .iter()
                .any(|b| b.param.as_deref() == Some(first))
        {
            out.clear();
        }

        for segment in segments {
            if out.is_empty() {
                if !is_identifier(&segment) || RESERVED.contains(&segment.as_str()) {
                    return Err(format!(
                        "`{segment}` cannot be the name of a variable, it has to be renamed"
                    ));
                }

                out = segment;
            } else if segment.bytes().all(|b| b.is_ascii_digit()) {
                _ = write!(out, "[{segment}]");
            } else if is_identifier(&segment) {
                _ = write!(out, ".{segment}");
            } else {
                _ = write!(out, "[{}]", quoted(&segment));
            }
        }

        if out.is_empty() {
            return Err(format!("unsupported variable `{source}`"));
        }

        Ok(out)
    }
}

/// If the first line of `rest` is blank, what comes before its newline.
fn blank_line(rest: &str) -> Option<&str> {
    let line = rest.split('\n').next().unwrap_or(rest);
    let blank = line.strip_suffix('\r').unwrap_or(line);
    line.trim().is_empty().then_some(blank)
}

/// Test if a string is an identifier.
fn is_identifier(string: &str) -> bool {
    string.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && string
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Split a path such as `a.b/[c d]` into its segments.
fn segments(path: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = path.chars();

    while let Some(c) = chars.next() {
        match c {
            '.' | '/' => {
                if !current.is_empty() {
                    out.push(mem::take(&mut current));
                }
            }
            '[' => loop {
                match chars.next() {
                    Some(']') => break,
                    Some(c) => current.push(c),
                    None => return Err(format!("unclosed `[` in `{path}`")),
                }
            },
            c if c.is_alphanumeric() || matches!(c, '_' | '-' | '$') => current.push(c),
            c => return Err(format!("unexpected `{c}` in `{path}`")),
        }
    }

    if !current.is_empty() {
        out.push(current);
    }

    Ok(out)
}

/// Split an expression into its name and arguments, where a nested call is one
/// argument.
fn tokenize(source: &str) -> Result<Vec<&str>, String> {
    let mut out = Vec::new();
    // The source from the start of the current argument.
    let mut start = None::<&str>;
    let mut depth = 0usize;
    let mut quote = None;
    let mut chars = source.chars();

    loop {
        let rest = chars.as_str();

        let Some(c) = chars.next() else {
            break;
        };

        if let Some(q) = quote {
            if c == q {
                quote = None;
            }

            continue;
        }

        if c.is_whitespace() && depth == 0 {
            if let Some(start) = start.take() {
                out.push(start.strip_suffix(rest).unwrap_or(start));
            }

            continue;
        }

        start.get_or_insert(rest);

        match c {
            '"' | '\'' | '[' => quote = Some(if c == '[' { ']' } else { c }),
            '(' => depth = depth.saturating_add(1),
            ')' => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| format!("unexpected `)` in `{source}`"))?;
            }
            _ => {}
        }
    }

    if depth != 0 || quote.is_some() {
        return Err(format!("unclosed argument in `{source}`"));
    }

    out.extend(start);
    Ok(out)
}

#[cfg(test)]
mod tests;
