use std::borrow::Cow;

use syntree::Span;

use crate::rstr::{RStr, RString};

use super::{Eval, EvalError, Expr, hash_files};

/// A function which expressions can call.
pub(super) type CustomFunction =
    for<'m> fn(&Span<u32>, &Eval, &[Expr<'m>]) -> Result<Expr<'m>, EvalError>;

/// Default lookup function, which ignores case.
pub(super) fn lookup_function(name: &str) -> Option<CustomFunction> {
    match name.to_ascii_lowercase().as_str() {
        "always" => Some(always),
        "cancelled" => Some(cancelled),
        "contains" => Some(contains),
        "endswith" => Some(ends_with),
        "failure" => Some(failure),
        "format" => Some(format),
        "fromjson" => Some(from_json),
        "hashfiles" => Some(hash_files),
        "join" => Some(join),
        "startswith" => Some(starts_with),
        "success" => Some(success),
        "tojson" => Some(to_json),
        _ => None,
    }
}

fn from_json<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    let [value] = args else {
        return Err(EvalError::custom(*span, "Expected one argument"));
    };

    let string = value.to_text();

    // NB: Figure out if we want to carry redaction into the decoded expression.
    let string = string.to_exposed();

    let is_secret = matches!(string, Cow::Owned(..));

    match serde_json::from_str(string.as_ref()) {
        Ok(value) => value_to_expr(span, value, is_secret),
        Err(error) => Err(EvalError::custom(*span, format_args!("{error}"))),
    }
}

/// Write a value over several lines like GitHub does.
fn to_json<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    let [value] = args else {
        return Err(EvalError::custom(*span, "Expected one argument"));
    };

    let mut out = RString::new();
    write_json(span, &mut out, value, 0)?;
    Ok(Expr::String(Cow::Owned(out)))
}

fn write_json(
    span: &Span<u32>,
    out: &mut RString,
    value: &Expr<'_>,
    level: usize,
) -> Result<(), EvalError> {
    let new_line = |out: &mut RString, level: usize| {
        out.push('\n');

        for _ in 0..level {
            out.push_rstr("  ");
        }
    };

    let inner = level.saturating_add(1);
    let mut separator = "";

    match value {
        Expr::Null => out.push_rstr("null"),
        Expr::Bool(..) | Expr::Float(..) => out.push_rstr(value.to_text()),
        Expr::String(string) => write_json_string(span, out, string)?,
        Expr::Array(values) if values.is_empty() => out.push_rstr("[]"),
        Expr::Object(values) if values.is_empty() => out.push_rstr("{}"),
        Expr::Array(values) => {
            out.push('[');

            for value in values {
                out.push_rstr(separator);
                new_line(out, inner);
                write_json(span, out, value, inner)?;
                separator = ",";
            }

            new_line(out, level);
            out.push(']');
        }
        Expr::Object(values) => {
            out.push('{');

            for (key, value) in values {
                out.push_rstr(separator);
                new_line(out, inner);
                write_json_string(span, out, key)?;
                out.push_rstr(": ");
                write_json(span, out, value, inner)?;
                separator = ",";
            }

            new_line(out, level);
            out.push('}');
        }
    }

    Ok(())
}

/// Write a string where what is redacted stays so.
fn write_json_string(span: &Span<u32>, out: &mut RString, string: &RStr) -> Result<(), EvalError> {
    let escape = |string: &str| {
        let json = serde_json::to_string(string);
        let json = json.map_err(|error| EvalError::custom(*span, error))?;
        let inner = json.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
        Ok(inner.unwrap_or(&json).to_owned())
    };

    out.push('"');

    for chunk in string.chunks() {
        out.push_rstr(escape(chunk.public())?);
        let redacted = chunk.redacted().collect::<String>();

        if !redacted.is_empty() && !out.push_redacted(&escape(&redacted)?) {
            return Err(cannot_redact(span));
        }
    }

    out.push('"');
    Ok(())
}

/// Get the text of two arguments without case, unless one is a list or a
/// mapping.
fn two_texts(span: &Span<u32>, args: &[Expr<'_>]) -> Result<Option<(String, String)>, EvalError> {
    let [lhs, rhs] = args else {
        return Err(EvalError::custom(*span, "Expected two arguments"));
    };

    if !lhs.is_primitive() || !rhs.is_primitive() {
        return Ok(None);
    }

    let text = |value: &Expr<'_>| value.to_text().to_exposed_uppercase();
    Ok(Some((text(lhs), text(rhs))))
}

fn starts_with<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    let texts = two_texts(span, args)?;
    let is_match = texts.is_some_and(|(text, prefix)| text.starts_with(&prefix));
    Ok(Expr::Bool(is_match))
}

fn ends_with<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    let texts = two_texts(span, args)?;
    let is_match = texts.is_some_and(|(text, suffix)| text.ends_with(&suffix));
    Ok(Expr::Bool(is_match))
}

fn contains<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    if let [Expr::Array(values), item] = args {
        let mut values = values.iter();
        let found = values.any(|value| value.compare(item).is_some_and(|o| o.is_eq()));
        return Ok(Expr::Bool(found));
    }

    let texts = two_texts(span, args)?;
    let is_match = texts.is_some_and(|(text, needle)| text.contains(&needle));
    Ok(Expr::Bool(is_match))
}

