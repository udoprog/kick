use std::ops::BitAndAssign;

use super::parsing::Parser;
use super::{ExprError, Syntax};

use self::Syntax::*;

#[must_use = "the outcome of parsing an expression must be handled"]
enum Outcome {
    Ok,
    Error,
}

impl BitAndAssign<Outcome> for Outcome {
    #[inline]
    fn bitand_assign(&mut self, rhs: Outcome) {
        if let Outcome::Error = *self {
            return;
        }
        *self = rhs;
    }
}

/// How tight a binary operator binds to its left and right.
fn op(syntax: Syntax) -> Option<(u8, u8)> {
    let prio = match syntax {
        Or => (1, 2),
        And => (3, 4),
        Eq | Neq => (5, 6),
        Less | LessEqual | Greater | GreaterEqual => (7, 8),
        _ => return None,
    };

    Some(prio)
}

fn is_expr_start(syntax: Syntax) -> bool {
    matches!(
        syntax,
        Ident | Number | Null | Bool | SingleString | DoubleString | OpenParen | OpenExpr
    )
}

fn expr(p: &mut Parser<'_>, min: u8) -> Result<Outcome, ExprError> {
    // Eat all available whitespace before getting a checkpoint.
    p.peek()?;

    let c = p.tree.checkpoint()?;
    let mut ok = operand(p)?;
    let mut operation = false;

    loop {
        let tok = p.peek()?;

        let min = match op(tok.syntax) {
            Some((left, right)) if left >= min => right,
            _ => break,
        };

        p.bump(Operator)?;
        ok &= expr(p, min)?;
        operation = true;
    }

    if operation {
        p.tree.close_at(c, Binary)?;
    }

    Ok(ok)
}

/// Parse what an operator applies to.
fn operand(p: &mut Parser<'_>) -> Result<Outcome, ExprError> {
    let mut ok = Outcome::Ok;

    let tok = p.peek()?;
    let c = p.tree.checkpoint()?;

    let is_name = match tok.syntax {
        Not => {
            p.bump(Not)?;
            ok &= operand(p)?;
            p.tree.close_at(c, Unary)?;
            return Ok(ok);
        }
        OpenParen => {
            ok &= group(p, CloseParen)?;
            false
        }
        OpenExpr => {
            ok &= group(p, CloseExpr)?;
            false
        }
        Ident => {
            p.bump(Ident)?;

            if p.eat(OpenParen)? {
                ok &= function(p)?;
                p.tree.close_at(c, Function)?;
                false
            } else {
                true
            }
        }
        tok @ (Number | Null | Bool | SingleString | DoubleString) => {
            p.bump(tok)?;
            return Ok(ok);
        }
        _ => {
            p.token()?;
            return Ok(Outcome::Error);
        }
    };

    let mut has_keys = false;

    while matches!(p.peek()?.syntax, Dot | OpenIndex) {
        ok &= key(p)?;
        has_keys = true;
    }

    if is_name || has_keys {
        p.tree.close_at(c, Lookup)?;
    }

    Ok(ok)
}

/// Parse `.name`, `.*`, `[value]` or `[*]`.
fn key(p: &mut Parser<'_>) -> Result<Outcome, ExprError> {
    let mut ok = Outcome::Ok;

    if p.eat(Dot)? {
        let what = p.peek()?.syntax;

        if !matches!(what, Ident | Star) {
            ok = Outcome::Error;
        }

        // Bump whatever is there anyway in the hope that we can "keep going",
        // but treat the expression as an error.
        p.bump(what)?;
        return Ok(ok);
    }

    p.token()?;
    let what = p.peek()?.syntax;
    let c = p.tree.checkpoint()?;

    if what == Star {
        p.bump(Star)?;
    } else {
        ok &= expr(p, 0)?;
        p.tree.close_at(c, Index)?;
    }

    if !p.eat(CloseIndex)? {
        ok = Outcome::Error;
    }

    Ok(ok)
}

/// Parse the arguments of a function and what closes them.
fn function(p: &mut Parser<'_>) -> Result<Outcome, ExprError> {
    let mut ok = Outcome::Ok;

    if p.eat(CloseParen)? {
        return Ok(ok);
    }

    loop {
        ok &= expr(p, 0)?;

        if p.eat(Comma)? {
            continue;
        }

        if !p.eat(CloseParen)? {
            ok = Outcome::Error;
        }

        return Ok(ok);
    }
}

fn group(p: &mut Parser, until: Syntax) -> Result<Outcome, ExprError> {
    p.token()?;
    let c = p.tree.checkpoint()?;
    let mut ok = expr(p, 0)?;
    p.tree.close_at(c, Group)?;

    if !p.eat(until)? {
        p.bump(Error)?;
        ok = Outcome::Error;
    }

    Ok(ok)
}

/// Parse the root.
pub(super) fn root(p: &mut Parser<'_>) -> Result<(), ExprError> {
    while !p.is_eof()? {
        let c = p.tree.checkpoint()?;

        if matches!(expr(p, 0)?, Outcome::Ok) {
            continue;
        }

        // Simple error recovery where we consume until we find an operator
        // which will be consumed as an expression next.
        p.advance_until(is_expr_start)?;
        p.tree.close_at(c, Error)?;
    }

    Ok(())
}
