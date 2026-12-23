//! The templates in `Kick.toml` and the files it refers to, such as badges,
//! workflows and readmes.
//!
//! These are [minijinja] templates. The ones of a configuration file without a
//! version are written with handlebars syntax, and are converted when they are
//! compiled.
//!
//! [minijinja]: https://docs.rs/minijinja

use std::borrow::Cow;
use std::fmt::Write;
use std::sync::Arc;

use minijinja::syntax::SyntaxConfig;
use minijinja::value::Serde;
use minijinja::{AutoEscape, Environment, ErrorKind, UndefinedBehavior, Value};
use serde::Serialize;
use url::Url;

use crate::error::{Context, Error, Message, Result};
use crate::manifest::{ManifestVersion, Syntax, convert_template};
use crate::utils::{split_after, split_before};

/// A template which is known to compile.
#[derive(Clone, Debug)]
pub(crate) struct Template {
    env: Arc<Environment<'static>>,
    source: Arc<str>,
}

impl Template {
    /// Render the current template.
    pub(crate) fn render<T>(&self, data: &T) -> Result<String>
    where
        T: Serialize,
    {
        self.env
            .template_from_str(&self.source)
            .context(Message::CompilingTemplate)?
            .render(Serde(data))
            .context(Message::RenderingTemplate)
    }
}

/// An expression which is known to compile, used to test if something applies.
#[derive(Clone, Debug)]
pub(crate) struct Condition {
    env: Arc<Environment<'static>>,
    source: Arc<str>,
}

impl Condition {
    /// Test if the condition holds.
    pub(crate) fn test<T>(&self, data: &T) -> Result<bool>
    where
        T: Serialize,
    {
        let evaluating = || Message::EvaluatingCondition {
            condition: self.source.to_string(),
        };

        let value = self
            .env
            .compile_expression(&self.source)
            .with_context(evaluating)?
            .eval(Serde(data))
            .with_context(evaluating)?;

        // NB: The engine only rejects undefined values once they are used.
        if value.is_undefined() {
            return Err(Error::new(Message::UndefinedCondition {
                condition: self.source.to_string(),
            }));
        }

        Ok(value.is_true())
    }
}

/// Templating system.
pub(crate) struct Templating {
    env: Arc<Environment<'static>>,
    /// The environment for converted templates, where what is not defined
    /// is empty like it was with handlebars.
    lenient: Arc<Environment<'static>>,
}

impl Templating {
    /// Set up a new templating engine.
    pub(crate) fn new() -> Result<Templating> {
        Ok(Templating {
            env: Arc::new(environment(UndefinedBehavior::Strict)?),
            lenient: Arc::new(environment(UndefinedBehavior::Chainable)?),
        })
    }

    /// Compile a template of a configuration file with the given version.
    pub(crate) fn compile(&self, version: ManifestVersion, source: &str) -> Result<Template> {
        self.compile_syntax(version, source, Syntax::Text)
    }

    /// Compile the template of a GitHub workflow, where the `${{ .. }}`
    /// expressions of the workflow are kept as they are.
    pub(crate) fn compile_workflow(
        &self,
        version: ManifestVersion,
        source: &str,
    ) -> Result<Template> {
        self.compile_syntax(version, source, Syntax::Workflow)
    }

    fn compile_syntax(
        &self,
        version: ManifestVersion,
        source: &str,
        syntax: Syntax,
    ) -> Result<Template> {
        let mut source = Cow::Borrowed(source);
        let mut env = &self.env;

        if version < ManifestVersion::MINIJINJA {
            source = Cow::Owned(convert_template(&source, syntax)?);
            env = &self.lenient;
        }

        if syntax == Syntax::Workflow {
            source = Cow::Owned(quote_expressions(&source));
        }

        env.template_from_str(&source)
            .context(Message::CompilingTemplate)?;

        Ok(Template {
            env: env.clone(),
            source: source.into(),
        })
    }

    /// Compile a condition.
    pub(crate) fn condition(&self, source: &str) -> Result<Condition> {
        self.env
            .compile_expression(source)
            .context(Message::CompilingCondition)?;

        Ok(Condition {
            env: self.env.clone(),
            source: source.into(),
        })
    }
}

