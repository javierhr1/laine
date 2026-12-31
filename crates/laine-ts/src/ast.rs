use std::collections::HashSet;

use oxc_ast::ast::{CallExpression, ChainElement, Expression, MemberExpression};
use oxc_span::{GetSpan, Span};

pub(crate) enum MemberRoot<'e, 'a> {
    Identifier(&'e str),
    Call {
        call: &'e CallExpression<'a>,
        awaited: bool,
    },
}

pub(crate) struct MemberChain<'e, 'a> {
    pub root: MemberRoot<'e, 'a>,
    pub segments: Vec<String>,
    pub read_span: Span,
}

// Unwrap syntax that preserves the underlying expression.
pub(crate) fn unwrap_expr<'e, 'a>(expr: &'e Expression<'a>) -> &'e Expression<'a> {
    unwrap_with_await(expr).0
}

// Track whether the wrappers around this expression include an await.
pub(crate) fn unwrap_with_await<'e, 'a>(
    mut expr: &'e Expression<'a>,
) -> (&'e Expression<'a>, bool) {
    let mut awaited = false;
    loop {
        expr = match expr {
            Expression::AwaitExpression(aw) => {
                awaited = true;
                &aw.argument
            }
            Expression::ParenthesizedExpression(p) => &p.expression,
            Expression::TSAsExpression(ts) => &ts.expression,
            Expression::TSSatisfiesExpression(ts) => &ts.expression,
            Expression::TSTypeAssertion(ts) => &ts.expression,
            Expression::TSNonNullExpression(ts) => &ts.expression,
            Expression::ChainExpression(chain) => match &chain.expression {
                ChainElement::TSNonNullExpression(ts) => &ts.expression,
                _ => return (expr, awaited),
            },
            _ => return (expr, awaited),
        };
    }
}

// Identify member expressions inside and outside optional chains.
fn member_expression<'e, 'a>(expr: &'e Expression<'a>) -> Option<&'e MemberExpression<'a>> {
    match expr {
        Expression::ChainExpression(chain) => chain.expression.as_member_expression(),
        _ => expr.as_member_expression(),
    }
}

// Get a literal property and its source span without splitting bracket keys on dots.
fn member_key<'e>(member: &'e MemberExpression<'_>) -> Option<(&'e str, Span)> {
    match member {
        MemberExpression::StaticMemberExpression(member) => {
            Some((member.property.name.as_str(), member.property.span))
        }
        MemberExpression::ComputedMemberExpression(member) => {
            let key = match &member.expression {
                Expression::StringLiteral(lit) => lit.value.as_str()?,
                Expression::TemplateLiteral(tpl) if tpl.expressions.is_empty() => {
                    tpl.quasis.first()?.value.cooked.as_ref()?.as_str()?
                }
                _ => return None,
            };
            (!key.is_empty() && !key.contains('.')).then_some((key, member.expression.span()))
        }
        MemberExpression::PrivateFieldExpression(_) => None,
    }
}

// Follow literal members to an identifier or call and keep the location of the read.
pub(crate) fn extract_member_chain<'e, 'a>(
    expr: &'e Expression<'a>,
) -> Option<MemberChain<'e, 'a>> {
    let mut segments = Vec::new();
    let mut property_span = None;
    let (mut current, mut awaited) = unwrap_with_await(expr);
    while let Some(member) = member_expression(current) {
        let (key, span) = member_key(member)?;
        property_span.get_or_insert(span);
        segments.push(key.to_string());
        (current, awaited) = unwrap_with_await(member.object());
    }

    let property_span = property_span?;
    let (root, read_span) = match current {
        Expression::Identifier(ident) => (MemberRoot::Identifier(ident.name.as_str()), expr.span()),
        Expression::CallExpression(call) => (MemberRoot::Call { call, awaited }, property_span),
        _ => return None,
    };
    segments.reverse();
    Some(MemberChain {
        root,
        segments,
        read_span,
    })
}

// Restrict helper-parameter and import scanners to chains rooted at a named binding.
pub(crate) fn extract_identifier_chain(expr: &Expression<'_>) -> Option<(String, Vec<String>)> {
    let chain = extract_member_chain(expr)?;
    match chain.root {
        MemberRoot::Identifier(name) => Some((name.to_string(), chain.segments)),
        MemberRoot::Call { .. } => None,
    }
}

// Suppress duplicate reads from the inner pieces of a chain already handled by a visitor.
pub(crate) fn mark_inner_member_spans(expr: &Expression<'_>, seen: &mut HashSet<u32>) {
    let mut current = unwrap_expr(expr);
    while let Some(member) = member_expression(current) {
        seen.insert(current.span().start);
        seen.insert(member.span().start);
        current = unwrap_expr(member.object());
    }
}

// Join payload segments with an existing field prefix.
pub(crate) fn join_field_path(prefix: &str, segments: &[String]) -> String {
    if prefix.is_empty() {
        segments.join(".")
    } else if segments.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}.{}", segments.join("."))
    }
}

// Recognize Nuxt's synchronously accessible data wrapper.
pub(crate) fn is_use_fetch_call(call: &CallExpression<'_>) -> bool {
    let name = match unwrap_expr(&call.callee) {
        Expression::Identifier(ident) => ident.name.as_str(),
        Expression::StaticMemberExpression(member) => member.property.name.as_str(),
        _ => return false,
    };
    matches!(name, "useFetch" | "useLazyFetch")
}
