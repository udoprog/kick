//! Detecting which syntax a template file is written in.
//!
//! The version of a configuration file decides how its templates are read, but
//! a template which is shared might already have been converted along with
//! another file.

use crate::templates::Templating;

use super::{ManifestVersion, Syntax, convert_template};

/// The syntax a template file is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Detected {
    Handlebars,
    Minijinja,
    /// The template means the same in both.
    Either,
    /// The template could be written in either, but means different things.
    Unclear,
}

/// Detect the syntax of a template file.
///
/// Most of what only handlebars has is not valid in minijinja, so what is left
/// to tell apart are templates which are valid in minijinja but would be
/// changed by a conversion.
pub(crate) fn detect(templating: &Templating, source: &str, syntax: Syntax) -> Detected {
    let version = ManifestVersion::MINIJINJA;

    let compiled = match syntax {
        Syntax::Text => templating.compile(version, source),
        Syntax::Workflow => templating.compile_workflow(version, source),
    };

    let has_blocks = has_pair(source, "{%", "%}") || has_pair(source, "{#", "#}");

    if compiled.is_err() {
        // NB: This is either text in a handlebars template which looks like a
        // block, or a mistake in a minijinja template.
        let is_unclear = has_blocks && !any_tag(source, syntax, is_handlebars);

        return match is_unclear {
            true => Detected::Unclear,
            false => Detected::Handlebars,
        };
    }

    if has_blocks {
        return Detected::Minijinja;
    }

    let converted = convert_template(source, syntax);

    if converted.as_ref().is_ok_and(|c| c == source) {
        return Detected::Either;
    }

    // NB: `{{this}}` can't always be converted, but is not minijinja either.
    let is_minijinja = any_tag(source, syntax, |tag| {
        is_subscript(tag)
            || converted.is_err()
                && !is_handlebars_name(tag)
                && convert_template(&format!("{{{{{tag}}}}}"), Syntax::Text).is_err()
    });

    let is_handlebars = any_tag(source, syntax, |tag| {
        is_dashed_path(tag) || is_handlebars_name(tag)
    });

    let is_same = converted.is_ok_and(|c| normalize(&c, syntax) == normalize(source, syntax));

    match (is_minijinja, is_handlebars) {
        (true, true) => Detected::Unclear,
        (true, false) => Detected::Minijinja,
        (false, true) => Detected::Handlebars,
        (false, false) if is_same => Detected::Either,
        (false, false) => Detected::Unclear,
    }
}

fn has_pair(source: &str, open: &str, close: &str) -> bool {
    source
        .split_once(open)
        .is_some_and(|(_, rest)| rest.contains(close))
}

/// Test if what is inside of any `{{ .. }}` tag matches. The expressions of a
/// workflow are not tags.
fn any_tag(source: &str, syntax: Syntax, test: impl Fn(&str) -> bool) -> bool {
    let mut rest = source;

    while let Some((before, after)) = rest.split_once("{{") {
        let (tag, tail) = after.split_once("}}").unwrap_or((after, ""));

        if syntax == Syntax::Workflow && before.ends_with('$') {
            rest = tail;
            continue;
        }

        if test(tag) {
            return true;
        }

        rest = after;
    }

    false
}

/// Test for a tag which only handlebars has.
fn is_handlebars(tag: &str) -> bool {
    if tag.starts_with(['{', '~']) || tag.ends_with('~') {
        return true;
    }

    let tag = tag.trim();
    let name = tag.split_whitespace().next().unwrap_or_default();

    tag.starts_with(['#', '/', '^', '!', '>', '&', '@'])
        || tag.starts_with("..")
        || tag.contains(".[")
        || matches!(name, "else" | "literal" | "dash_escape" | "lookup" | "len")
}

/// Test for a tag such as `{{colors["docs-rs"]}}` or `{{authors[0]}}`, where
/// handlebars has a dot before the bracket.
fn is_subscript(tag: &str) -> bool {
    tag.split('[')
        .rev()
        .skip(1)
        .any(|before| before.ends_with(|c: char| c.is_ascii_alphanumeric() || "_])".contains(c)))
}

/// Test for a tag such as `{{colors.docs-rs}}`, which is a subtraction in
/// minijinja.
fn is_dashed_path(tag: &str) -> bool {
    let tag = tag.trim();

    tag.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && tag.contains(['-', '/'])
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/'))
}

/// Test for a tag with a name which kick never defines in minijinja, such as
/// `{{this.body}}` or `{{null}}`.
fn is_handlebars_name(tag: &str) -> bool {
    let tag = tag.trim();

    matches!(tag, "this" | "null") || tag.starts_with("this.") || tag.starts_with("this/")
}