/// The environment templates are rendered in.
fn environment(undefined: UndefinedBehavior) -> Result<Environment<'static>> {
    let mut env = Environment::new();

    // NB: Templates produce markdown, yaml and urls in addition to html, so
    // values are used exactly as given.
    env.set_auto_escape_callback(|_| AutoEscape::None);
    env.set_undefined_behavior(undefined);

    // NB: What is optional, such as the description of a package, is `none`
    // if it is missing rather than undefined.
    env.set_formatter(|out, state, value| {
        if value.is_none() {
            return Ok(());
        }

        minijinja::escape_formatter(out, state, value)
    });

    // NB: Lines with only a block on them leave nothing behind.
    env.set_syntax(
        SyntaxConfig::builder()
            .trim_blocks(true)
            .lstrip_blocks(true)
            .keep_trailing_newline(true)
            .build()
            .context(Message::TemplateSyntax)?,
    );

    env.add_filter("dash_escape", dash_escape);
    env.add_filter("domain", domain);
    Ok(env)
}

/// Escape dashes for use in the label of a shields.io badge.
fn dash_escape(value: &Value) -> String {
    if value.is_none() || value.is_undefined() {
        return String::new();
    }

    value.to_string().replace('-', "--")
}

/// The domain of a url, or `none` if the value is not a url which has one.
fn domain(value: &Value) -> Result<Option<String>, minijinja::Error> {
    // NB: Filters are given undefined values as they are, and a misspelled
    // variable would otherwise make a condition like `!= "docs.rs"` hold.
    if value.is_undefined() {
        return Err(ErrorKind::UndefinedError.into());
    }

    let url = value.as_str().and_then(|url| Url::parse(url).ok());
    Ok(url.and_then(|url| Some(url.domain()?.to_owned())))
}

/// Replace the `${{ .. }}` expressions of a workflow with template expressions
/// which evaluate to them.
fn quote_expressions(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;

    while let Some((before, tail)) = split_before(rest, "{") {
        if tail.starts_with("{{")
            && let Some(before) = before.strip_suffix('$')
            && let Some((expression, tail)) = split_after(tail, "}}")
        {
            out.push_str(before);
            _ = write!(out, "{{{{ {} }}}}", quoted(&format!("${expression}")));
            rest = tail;
            continue;
        }

        out.push_str(before);

        // NB: What is already part of the template is left alone.
        let (tag, tail) = split_tag(tail)
            .or_else(|| split_after(tail, "{"))
            .unwrap_or((tail, ""));
        out.push_str(tag);
        rest = tail;
    }

    out.push_str(rest);
    out
}

/// Write a string as a literal in a template expression.
pub(crate) fn quoted(string: &str) -> String {
    let mut out = String::with_capacity(string.len().saturating_add(2));
    out.push('"');

    for c in string.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }

    out.push('"');
    out
}