fn join<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    let (value, separator) = match args {
        [value] => (value, None),
        [value, separator] => (value, Some(separator)),
        _ => return Err(EvalError::custom(*span, "Expected one or two arguments")),
    };

    let values = match value {
        Expr::Array(values) => values,
        Expr::Object(..) => return Ok(Expr::String(Cow::Borrowed(RStr::new("")))),
        value => return Ok(Expr::String(Cow::Owned(value.to_text().into_owned()))),
    };

    let separator = separator.filter(|separator| separator.is_primitive());
    let separator = separator.map_or(Cow::Borrowed(RStr::new(",")), |s| s.to_text());

    let mut out = RString::new();

    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push_rstr(&*separator);
        }

        out.push_rstr(value.to_text());
    }

    Ok(Expr::String(Cow::Owned(out)))
}

/// Replace `{0}` and so on with the arguments, where `{{` and `}}` are braces.
fn format<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    let [template, args @ ..] = args else {
        return Err(EvalError::custom(*span, "Expected at least one argument"));
    };

    let template = template.to_text();
    let mut rest = template.as_raw();
    let mut out = RString::new();

    while let Some((head, tail)) = rest.find(['{', '}']).and_then(|n| rest.split_at_checked(n)) {
        out.push_rstr(head);

        if let Some(tail) = tail.strip_prefix("{{") {
            out.push('{');
            rest = tail;
            continue;
        }

        if let Some(tail) = tail.strip_prefix("}}") {
            out.push('}');
            rest = tail;
            continue;
        }

        let replaced = tail.strip_prefix('{').and_then(|tail| {
            let (index, tail) = tail.split_once('}')?;
            let is_index = index.chars().all(|c| c.is_ascii_digit());
            Some((index.parse::<u8>().ok().filter(|_| is_index)?, tail))
        });

        let Some((index, tail)) = replaced else {
            return Err(EvalError::custom(
                *span,
                format_args!("Bad format string `{template}`"),
            ));
        };

        let Some(arg) = args.get(usize::from(index)) else {
            return Err(EvalError::custom(
                *span,
                format_args!("Missing argument for `{{{index}}}` in `{template}`"),
            ));
        };

        out.push_rstr(arg.to_text());
        rest = tail;
    }

    out.push_rstr(rest);
    Ok(Expr::String(Cow::Owned(out)))
}

/// Hash the files which match the given patterns.
fn hash_files<'m>(span: &Span<u32>, eval: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    if args.is_empty() {
        return Err(EvalError::custom(*span, "Expected at least one argument"));
    }

    let Some(workspace) = eval.tree().workspace() else {
        return Err(EvalError::custom(
            *span,
            "`hashFiles` needs the files of a repository",
        ));
    };

    // The directory of the repository as expressions see it, which is another
    // one in WSL.
    let seen = eval.tree().get(["github", "workspace"]);
    let seen = seen.map(|seen| seen.to_exposed().into_owned());

    let args = args
        .iter()
        .map(|arg| arg.to_text().to_exposed().into_owned());
    let args = args.collect::<Vec<_>>();

    let hash = hash_files::hash_files(workspace, seen.as_deref(), &args)
        .map_err(|error| EvalError::custom(*span, error.display_chain()))?;

    Ok(Expr::String(Cow::Owned(RString::from(hash))))
}

fn no_arguments(span: &Span<u32>, args: &[Expr<'_>]) -> Result<(), EvalError> {
    if !args.is_empty() {
        return Err(EvalError::custom(*span, "Expected no arguments"));
    }

    Ok(())
}

fn always<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    no_arguments(span, args)?;
    Ok(Expr::Bool(true))
}

fn cancelled<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    no_arguments(span, args)?;
    Ok(Expr::Bool(false))
}

fn failure<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    no_arguments(span, args)?;
    Ok(Expr::Bool(false))
}

fn success<'m>(span: &Span<u32>, _: &Eval, args: &[Expr<'m>]) -> Result<Expr<'m>, EvalError> {
    no_arguments(span, args)?;
    Ok(Expr::Bool(true))
}

fn cannot_redact(span: &Span<u32>) -> EvalError {
    EvalError::custom(*span, "Cannot make the given string a secret")
}

fn value_to_expr(
    span: &Span<u32>,
    value: serde_json::Value,
    is_secret: bool,
) -> Result<Expr<'static>, EvalError> {
    let to_string = |string: String| {
        if !is_secret {
            return Ok(Cow::Owned(RString::from(string)));
        }

        let string = RString::redacted(string).ok_or_else(|| cannot_redact(span))?;
        Ok(Cow::Owned(string))
    };

    let expr = match value {
        serde_json::Value::Null => Expr::Null,
        serde_json::Value::Bool(b) => Expr::Bool(b),
        serde_json::Value::Number(n) => {
            let Some(v) = n.as_f64() else {
                return Err(EvalError::custom(*span, "Failed to convert JSON number"));
            };

            Expr::Float(v)
        }
        serde_json::Value::String(string) => Expr::String(to_string(string)?),
        serde_json::Value::Array(array) => {
            let mut values = Vec::with_capacity(array.len());

            for value in array {
                values.push(value_to_expr(span, value, is_secret)?);
            }

            Expr::Array(values.into())
        }
        serde_json::Value::Object(object) => {
            let mut values = Vec::with_capacity(object.len());

            for (key, value) in object {
                values.push((to_string(key)?, value_to_expr(span, value, is_secret)?));
            }

            Expr::Object(values.into())
        }
    };

    Ok(expr)
}