/// Normalize a template without blocks, so that two which only differ in how
/// their tags are written are the same.
///
/// This removes whitespace, uses the same quotes for every string, and writes
/// `a.0` as `a[0]`.
fn normalize(source: &str, syntax: Syntax) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;

    while let Some((before, after)) = rest.split_once("{{") {
        out.push_str(before);
        out.push_str("{{");

        rest = if syntax == Syntax::Workflow && before.ends_with('$') {
            let (expression, tail) = after.split_once("}}").unwrap_or((after, ""));
            out.push_str(expression);
            tail
        } else {
            normalize_tag(after, &mut out)
        };

        out.push_str("}}");
    }

    out.push_str(rest);
    out
}

/// Normalize what is inside of a tag, returning what comes after it.
fn normalize_tag<'a>(source: &'a str, out: &mut String) -> &'a str {
    // NB: `{{-5}}` trims whitespace, unlike `{{ -5}}`. No other space is kept.
    if source.starts_with(['-', '+']) {
        out.push(' ');
    }

    let mut quote = None;
    let mut chars = source.char_indices().peekable();

    while let Some((at, c)) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                out.push('"');
            }
            Some(_) => {
                out.push(c);

                if c == '\\' {
                    out.extend(chars.next().map(|(_, c)| c));
                }
            }
            None if matches!(c, '"' | '\'') => {
                quote = Some(c);
                out.push('"');
            }
            None if c == '.' && chars.peek().is_some_and(|(_, c)| c.is_ascii_digit()) => {
                out.push('[');

                while let Some((_, digit)) = chars.next_if(|(_, c)| c.is_ascii_digit()) {
                    out.push(digit);
                }

                out.push(']');
            }
            None if c.is_whitespace() => {}
            None => {
                if let Some(tail) = source.get(at..).and_then(|s| s.strip_prefix("}}")) {
                    return tail;
                }

                out.push(c);
            }
        }
    }

    ""
}

#[cfg(test)]
mod tests {
    use crate::manifest::{Syntax, convert_template};
    use crate::templates::Templating;

    use super::Detected::{self, *};
    use super::detect;

    #[track_caller]
    fn check(syntax: Syntax, source: &str, expected: Detected) {
        let templating = Templating::new().unwrap();
        assert_eq!(detect(&templating, source, syntax), expected, "{source}");

        if expected == Handlebars
            && let Ok(converted) = convert_template(source, syntax)
        {
            let detected = detect(&templating, &converted, syntax);
            assert!(
                matches!(detected, Minijinja | Either),
                "{source} -> {converted}: {detected:?}"
            );
        }
    }

    #[test]
    fn text() {
        for (source, expected) in [
            ("", Either),
            ("# {{package.name}}\n", Either),
            ("# {{ package.name }}\n", Either),
            ("{{#if body}}\n{{body}}\n{{/if}}\n", Handlebars),
            ("{{literal body}}", Handlebars),
            ("{{{body}}}", Handlebars),
            ("{{body~}}\n", Handlebars),
            ("{{! comment }}", Handlebars),
            ("{{package.authors.[0]}}", Handlebars),
            ("{{colors.docs-rs}}", Handlebars),
            ("{{> partial}}", Handlebars),
            ("{{this.package.name}}\n{{this.body}}\n", Handlebars),
            ("{{this/body}}", Handlebars),
            ("{{null}}{{package.name}}", Handlebars),
            ("{{package.name}}\n{{this}}\n", Handlebars),
            ("## Title {#title}\n{{body}}\n", Handlebars),
            ("{% raw %}{{#if body}}{{/if}}", Handlebars),
            ("{% if body %}\n{{body}}\n{% endif %}\n", Minijinja),
            ("{# comment #}\n{{body}}\n", Minijinja),
            ("{{ \"{%\" }} if body %}\n", Minijinja),
            ("{{package.repo | dash_escape}}", Minijinja),
            ("{{colors[\"docs-rs\"]}}", Minijinja),
            ("a\n{{- body -}}\nb", Minijinja),
            ("{% if body %}\n{{body}}\n", Unclear),
            ("{% figure a.png %}\n{{body}}\n", Unclear),
            ("{{ package.authors.0 }}", Either),
            ("{{package.authors[0]}}", Minijinja),
            ("{{ 'a  b' }}", Either),
            ("{{ -5 }}", Either),
            ("{{-5}}", Unclear),
            ("{{'a\\n'}}", Unclear),
            ("{{(null)}}", Unclear),
            ("\\{{body}}", Unclear),
            ("\\\\{{body}}", Unclear),
            ("{{this.body}} {{a | dash_escape}}", Unclear),
            ("{{colors.docs-rs}} {{a | dash_escape}}", Unclear),
        ] {
            check(Syntax::Text, source, expected);
        }
    }

    #[test]
    fn workflows() {
        for (source, expected) in [
            ("group: ${{ github.event-name }}\n", Either),
            ("a: {{{{raw}}}}{{b}}{{{{/raw}}}}\n", Handlebars),
            ("a: {%+ raw +%}{{b}}{%+ endraw +%}\n", Minijinja),
            ("a: ${{ a || b }} {{branch}}\n", Either),
        ] {
            check(Syntax::Workflow, source, expected);
        }
    }
}