/// Split off the template tag which `source` starts with, if any. For a raw
/// block this includes its contents.
fn split_tag(source: &str) -> Option<(&str, &str)> {
    if source.starts_with("{#") {
        return split_after(source, "#}");
    }

    let (body, end) = match source.strip_prefix("{{") {
        Some(body) => (body, "}}"),
        None => (source.strip_prefix("{%")?, "%}"),
    };

    let mut quote = None;
    let mut chars = body.chars();

    let rest = loop {
        let rest = chars.as_str();
        let c = chars.next()?;

        match quote {
            Some(_) if c == '\\' => {
                chars.next();
            }
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None if matches!(c, '"' | '\'') => quote = Some(c),
            None => {
                if let Some(rest) = rest.strip_prefix(end) {
                    break rest;
                }
            }
        }
    };

    let name = |tag: &str| {
        tag.trim_start_matches(['{', '%', '-', '+', ' ', '\t'])
            .trim_end_matches(['}', '%', '-', '+', ' ', '\t'])
            .to_owned()
    };

    let tag = source.strip_suffix(rest)?;

    if end != "%}" || name(tag) != "raw" {
        return Some((tag, rest));
    }

    let mut content = rest;

    loop {
        let (_, tag) = split_before(content, "{%")?;
        let (end, rest) = split_after(tag, "%}")?;

        if name(end) == "endraw" {
            return Some((source.strip_suffix(rest)?, rest));
        }

        content = tag.strip_prefix("{%")?;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{ManifestVersion, Templating, quote_expressions};

    fn data() -> Value {
        json!({
            "package": {
                "name": "my-crate",
                "homepage": "https://example.com/?a=b&c",
                "repository": "https://github.com/owner/name",
                "description": null,
            },
            "badges": [{"html": "<a>"}, {"html": "<b>"}],
            "height": 20,
        })
    }

    #[track_caller]
    fn render(source: &str) -> String {
        let templating = Templating::new().unwrap();
        let template = templating.compile(ManifestVersion::LATEST, source).unwrap();
        template.render(&data()).unwrap()
    }

    #[test]
    fn version_decides_the_syntax() {
        let templating = Templating::new().unwrap();

        for (version, source) in [
            (ManifestVersion::UNVERSIONED, "{{dash_escape package.name}}"),
            (ManifestVersion::LATEST, "{{package.name | dash_escape}}"),
        ] {
            let template = templating.compile(version, source).unwrap();
            assert_eq!(template.render(&data()).unwrap(), "my--crate");
        }

        let source = "{{#if height}}a{{/if}}";
        assert!(
            templating
                .compile(ManifestVersion::UNVERSIONED, source)
                .is_ok()
        );
        assert!(templating.compile(ManifestVersion::LATEST, source).is_err());
    }

    #[test]
    fn values() {
        assert_eq!(render("{{package.name}} {{ height }}"), "my-crate 20");
        assert_eq!(render("{{package.homepage}}"), "https://example.com/?a=b&c");
        assert_eq!(
            render("[{{package.description}}{{package.description | dash_escape}}]"),
            "[]"
        );
    }

    #[test]
    fn blocks_leave_no_lines_behind() {
        assert_eq!(
            render("<br>\n{% for b in badges %}\n{{b.html}}\n{% endfor %}\n<br>\n"),
            "<br>\n<a>\n<b>\n<br>\n"
        );
        assert_eq!(
            render("a\n  {% if package.description %}\nb\n  {% endif %}\nc\n"),
            "a\nc\n"
        );
    }

    #[test]
    fn undefined_variables_are_errors() {
        let templating = Templating::new().unwrap();

        let source = "[{{missing}}{{missing.name}}{{dash_escape missing}}]";
        let template = templating
            .compile(ManifestVersion::UNVERSIONED, source)
            .unwrap();
        assert_eq!(template.render(&data()).unwrap(), "[]");

        for source in ["{{missing}}", "{{package.missing}}"] {
            let template = templating.compile(ManifestVersion::LATEST, source).unwrap();
            assert!(template.render(&data()).is_err(), "{source}");
        }
    }

    #[test]
    fn workflows_keep_expressions() {
        let templating = Templating::new().unwrap();

        let source = concat!(
            "name: {{package.name}}\n",
            "group: ${{ github.workflow }}-${{ github.ref }}\n",
            "if: ${{ matrix.a == '\"' }}\n",
            "{% if height %}\n",
            "raw: {% raw %}${{ a }}{% endraw +%}\n",
            "{% endif %}\n",
            "literal: {{ \"${{ b }}\" }}{# ${{ c }} #}.\n",
            "price: $5 {x}\n",
        );

        let template = templating
            .compile_workflow(ManifestVersion::LATEST, source)
            .unwrap();

        assert_eq!(
            template.render(&data()).unwrap(),
            concat!(
                "name: my-crate\n",
                "group: ${{ github.workflow }}-${{ github.ref }}\n",
                "if: ${{ matrix.a == '\"' }}\n",
                "raw: ${{ a }}\n",
                "literal: ${{ b }}.\n",
                "price: $5 {x}\n",
            )
        );

        assert_eq!(quote_expressions("a ${{ b"), "a ${{ b");
    }

    #[test]
    fn conditions() {
        let templating = Templating::new().unwrap();
        let test = |source: &str| templating.condition(source).unwrap().test(&data());

        assert!(test("package.homepage and package.homepage != package.repository").unwrap());
        assert!(!test("package.homepage == package.repository").unwrap());
        assert!(!test("package.description").unwrap());
        assert!(test("package.missing").is_err());
        assert!(test("missing and package.name").is_err());
        assert!(templating.condition("package.homepage !=").is_err());
    }

    #[test]
    fn domains() {
        assert_eq!(render("{{package.homepage | domain}}"), "example.com");
        assert_eq!(render("{{'https://Docs.rs:443/a' | domain}}"), "docs.rs");

        for source in ["package.description", "package.name", "''", "height"] {
            assert_eq!(render(&format!("[{{{{{source} | domain}}}}]")), "[]");
        }

        let templating = Templating::new().unwrap();
        let test = |source: &str| templating.condition(source).unwrap().test(&data());

        assert!(test("package.homepage | domain != 'docs.rs'").unwrap());
        assert!(!test("package.homepage | domain == 'docs.rs'").unwrap());
        assert!(test("package.homepage | domain in ['docs.rs', 'example.com']").unwrap());
        assert!(test("package.missing | domain != 'docs.rs'").is_err());
    }
}
