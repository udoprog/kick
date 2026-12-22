//! Turns the code blocks of rustdoc into ones for a README.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

use super::links::OPTIONS;

/// Rewrite the fenced code blocks which rustdoc takes for Rust to have `rust`
/// as their language, and to not have the lines which rustdoc hides.
///
/// Attributes for rustdoc, such as `no_run`, are removed from every block.
pub(super) fn rewrite(markdown: &str) -> String {
    let mut edits = Vec::<(Range<usize>, String)>::new();
    let mut is_rust = false;

    for (event, range) in Parser::new_ext(markdown, OPTIONS).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(..))) => {
                let block = markdown.get(range.start..).unwrap_or_default();
                let line = block.lines().next().unwrap_or_default();
                let info = line.trim_start_matches(if line.starts_with('~') { '~' } else { '`' });

                let end = range.start.saturating_add(line.len());
                let start = end.saturating_sub(info.len());

                let (name, rust) = language(info);
                is_rust = rust;
                edits.push((start..end, name));
            }
            Event::End(TagEnd::CodeBlock) => {
                is_rust = false;
            }
            Event::Text(..) if is_rust => {
                let mut start = range.start;

                for line in markdown
                    .get(range)
                    .unwrap_or_default()
                    .split_inclusive('\n')
                {
                    let end = start.saturating_add(line.len());
                    let trimmed = line.trim();

                    if trimmed == "#" || trimmed.starts_with("# ") {
                        // The line can start with the markers of a list or
                        // quote, which are not part of the text.
                        let before = markdown.get(..start).unwrap_or_default();
                        let line_start = before.rfind('\n').map_or(0, |n| n.saturating_add(1));
                        edits.push((line_start..end, String::new()));
                    } else if trimmed.starts_with("##") {
                        // An escaped `#`.
                        let indent = line.len().saturating_sub(line.trim_start().len());
                        let at = start.saturating_add(indent);
                        edits.push((at..at.saturating_add(1), String::new()));
                    }

                    start = end;
                }
            }
            _ => {}
        }
    }

    let mut out = String::with_capacity(markdown.len());
    let mut last = 0;

    for (range, text) in edits {
        out.push_str(markdown.get(last..range.start).unwrap_or_default());
        out.push_str(&text);
        last = range.end;
    }

    out.push_str(markdown.get(last..).unwrap_or_default());
    out
}

/// The language for a block with the given info string, and whether it is Rust.
fn language(info: &str) -> (String, bool) {
    let tokens = tokens(info);

    let languages = tokens
        .iter()
        .copied()
        .filter(|token| !is_attribute(token))
        .collect::<Vec<_>>();

    if languages.is_empty() {
        return (String::from("rust"), true);
    }

    let is_rust = languages.contains(&"rust");

    // What follows the language of another block can be anything.
    if !is_rust && languages.len() == tokens.len() {
        return (info.trim().to_owned(), false);
    }

    (languages.join(","), is_rust)
}

/// Split an info string as rustdoc does, which is at commas and whitespace and
/// without comments in parentheses.
fn tokens(info: &str) -> Vec<&str> {
    let is_separator = |c: char| c == ',' || c.is_whitespace();

    let mut tokens = Vec::new();
    let mut rest = info.trim_start_matches(is_separator);

    while !rest.is_empty() {
        if let Some(comment) = rest.strip_prefix('(') {
            rest = comment.split_once(')').map_or("", |(_, rest)| rest);
        } else {
            let end = rest
                .find(|c| c == '(' || is_separator(c))
                .unwrap_or(rest.len());

            tokens.push(rest.get(..end).unwrap_or_default());
            rest = rest.get(end..).unwrap_or_default();
        }

        rest = rest.trim_start_matches(is_separator);
    }

    tokens
}

/// Test if `token` tells rustdoc how to treat a block of Rust.
fn is_attribute(token: &str) -> bool {
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());

    match token {
        "no_run" | "should_panic" | "compile_fail" | "ignore" | "no_miri" | "standalone_crate"
        | "test_harness" => true,
        _ => {
            token.starts_with("ignore-")
                || token.strip_prefix("edition").is_some_and(is_number)
                // The error which `compile_fail` expects.
                || (token.len() == 5 && token.strip_prefix('E').is_some_and(is_number))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{language, rewrite};

    #[test]
    fn languages() {
        for info in [
            "",
            "rust",
            " rust ",
            "edition2024",
            "edition2015,no_run",
            "rust ignore",
            "rust\tno_run, should_panic",
            "ignore-windows,ignore-wasm32",
            "standalone_crate test_harness",
            "ignore (needs a server)",
            "compile_fail,E0277",
        ] {
            assert_eq!(language(info), (String::from("rust"), true), "{info:?}");
        }

        for (info, expected) in [
            ("text", "text"),
            ("text,ignore", "text"),
            ("text ignore", "text"),
            ("toml title=\"a, b\"", "toml title=\"a, b\""),
            ("edition", "edition"),
            ("editions2024", "editions2024"),
        ] {
            assert_eq!(language(info), (expected.to_owned(), false), "{info:?}");
        }
    }

    #[test]
    fn hides_lines() {
        let input = "\
Text.

```edition2024
# let hidden = 1;
#
let a = 1;
  # hidden();
#[derive(Debug)]
#![allow(unused)]
## Text
  ##[attribute]
```

```rust ignore
# let hidden = 1;
let b = 1;
```

* item
  ```no_run
  # let hidden = 1;
  let c = 1;

  let d = 1;
  ```

> ~~~~
> # let hidden = 1;
> ~~~
> let e = 1;
> ~~~~~  
# Heading

```sh
# comment
## comment
```

    # indented
";

        let expected = "\
Text.

```rust
let a = 1;
#[derive(Debug)]
#![allow(unused)]
# Text
  #[attribute]
```

```rust
let b = 1;
```

* item
  ```rust
  let c = 1;

  let d = 1;
  ```

> ~~~~rust
> ~~~
> let e = 1;
> ~~~~~  
# Heading

```sh
# comment
## comment
```

    # indented
";

        assert_eq!(rewrite(input), expected);
    }

    #[test]
    fn longer_closing_fence() {
        let input = "```\n# hidden();\n`````\n# Heading\n\n```text\n# text\n```";
        let expected = "```rust\n`````\n# Heading\n\n```text\n# text\n```";
        assert_eq!(rewrite(input), expected);
    }

    #[test]
    fn unclosed() {
        assert_eq!(rewrite("```\na();\n# hidden();"), "```rust\na();\n");
        assert_eq!(rewrite("```"), "```rust");
        assert_eq!(rewrite(""), "");
    }
}
