//! Where in the source an error is told to be, as V8 does it. The compiler notes these places,
//! and [`crate::runtime`] finds what failed again by them when it words an error.

use crate::ast::{Expr, ExprOrSpread, MemberProp, PatProp, Pattern, PropKey};
use crate::lexer::Span;

/// The first byte from `at` on that is neither space nor in a comment.
pub fn skip_space(source: &str, at: u32) -> u32 {
    let text = source.as_bytes();
    let mut i = at as usize;
    loop {
        let rest = text.get(i..).unwrap_or_default();
        i += match rest {
            [byte, ..] if byte.is_ascii_whitespace() => 1,
            [b'/', b'*', inside @ ..] => match inside.windows(2).position(|two| two == b"*/") {
                Some(length) => length + 4,
                None => break,
            },
            [b'/', b'/', inside @ ..] => match inside.iter().position(|&byte| byte == b'\n') {
                Some(length) => length + 3,
                None => break,
            },
            _ => break,
        };
    }
    u32::try_from(i).unwrap_or(at)
}

/// What follows `e`.
pub fn after(source: &str, e: &Expr<'_>) -> u32 {
    skip_space(source, e.span().end)
}

/// The call of `callee`: the name of a method, a name itself, otherwise the bracket before the
/// arguments.
pub fn call(source: &str, callee: &Expr<'_>) -> u32 {
    let at = after(source, callee);
    let rest = source.as_bytes().get(at as usize..);
    if rest.is_some_and(|rest| rest.starts_with(b"?.")) {
        return skip_space(source, at + 2);
    }
    match callee {
        Expr::Member {
            prop: MemberProp::Name(name),
            span,
            ..
        } => name_place(name.len(), *span),
        Expr::Ident(_, span) => span.start,
        _ => at,
    }
}

/// What a loop or a spread iterates: the name or bracket of a member, the place of a call.
pub fn value(source: &str, e: &Expr<'_>) -> u32 {
    match e.unparen() {
        Expr::Member {
            prop: MemberProp::Name(name),
            span,
            ..
        } => name_place(name.len(), *span),
        Expr::Member {
            object,
            prop: MemberProp::Computed(_),
            ..
        } => after(source, object),
        Expr::Call { callee, .. } => call(source, callee),
        e => e.span().start,
    }
}

/// The name of `length` bytes at the end of a member expression.
pub fn name_place(length: usize, member: Span) -> u32 {
    let length = u32::try_from(length).unwrap_or(0);
    member.end.saturating_sub(length).max(member.start)
}

/// Whether the arguments are spread by the call itself: only the last one is spread.
pub fn spreads_last(args: &[ExprOrSpread<'_>]) -> bool {
    args.split_last()
        .is_some_and(|(last, others)| last.spread && !others.iter().any(|arg| arg.spread))
}

/// An object pattern: what its first property is given to, or itself.
pub fn object_pattern(
    source: &str,
    props: &[PatProp<'_>],
    rest: Option<&Pattern<'_>>,
    pattern: Span,
) -> u32 {
    let target = match props.first() {
        Some(PatProp {
            key: PropKey::Name(_) | PropKey::Number(_),
            value,
        }) => Some(value),
        Some(_) => None,
        None => rest,
    };
    let target = match target {
        Some(Pattern::Assign(target, _)) => Some(*target),
        target => target,
    };
    match target {
        Some(Pattern::Ident(_, span) | Pattern::Array { span, .. }) => span.start,
        Some(Pattern::Expr(e)) => value(source, e),
        // (Its own place may be the same as this one's.)
        Some(Pattern::Object { .. }) => skip_space(source, pattern.start + 1),
        _ => pattern.start,
    }
}

/// The value an array pattern takes apart: the value written after it in a declaration, the
/// `=` of an assignment.
pub fn array_value(source: &str, target: &Pattern<'_>, value: &Expr<'_>, declares: bool) -> u32 {
    match target {
        Pattern::Array { span, .. } if !declares => skip_space(source, span.end),
        _ => value.span().start,
    }
}
