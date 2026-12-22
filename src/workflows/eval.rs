use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;

use crate::rstr::{RStr, RString};

use super::lookup::{Key, Place};
use super::{Eval, Syntax, number_to_text};

use syntree::{FlavorDefault, Node, Span, Tree};

use Syntax::*;

type SyntaxNode<'a> = Node<'a, Syntax, FlavorDefault>;

#[derive(Debug, because::Message, PartialEq, Eq)]
#[message("{kind}")]
#[non_exhaustive]
pub(crate) struct EvalError {
    pub(super) span: Span<u32>,
    pub(super) kind: EvalErrorKind,
}

impl EvalError {
    pub(super) fn new<K>(span: Span<u32>, kind: K) -> Self
    where
        EvalErrorKind: From<K>,
    {
        Self {
            span,
            kind: EvalErrorKind::from(kind),
        }
    }

    pub(super) fn custom(span: Span<u32>, custom: impl fmt::Display) -> Self {
        let custom = custom.to_string();

        Self {
            span,
            kind: EvalErrorKind::Custom(custom.into()),
        }
    }
}

#[derive(Debug, because::Message, PartialEq, Eq)]
pub(super) enum EvalErrorKind {
    #[message("Expected {0:?}")]
    Missing(Syntax),

    #[message("Bad number")]
    BadNumber,

    #[message("Bad string literal `{0}`")]
    BadString(Box<str>),

    #[message("Token `{0:?}` is not a valid operator")]
    UnexpectedOperator(Syntax),

    #[message("Expected boolean")]
    BadBoolean(Box<str>),

    #[message("Expected an operator")]
    ExpectedOperator,

    #[message("Expected an expression")]
    ExpectedExpression,

    #[message("Missing function `{0}`")]
    MissingFunction(Box<str>),

    #[message("{0}")]
    Custom(Box<str>),
}

use EvalErrorKind::*;

/// The outcome of evaluating an expression.
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub(super) enum Expr<'m> {
    /// An array of values.
    Array(Box<[Expr<'m>]>),
    /// Values with a name.
    Object(Box<[(Cow<'m, RStr>, Expr<'m>)]>),
    /// A string expression.
    String(Cow<'m, RStr>),
    /// A floating-point expression.
    Float(f64),
    /// A boolean expression.
    Bool(bool),
    /// Expression evaluates to nothing.
    Null,
}

#[cfg(test)]
impl<'m> From<&'m str> for Expr<'m> {
    #[inline]
    fn from(s: &'m str) -> Self {
        Self::String(Cow::Borrowed(RStr::new(s)))
    }
}

#[cfg(test)]
impl From<f64> for Expr<'_> {
    #[inline]
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl Expr<'_> {
    /// Coerce an expression into a number, which is `NaN` for what isn't one.
    pub(super) fn as_f64(&self) -> f64 {
        match *self {
            Self::Array(..) | Self::Object(..) => f64::NAN,
            Self::String(ref string) => parse_number(&string.to_exposed()),
            Self::Float(float) => float,
            Self::Bool(b) => f64::from(u8::from(b)),
            Self::Null => 0.0,
        }
    }

    /// Coerce an expression into a boolean value.
    pub(super) fn as_bool(&self) -> bool {
        match *self {
            Self::Array(..) | Self::Object(..) => true,
            Self::String(ref string) => !string.is_empty(),
            Self::Float(float) => !float.is_nan() && float != 0.0,
            Self::Bool(b) => b,
            Self::Null => false,
        }
    }

    /// Get the expression as text, which for a list or a mapping only says that
    /// it is one.
    pub(super) fn to_text(&self) -> Cow<'_, RStr> {
        let text = match *self {
            Self::Array(..) => "Array",
            Self::Object(..) => "Object",
            Self::String(ref string) => return Cow::Borrowed(string),
            Self::Float(float) => return Cow::Owned(RString::from(number_to_text(float))),
            Self::Bool(true) => "true",
            Self::Bool(false) => "false",
            Self::Null => "",
        };

        Cow::Borrowed(RStr::new(text))
    }

    /// Test if this is neither a list nor a mapping.
    pub(super) fn is_primitive(&self) -> bool {
        !matches!(self, Self::Array(..) | Self::Object(..))
    }

    /// Compare two values, where those of different types are compared as
    /// numbers.
    ///
    /// Lists and mappings are only equal if they are the same instance on
    /// GitHub. Here they never are.
    pub(super) fn compare(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::String(lhs), Self::String(rhs)) => {
                Some(lhs.to_exposed_uppercase().cmp(&rhs.to_exposed_uppercase()))
            }
            (lhs, rhs) => lhs.as_f64().partial_cmp(&rhs.as_f64()),
        }
    }
}

/// Read a number like GitHub does, which gives `NaN` for what isn't one.
fn parse_number(text: &str) -> f64 {
    // NB: These are 32-bit signed integers on GitHub, so `0xffffffff` is -1.
    let integer = |digits: &str, radix| {
        let is_digits = digits.chars().all(|c| c.is_digit(radix));
        let n = u32::from_str_radix(digits, radix).ok();
        n.filter(|_| is_digits).map(|n| f64::from(n.cast_signed()))
    };

    let is_decimal = |c| matches!(c, '0'..='9' | '+' | '-' | '.' | 'e' | 'E');

    let number = match text.trim() {
        "" => Some(0.0),
        "Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        text => {
            if let Some(digits) = text.strip_prefix("0x") {
                integer(digits, 16)
            } else if let Some(digits) = text.strip_prefix("0o") {
                integer(digits, 8)
            } else if text.chars().all(is_decimal) {
                text.parse().ok()
            } else {
                None
            }
        }
    };

    number.unwrap_or(f64::NAN)
}

/// Get what is written at the given node.
fn text<'b>(node: &SyntaxNode<'_>, source: &'b str) -> Result<&'b str, EvalError> {
    source
        .get(node.range())
        .ok_or_else(|| EvalError::new(*node.span(), ExpectedExpression))
}

fn eval_node<'b>(
    node: SyntaxNode<'_>,
    source: &'b str,
    eval: &'b Eval,
) -> Result<Expr<'b>, EvalError> {
    let missing = |kind: EvalErrorKind| {
        let span = *node.span();
        move || EvalError::new(span, kind)
    };

    let mut it = node.children().skip_tokens();

    match node.value() {
        Function => {
            let name = it.next().ok_or_else(missing(Missing(Ident)))?;
            let name = text(&name, source)?;

            let args = it
                .map(|node| eval_node(node, source, eval))
                .collect::<Result<Vec<_>, _>>()?;

            let Some(function) = eval.function(name) else {
                return Err(EvalError::new(*node.span(), MissingFunction(name.into())));
            };

            function(node.span(), eval, &args)
        }
        Group => {
            let inner = it.next().ok_or_else(missing(Missing(Ident)))?;
            eval_node(inner, source, eval)
        }
        Null => Ok(Expr::Null),
        Bool => match text(&node, source)? {
            "true" => Ok(Expr::Bool(true)),
            "false" => Ok(Expr::Bool(false)),
            what => Err(EvalError::new(*node.span(), BadBoolean(what.into()))),
        },
        Number => {
            let text = text(&node, source)?;

            if matches!(text, "nan" | "NaN") {
                return Ok(Expr::Float(f64::NAN));
            }

            let number = parse_number(text);

            if number.is_nan() {
                return Err(EvalError::new(*node.span(), BadNumber));
            }

            Ok(Expr::Float(number))
        }
        Lookup => {
            let first = it.next().ok_or_else(missing(Missing(Ident)))?;

            // What is read, unless it is from what a function returns.
            let mut path = None;

            let mut place = if first.value() == Ident {
                let name = text(&first, source)?;
                path = Some(vec![Cow::Borrowed(name)]);
                eval.context(name)
            } else {
                Place::Value(eval_node(first, source, eval)?)
            };

            for node in it {
                let key = match node.value() {
                    Star => Key::Star,
                    Ident => {
                        Key::Value(Expr::String(Cow::Borrowed(RStr::new(text(&node, source)?))))
                    }
                    Index => {
                        let inner = node.children().skip_tokens().next();
                        let inner = inner.ok_or_else(missing(ExpectedExpression))?;
                        Key::Value(eval_node(inner, source, eval)?)
                    }
                    _ => return Err(EvalError::new(*node.span(), ExpectedExpression)),
                };

                if let Some(path) = &mut path {
                    path.push(key.to_name());
                }

                place = place.index(&key);
            }

            if let Some(path) = path
                && place.is_nothing()
            {
                eval.read_unset(&path);
            }

            Ok(place.into_expr())
        }
        SingleString => {
            let literal = text(&node, source)?;
            let value = literal.strip_prefix('\'');

            let Some(value) = value.and_then(|value| value.strip_suffix('\'')) else {
                return Err(EvalError::new(*node.span(), BadString(literal.into())));
            };

            // Two quotes are the only escape there is.
            if value.contains("''") {
                let value = RString::from(value.replace("''", "'"));
                return Ok(Expr::String(Cow::Owned(value)));
            }

            Ok(Expr::String(Cow::Borrowed(RStr::new(value))))
        }
        DoubleString => {
            let literal = text(&node, source)?;
            let value = literal.strip_prefix('"');

            let Some(value) = value.and_then(|value| value.strip_suffix('"')) else {
                return Err(EvalError::new(*node.span(), BadString(literal.into())));
            };

            Ok(Expr::String(Cow::Borrowed(RStr::new(value))))
        }
        Unary => {
            let op = it.next().ok_or_else(missing(ExpectedOperator))?;

            if op.value() != Not {
                return Err(EvalError::new(*node.span(), UnexpectedOperator(op.value())));
            }

            let rhs = it.next().ok_or_else(missing(Missing(Lookup)))?;
            let rhs = eval_node(rhs, source, eval)?;
            Ok(Expr::Bool(!rhs.as_bool()))
        }
        Binary => {
            let first = it.next().ok_or_else(missing(Missing(Lookup)))?;
            let mut lhs = eval_node(first, source, eval)?;

            while let Some(op) = it.next() {
                let op = op.first().ok_or_else(missing(ExpectedOperator))?.value();
                let rhs = it.next().ok_or_else(missing(Missing(Lookup)))?;

                // The right side isn't evaluated unless it is what decides.
                match op {
                    And if !lhs.as_bool() => continue,
                    Or if lhs.as_bool() => continue,
                    _ => {}
                }

                let rhs = eval_node(rhs, source, eval)?;

                let is_true = match op {
                    And | Or => {
                        lhs = rhs;
                        continue;
                    }
                    Eq => lhs.compare(&rhs) == Some(Ordering::Equal),
                    Neq => lhs.compare(&rhs) != Some(Ordering::Equal),
                    Less => lhs.compare(&rhs).is_some_and(Ordering::is_lt),
                    LessEqual => lhs.compare(&rhs).is_some_and(Ordering::is_le),
                    Greater => lhs.compare(&rhs).is_some_and(Ordering::is_gt),
                    GreaterEqual => lhs.compare(&rhs).is_some_and(Ordering::is_ge),
                    what => return Err(EvalError::new(*node.span(), UnexpectedOperator(what))),
                };

                lhs = Expr::Bool(is_true);
            }

            Ok(lhs)
        }
        _ => Err(EvalError::new(*node.span(), ExpectedExpression)),
    }
}

/// Eval a tree emitting all available expressions parsed from it.
pub(super) fn eval<'a, 'b: 'a>(
    tree: &'a Tree<Syntax, FlavorDefault>,
    source: &'b str,
    eval: &'b Eval,
) -> impl Iterator<Item = Result<Expr<'b>, EvalError>> + 'a {
    tree.children()
        .skip_tokens()
        .map(move |node| eval_node(node, source, eval))
}
