//! column-rs's section (#27, #57, #63, #65, #67-70): `SELECT ... FROM ...
//! [[INNER|LEFT] JOIN table ON col = col ...] [WHERE ... | WHERE col IN
//! (SELECT ...)] [GROUP BY ...] [ORDER BY ...] [LIMIT ...]`, restricted to
//! the analytics subset the query VM executes. Joins are equi-joins only.
//! The only subquery form is `col IN (SELECT ...)` (a semi-join) as the
//! *entire* `WHERE` clause -- it can't be combined with other conditions
//! via `AND`/`OR`.
//!
//! **Unified on `parser::row`'s tokenizer and grammar (#57), and on its AST
//! (#153).** This module no longer has its own tokenizer, recursive-
//! descent parser, or lowered AST: [`parse`]/[`parse_explain`] parse with
//! [`super::row::parse_select`]/[`super::row::parse_explain`] (sqlite-rs's
//! own, shared with `row`) and return the resulting
//! [`super::ast::Select`] unchanged in shape -- [`crate::codegen::batch`]
//! and `crate::emit::batch` consume it directly, the same AST
//! [`crate::codegen::row`] already does. [`validate_select`] is where
//! "column's grammar becomes an enforced subset" (ADR 0002's second
//! amendment) actually happens: a `Select` outside this subset (a real
//! JOIN condition shape, `WITH`, `UNION`, non-integer `LIMIT`, ...) is
//! rejected here with
//! [`ParseError::Unsupported`], not silently miscompiled -- and, as a side
//! effect, table aliases (`FROM orders o`) are resolved in place, rewriting
//! every alias-qualified column reference to the real table name, so
//! `codegen::batch` never has to know aliases existed.
//!
//! **Window functions** (#74 follow-up): `parser::row`'s grammar parses
//! `func(...) OVER (PARTITION BY ... ORDER BY ...)` (see
//! `grammar::parse_function_call`/`window_def`); [`validate_window_call`]
//! resolves `func` against its own local name table ([`window_shape`] --
//! deliberately not `crate::codegen::batch::WindowFunc`, so this
//! validator doesn't depend on the planner) and validates its
//! argument/partition/order shape, the same subset
//! `codegen::batch::compile_window` executes. A named `OVER window_name`
//! reads as its `WINDOW` definition; an explicit frame (`ROWS`/`RANGE`/
//! `GROUPS ...`), which only the row dialect runs, is rejected with a
//! clear error, not silently ignored.
//!
//! Errors carry a [`Span`] (see `ADR 0001`/`ADR 0002` in `db-core`'s
//! `.openspec/adr/`), matching sqlite-rs's own `ParseFail`/`ParseOutcome`
//! convention: a consumer (REPL, IDE) can point at *where* parsing failed,
//! not just read a message.

use std::collections::HashMap;
use std::fmt;

use crate::parser::ast::{
    BinaryOp as AstBinOp, Expr as AstExpr, ExprKind, FunctionArgs, JoinConstraint, JoinOp,
    Literal as AstLiteral, Select, TableRefKind, UnaryOp, WindowDef,
};
use crate::parser::row::ParseOutcome;
use crate::parser::Span;

#[derive(Debug, PartialEq)]
/// Errors from the column-oriented (`codegen-batch`) query validator/parser.
pub enum ParseError {
    /// The query ended before a complete statement was read.
    UnexpectedEof {
        /// Where the input ended.
        span: Span,
    },
    /// A token or construct that is not accepted at this position.
    Unexpected {
        /// What was expected or why the token is rejected.
        message: String,
        /// Where the offending token is.
        span: Span,
    },
    /// The query parsed, but uses a construct outside column-rs's
    /// analytics subset, or one that is semantically invalid (#752): a
    /// validation rejection, not a syntax error.
    Unsupported {
        /// What is rejected and why.
        message: String,
        /// Where the rejected construct is.
        span: Span,
    },
}

impl ParseError {
    /// The location this error points at.
    pub fn span(&self) -> Span {
        match self {
            ParseError::UnexpectedEof { span }
            | ParseError::Unexpected { span, .. }
            | ParseError::Unsupported { span, .. } => *span,
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::UnexpectedEof { span } => {
                write!(
                    f,
                    "unexpected end of query at {}:{}",
                    span.line, span.column
                )
            }
            ParseError::Unexpected { message, span } => {
                write!(
                    f,
                    "unexpected token at {}:{}: {message}",
                    span.line, span.column
                )
            }
            ParseError::Unsupported { message, span } => {
                write!(f, "unsupported at {}:{}: {message}", span.line, span.column)
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// Result alias for this parser, with [`ParseError`] as the error type.
pub type Result<T> = std::result::Result<T, ParseError>;

fn unsupported(span: Span, message: String) -> ParseError {
    ParseError::Unsupported { message, span }
}

/// A (possibly qualified) column reference: `col` or `table.col`. Aliases
/// aren't resolved here -- that happens afterward, via
/// [`resolve_expr_aliases`].
fn column_name(expr: &AstExpr) -> Result<String> {
    match &expr.kind {
        ExprKind::Column {
            table: None,
            catalog: None,
            name,
        } => Ok(name.clone()),
        ExprKind::Column {
            table: Some(table),
            catalog: None,
            name,
        } => Ok(format!("{table}.{name}")),
        ExprKind::Column {
            catalog: Some(_), ..
        } => Err(unsupported(expr.span, "catalog-qualified column".into())),
        other => Err(unsupported(
            expr.span,
            format!("expected a column reference, found {}", kind_name(other)),
        )),
    }
}

/// What an expression is, for a message: never its `Debug` tree (#869).
fn kind_name(kind: &ExprKind) -> String {
    match kind {
        ExprKind::Literal(_) => "a literal".into(),
        ExprKind::FunctionCall { name, .. } => format!("a call to {name}()"),
        ExprKind::Subquery(_) | ExprKind::Exists { .. } | ExprKind::InSubquery { .. } => {
            "a subquery".into()
        }
        _ => "an expression".into(),
    }
}

fn ast_binop_allowed(op: AstBinOp, span: Span) -> Result<()> {
    match op {
        AstBinOp::Add
        | AstBinOp::Sub
        | AstBinOp::Mul
        | AstBinOp::Div
        | AstBinOp::IntDiv
        | AstBinOp::Mod
        | AstBinOp::Eq
        | AstBinOp::Ne
        | AstBinOp::Lt
        | AstBinOp::Le
        | AstBinOp::Gt
        | AstBinOp::Ge
        | AstBinOp::And
        | AstBinOp::Or
        | AstBinOp::Concat => Ok(()),
        other => Err(unsupported(span, format!("operator {other:?}"))),
    }
}

/// The column an `UNNEST` expands into when neither an `AS alias(column)`
/// nor a select-list alias names it (#802).
const UNNEST_COLUMN: &str = "unnest";

/// `UNNEST(list)` as a select item: the list expression, when `expr` is
/// exactly that call (#802).
fn select_list_unnest(expr: &AstExpr) -> Option<&AstExpr> {
    let ExprKind::FunctionCall {
        name,
        distinct: false,
        args: FunctionArgs::List(args),
        tail: None,
    } = &expr.kind
    else {
        return None;
    };
    match args.as_slice() {
        [arg] if name.eq_ignore_ascii_case("unnest") => Some(arg),
        _ => None,
    }
}

/// Canonical form of `UNNEST` (#802): exactly one `FROM` entry
/// `Join { Cross, Unnest { expr, column } }` whose `column` is the virtual
/// column the expanded values are read from. A select-list
/// `UNNEST(list) [AS a]` moves its list into such a join and becomes a
/// plain read of that column.
fn normalize_select_list_unnest(select: &mut Select) -> Result<()> {
    let Some(from) = select.from.as_mut() else {
        return Ok(());
    };
    let mut found = false;
    for col in &mut select.columns {
        let crate::parser::ast::ResultColumn::Expr { expr, alias } = col else {
            continue;
        };
        let Some(list) = select_list_unnest(expr) else {
            continue;
        };
        if found {
            return Err(unsupported(expr.span, "more than one UNNEST".into()));
        }
        found = true;
        let span = expr.span;
        from.joins.push(crate::parser::ast::Join {
            op: JoinOp::Cross,
            table: crate::parser::ast::TableRef {
                kind: TableRefKind::Unnest {
                    expr: Box::new(list.clone()),
                    column: Some(UNNEST_COLUMN.to_string()),
                },
                schema: None,
                alias: None,
                span,
            },
            constraint: None,
            natural: false,
        });
        *alias = alias.take().or_else(|| Some(UNNEST_COLUMN.to_string()));
        *expr = AstExpr {
            kind: ExprKind::Column {
                table: None,
                catalog: None,
                name: UNNEST_COLUMN.to_string(),
            },
            span,
        };
    }
    Ok(())
}

/// Rewrite `alias.col` to `real_table.col` in place, for every qualified
/// column name reachable from `expr` (recursing through every operator
/// this subset's grammar can produce). A subquery has its own `FROM`/alias
/// scope -- its column refs are resolved when *it* is validated, not
/// against the outer query's aliases. An alias mapped to `""` is dropped
/// instead (`l.label` becomes `label`): the virtual column of an `UNNEST`
/// has no table to qualify it (#802).
fn resolve_expr_aliases(expr: &mut AstExpr, aliases: &HashMap<String, String>) {
    match &mut expr.kind {
        ExprKind::Column { table, .. } => {
            if let Some(t) = table {
                if let Some(real) = aliases.get(t) {
                    if real.is_empty() {
                        *table = None;
                    } else {
                        *t = real.clone();
                    }
                }
            }
        }
        ExprKind::FunctionCall { args, tail, .. } => {
            if let FunctionArgs::List(list) = args {
                for e in list {
                    resolve_expr_aliases(e, aliases);
                }
            }
            if let Some(tail) = tail {
                if let Some(filter) = &mut tail.filter {
                    resolve_expr_aliases(filter, aliases);
                }
                if let Some(window_def) = &mut tail.over {
                    for e in &mut window_def.partition_by {
                        resolve_expr_aliases(e, aliases);
                    }
                    for term in &mut window_def.order_by {
                        resolve_expr_aliases(&mut term.expr, aliases);
                    }
                }
            }
        }
        ExprKind::Unary { expr: inner, .. } => resolve_expr_aliases(inner, aliases),
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            resolve_expr_aliases(lhs, aliases);
            resolve_expr_aliases(rhs, aliases);
        }
        ExprKind::IsNull { expr: inner, .. } => resolve_expr_aliases(inner, aliases),
        ExprKind::Paren(inner) => resolve_expr_aliases(inner, aliases),
        ExprKind::InSubquery { expr: inner, .. } => resolve_expr_aliases(inner, aliases),
        // Not part of the batch subset (rejected by `validate_expr`
        // before or regardless of alias resolution), but walked here too
        // so a `Select` this module validates is never left half-resolved.
        ExprKind::Between {
            expr: inner,
            lo,
            hi,
            ..
        } => {
            resolve_expr_aliases(inner, aliases);
            resolve_expr_aliases(lo, aliases);
            resolve_expr_aliases(hi, aliases);
        }
        ExprKind::In {
            expr: inner, list, ..
        } => {
            resolve_expr_aliases(inner, aliases);
            for e in list {
                resolve_expr_aliases(e, aliases);
            }
        }
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            resolve_expr_aliases(inner, aliases);
            resolve_expr_aliases(pattern, aliases);
            if let Some(e) = escape {
                resolve_expr_aliases(e, aliases);
            }
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                resolve_expr_aliases(o, aliases);
            }
            for (cond, result) in whens {
                resolve_expr_aliases(cond, aliases);
                resolve_expr_aliases(result, aliases);
            }
            if let Some(e) = else_ {
                resolve_expr_aliases(e, aliases);
            }
        }
        ExprKind::Cast { expr: inner, .. } | ExprKind::Collate { expr: inner, .. } => {
            resolve_expr_aliases(inner, aliases)
        }
        ExprKind::Literal(_)
        | ExprKind::Param(_)
        | ExprKind::Subquery(_)
        | ExprKind::Exists { .. }
        | ExprKind::InSubqueryMulti { .. } => {}
    }
}

/// Lowers every `x IN (a, b, ...)` and `x NOT IN (a, b, ...)` in `select` to
/// an `OR` chain of equalities and an `AND` chain of inequalities (#716),
/// and every `x [NOT] BETWEEN lo AND hi` to two comparisons (#717), so the
/// planner, the VM and the stream engine only ever see comparisons. A
/// `CASE` becomes nested `__select(cond, then, else)` calls, a simple one
/// comparing its operand with each `WHEN` value, and `NULLIF(a, b)` the
/// `CASE WHEN a = b THEN NULL ELSE a END` (#725).
/// Three-valued logic gives DuckDB's NULL behaviour: `x IN (1, NULL)` is
/// TRUE or NULL, `x NOT IN (1, NULL)` is never TRUE, a NULL `x` is NULL.
/// It runs before validation, which checks some positions (HAVING, an
/// aggregate's argument) on a clone, where a rewrite would be lost.
fn lower_in_between(select: &mut Select) -> Result<()> {
    if let Some(e) = &mut select.where_clause {
        lower_in_between_expr(e)?;
    }
    for col in &mut select.columns {
        if let crate::parser::ast::ResultColumn::Expr { expr, .. } = col {
            lower_in_between_expr(expr)?;
        }
    }
    for e in &mut select.group_by {
        lower_in_between_expr(e)?;
    }
    if let Some(e) = &mut select.having {
        lower_in_between_expr(e)?;
    }
    for term in &mut select.order_by {
        lower_in_between_expr(&mut term.expr)?;
    }
    if let Some(from_clause) = select.from.as_mut() {
        for j in &mut from_clause.joins {
            if let Some(JoinConstraint::On(e)) = &mut j.constraint {
                lower_in_between_expr(e)?;
            }
        }
    }
    Ok(())
}

/// [`lower_in_between`] for one expression: children first, then the node.
/// Both forms repeat their subject, once per comparison. That changes no
/// answer while every scalar function the subset allows is deterministic
/// (`json_extract`, `regexp_extract`, the map functions, ...); a function
/// like `random()` or `now()` would need its subject refused here.
fn lower_in_between_expr(expr: &mut AstExpr) -> Result<()> {
    match &mut expr.kind {
        ExprKind::FunctionCall { args, tail, .. } => {
            if let FunctionArgs::List(list) = args {
                for e in list {
                    lower_in_between_expr(e)?;
                }
            }
            if let Some(tail) = tail {
                if let Some(filter) = &mut tail.filter {
                    lower_in_between_expr(filter)?;
                }
                if let Some(window_def) = &mut tail.over {
                    for e in &mut window_def.partition_by {
                        lower_in_between_expr(e)?;
                    }
                    for term in &mut window_def.order_by {
                        lower_in_between_expr(&mut term.expr)?;
                    }
                }
            }
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::Paren(inner)
        | ExprKind::InSubquery { expr: inner, .. }
        | ExprKind::Cast { expr: inner, .. }
        | ExprKind::Collate { expr: inner, .. } => lower_in_between_expr(inner)?,
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            lower_in_between_expr(lhs)?;
            lower_in_between_expr(rhs)?;
        }
        ExprKind::Between {
            expr: inner,
            lo,
            hi,
            ..
        } => {
            lower_in_between_expr(inner)?;
            lower_in_between_expr(lo)?;
            lower_in_between_expr(hi)?;
        }
        ExprKind::In {
            expr: inner, list, ..
        } => {
            lower_in_between_expr(inner)?;
            for e in list {
                lower_in_between_expr(e)?;
            }
        }
        ExprKind::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            lower_in_between_expr(inner)?;
            lower_in_between_expr(pattern)?;
            if let Some(e) = escape {
                lower_in_between_expr(e)?;
            }
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                lower_in_between_expr(o)?;
            }
            for (cond, result) in whens {
                lower_in_between_expr(cond)?;
                lower_in_between_expr(result)?;
            }
            if let Some(e) = else_ {
                lower_in_between_expr(e)?;
            }
        }
        ExprKind::Column { .. }
        | ExprKind::Literal(_)
        | ExprKind::Param(_)
        | ExprKind::Subquery(_)
        | ExprKind::Exists { .. }
        | ExprKind::InSubqueryMulti { .. } => {}
    }
    if matches!(expr.kind, ExprKind::In { .. }) {
        let span = expr.span;
        let kind = std::mem::replace(&mut expr.kind, ExprKind::Literal(AstLiteral::Null));
        if let ExprKind::In {
            expr: subject,
            list,
            negated,
        } = kind
        {
            *expr = lower_in_list(span, *subject, list, negated)?;
        }
    } else if matches!(expr.kind, ExprKind::Between { .. }) {
        let span = expr.span;
        let kind = std::mem::replace(&mut expr.kind, ExprKind::Literal(AstLiteral::Null));
        if let ExprKind::Between {
            expr: subject,
            lo,
            hi,
            negated,
        } = kind
        {
            *expr = lower_between(span, *subject, *lo, *hi, negated);
        }
    } else if matches!(expr.kind, ExprKind::Case { .. }) {
        let span = expr.span;
        let kind = std::mem::replace(&mut expr.kind, ExprKind::Literal(AstLiteral::Null));
        if let ExprKind::Case {
            operand,
            whens,
            else_,
        } = kind
        {
            *expr = lower_case(span, operand.map(|o| *o), whens, else_.map(|e| *e));
        }
    } else if let ExprKind::FunctionCall {
        name,
        args: FunctionArgs::List(list),
        tail: None,
        ..
    } = &mut expr.kind
    {
        if name.eq_ignore_ascii_case("nullif") && list.len() == 2 {
            let (b, a) = (list.pop(), list.pop());
            if let (Some(a), Some(b)) = (a, b) {
                let span = expr.span;
                let null = AstExpr {
                    span,
                    kind: ExprKind::Literal(AstLiteral::Null),
                };
                let equal = AstExpr {
                    span,
                    kind: ExprKind::Binary {
                        op: AstBinOp::Eq,
                        lhs: Box::new(a.clone()),
                        rhs: Box::new(b),
                    },
                };
                *expr = select_call(span, equal, null, a);
            }
        }
    }
    Ok(())
}

/// #828: `list_aggr`'s aggregate and `list_sort`'s order are string
/// literals from a short list, refused here rather than answered with NULL
/// per row. #929: a literal `regexp_extract` pattern is checked here too,
/// so a bad one is refused even when no row reaches the call.
fn check_literal_args(name: &str, args: &[AstExpr]) -> Result<()> {
    for (i, arg) in args.iter().enumerate() {
        let value = match &arg.kind {
            ExprKind::Literal(AstLiteral::Str(s)) => Some(s.as_str()),
            _ => None,
        };
        if let (1, Some(pattern)) = (
            i,
            value.filter(|_| name.eq_ignore_ascii_case("regexp_extract")),
        ) {
            if let Some(why) = crate::functions::regexp_pattern_error(pattern) {
                return Err(unsupported(arg.span, why));
            }
        }
        if let Some(why) = crate::vm::map_fns::literal_arg_error(name, i, value) {
            return Err(unsupported(arg.span, why));
        }
        // #647: the part is checked against DuckDB's names when the
        // engine knows the column, so it must be one now.
        if i == 0
            && name.eq_ignore_ascii_case("date_trunc")
            && !matches!(
                arg.kind,
                ExprKind::Literal(AstLiteral::Str(_) | AstLiteral::Null)
            )
        {
            return Err(unsupported(
                arg.span,
                "date_trunc's part must be a quoted literal ('day', 'hour', ...)".into(),
            ));
        }
        // #1046: same for `date_part`/`extract` -- DuckDB takes a
        // constant part.
        if i == 0
            && name.eq_ignore_ascii_case("date_part")
            && !matches!(
                arg.kind,
                ExprKind::Literal(AstLiteral::Str(_) | AstLiteral::Null)
            )
        {
            return Err(unsupported(
                arg.span,
                "date_part's part must be a quoted literal ('year', 'hour', ...)".into(),
            ));
        }
    }
    Ok(())
}

/// `__select(cond, then, otherwise)` (see [`crate::functions::SELECT_FN`]).
fn select_call(span: Span, cond: AstExpr, then: AstExpr, otherwise: AstExpr) -> AstExpr {
    AstExpr {
        span,
        kind: ExprKind::FunctionCall {
            name: crate::functions::SELECT_FN.to_string(),
            distinct: false,
            args: FunctionArgs::List(vec![cond, then, otherwise]),
            tail: None,
        },
    }
}

/// `CASE [operand] WHEN c1 THEN r1 WHEN c2 THEN r2 ... [ELSE e] END` as
/// `__select(c1, r1, __select(c2, r2, ... e))`, a missing `ELSE` being NULL.
/// A simple `CASE` compares `operand` with each `WHEN` value, so a NULL
/// operand or value never matches, as in DuckDB. The operand is repeated,
/// like an `IN` subject (see [`lower_in_between_expr`]).
fn lower_case(
    span: Span,
    operand: Option<AstExpr>,
    whens: Vec<(AstExpr, AstExpr)>,
    else_: Option<AstExpr>,
) -> AstExpr {
    let mut result = else_.unwrap_or(AstExpr {
        span,
        kind: ExprKind::Literal(AstLiteral::Null),
    });
    for (cond, then) in whens.into_iter().rev() {
        let cond = match &operand {
            Some(operand) => AstExpr {
                span: cond.span,
                kind: ExprKind::Binary {
                    op: AstBinOp::Eq,
                    lhs: Box::new(operand.clone()),
                    rhs: Box::new(cond),
                },
            },
            None => cond,
        };
        result = select_call(span, cond, then, result);
    }
    result
}

/// `subject BETWEEN lo AND hi` as `subject >= lo AND subject <= hi`, or,
/// `negated`, `subject < lo OR subject > hi` (De Morgan, which holds in
/// three-valued logic: `5 NOT BETWEEN NULL AND 3` is TRUE, as in DuckDB).
fn lower_between(span: Span, subject: AstExpr, lo: AstExpr, hi: AstExpr, negated: bool) -> AstExpr {
    let (lo_op, hi_op, join) = if negated {
        (AstBinOp::Lt, AstBinOp::Gt, AstBinOp::Or)
    } else {
        (AstBinOp::Ge, AstBinOp::Le, AstBinOp::And)
    };
    let compare = |op: AstBinOp, subject: AstExpr, bound: AstExpr| AstExpr {
        span: bound.span,
        kind: ExprKind::Binary {
            op,
            lhs: Box::new(subject),
            rhs: Box::new(bound),
        },
    };
    AstExpr {
        span,
        kind: ExprKind::Binary {
            op: join,
            lhs: Box::new(compare(lo_op, subject.clone(), lo)),
            rhs: Box::new(compare(hi_op, subject, hi)),
        },
    }
}

/// `subject IN (list)` as `subject = a OR subject = b ...`, or, `negated`,
/// `subject <> a AND subject <> b ...` (De Morgan, which holds in
/// three-valued logic).
///
/// The joins form a balanced tree, not a left-deep chain: a chain is as deep
/// as the list is long, and every recursive pass over it (validation, clone,
/// drop, the batch planner) overflowed a 2 MiB stack at about 1,000 items
/// (#901). `OR` and `AND` are associative in three-valued logic and the
/// leaves keep their left-to-right order, so the result and the order in
/// which items convert are unchanged.
fn lower_in_list(
    span: Span,
    subject: AstExpr,
    list: Vec<AstExpr>,
    negated: bool,
) -> Result<AstExpr> {
    let (cmp, join) = if negated {
        (AstBinOp::Ne, AstBinOp::And)
    } else {
        (AstBinOp::Eq, AstBinOp::Or)
    };
    if list.is_empty() {
        return Err(unsupported(span, "IN with an empty list".into()));
    }
    let mut level: Vec<AstExpr> = list
        .into_iter()
        .map(|item| AstExpr {
            span: item.span,
            kind: ExprKind::Binary {
                op: cmp,
                lhs: Box::new(subject.clone()),
                rhs: Box::new(item),
            },
        })
        .collect();
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        let mut pairs = level.into_iter();
        while let Some(lhs) = pairs.next() {
            next.push(match pairs.next() {
                Some(rhs) => AstExpr {
                    span,
                    kind: ExprKind::Binary {
                        op: join,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                },
                None => lhs,
            });
        }
        level = next;
    }
    level
        .pop()
        .ok_or_else(|| unsupported(span, "IN with an empty list".into()))
}

/// Extract `(left_col, right_col)` from a `JOIN ... ON <expr>` condition.
fn extract_equi_join(expr: &AstExpr) -> Result<(String, String)> {
    match &expr.kind {
        ExprKind::Binary {
            op: AstBinOp::Eq,
            lhs,
            rhs,
        } => Ok((column_name(lhs)?, column_name(rhs)?)),
        _ => Err(unsupported(expr.span, "JOIN ON must be col = col".into())),
    }
}

/// The batch planner's known aggregate function names -- a local,
/// name-only list (not `vm::batch::AggFunc`) so this validator doesn't
/// pull in the VM as a dependency; `codegen::batch` re-resolves the same
/// names into its own `AggFunc` independently.
fn is_known_agg_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT" | "SUM" | "AVG" | "MIN" | "MAX" | "APPROX_COUNT_DISTINCT"
    )
}

/// Validates an aggregate `FunctionCall` (`COUNT(x)`, `COUNT(*)`, ...):
/// a known aggregate name, and exactly one column or `(*)` (`COUNT` only).
/// `DISTINCT` inside an aggregate is `COUNT(DISTINCT x)` only (#633):
/// `COUNT(DISTINCT *)` has nothing to be distinct over, and `SUM`/`AVG`/
/// `MIN`/`MAX(DISTINCT ...)` are not implemented.
fn validate_distinct(span: Span, name: &str, distinct: bool, args: &FunctionArgs) -> Result<()> {
    if distinct && !(name.eq_ignore_ascii_case("COUNT") && matches!(args, FunctionArgs::List(_))) {
        return Err(unsupported(
            span,
            format!("{name}(DISTINCT ...): only COUNT(DISTINCT x) is supported"),
        ));
    }
    Ok(())
}

fn validate_aggregate_call(span: Span, name: &str, args: &FunctionArgs) -> Result<()> {
    if !is_known_agg_name(name) {
        return Err(unsupported(span, format!("unknown function {name}")));
    }
    match args {
        FunctionArgs::Star => {
            if !name.eq_ignore_ascii_case("COUNT") {
                return Err(unsupported(span, "only COUNT supports (*)".into()));
            }
            Ok(())
        }
        FunctionArgs::List(list) => match list.as_slice() {
            [one] => validate_aggregate_arg(one),
            _ => Err(unsupported(
                span,
                "an aggregate takes exactly one column or *".into(),
            )),
        },
    }
}

/// Validates an aggregate's single argument (#496): a bare column (the
/// common case, still checked via [`column_name`] for its specific error
/// message), or any expression this subset otherwise allows -- e.g.
/// `SUM(amount * 2)`. A nested aggregate (`SUM(COUNT(*))`) is rejected here
/// with a dedicated message rather than falling through to `validate_expr`,
/// which -- once it grows its own `FunctionCall` arm for #496's other half
/// (an aggregate composed with arithmetic) -- would otherwise accept it.
fn validate_aggregate_arg(expr: &AstExpr) -> Result<()> {
    match &expr.kind {
        ExprKind::Column { .. } => column_name(expr).map(|_| ()),
        ExprKind::FunctionCall { name, .. } if is_known_agg_name(name) => Err(unsupported(
            expr.span,
            format!("nested aggregate: {name} inside an aggregate argument"),
        )),
        _ => validate_expr(&mut expr.clone(), false),
    }
}

/// A window function name's argument shape -- deliberately a local,
/// name-only classification (not `codegen::batch::WindowFunc`) so this
/// validator doesn't pull in the planner as a dependency; `codegen::batch`
/// re-resolves the same names into its own `WindowFunc` independently.
enum WindowShape {
    /// `ROW_NUMBER`/`RANK`/`DENSE_RANK`: no arguments.
    Niladic,
    /// `LAG`/`LEAD`: one column plus an optional integer offset.
    LagLead,
    /// `COUNT`: one column or `(*)`.
    CountLike,
    /// `SUM`/`AVG`/`FIRST_VALUE`/`LAST_VALUE`: exactly one column.
    OneArg,
}

fn window_shape(name: &str) -> Option<WindowShape> {
    match name.to_ascii_uppercase().as_str() {
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" => Some(WindowShape::Niladic),
        "LAG" | "LEAD" => Some(WindowShape::LagLead),
        "COUNT" => Some(WindowShape::CountLike),
        "SUM" | "AVG" | "FIRST_VALUE" | "LAST_VALUE" => Some(WindowShape::OneArg),
        _ => None,
    }
}

/// Validates `name(args) OVER (window_def)`: resolves `name` against
/// [`window_shape`], validates the argument count/shape each function
/// kind expects (niladic for `ROW_NUMBER`/`RANK`/`DENSE_RANK`, one column
/// plus an optional integer offset for `LAG`/`LEAD`, one column or
/// `COUNT(*)` for the rest), and validates `window_def`'s `PARTITION
/// BY`/`ORDER BY` expressions are plain column references -- the same
/// "enforced subset" restriction the rest of this module applies (no
/// expressions, only column references).
fn validate_window_call(
    span: Span,
    name: &str,
    args: &FunctionArgs,
    window_def: &WindowDef,
) -> Result<()> {
    let shape = window_shape(name)
        .ok_or_else(|| unsupported(span, format!("unknown window function {name}")))?;

    match (&shape, args) {
        (WindowShape::Niladic, FunctionArgs::List(list)) if list.is_empty() => {}
        (WindowShape::Niladic, _) => {
            return Err(unsupported(span, format!("{name} takes no arguments")))
        }
        (WindowShape::CountLike, FunctionArgs::Star) => {}
        (_, FunctionArgs::Star) => return Err(unsupported(span, "only COUNT supports (*)".into())),
        (WindowShape::LagLead, FunctionArgs::List(list)) => match list.as_slice() {
            [one] => {
                column_name(one)?;
            }
            [one, offset_expr] => {
                column_name(one)?;
                if !matches!(offset_expr.kind, ExprKind::Literal(AstLiteral::Integer(_))) {
                    return Err(unsupported(offset_expr.span, "non-integer offset".into()));
                }
            }
            _ => return Err(unsupported(span, format!("{name} takes 1 or 2 arguments"))),
        },
        (_, FunctionArgs::List(list)) => match list.as_slice() {
            [one] => {
                column_name(one)?;
            }
            _ => {
                return Err(unsupported(
                    span,
                    "a window function takes exactly one column or *".into(),
                ))
            }
        },
    }

    if window_def.frame.is_some() {
        return Err(unsupported(
            span,
            "window frames (ROWS/RANGE/GROUPS)".into(),
        ));
    }
    for e in &window_def.partition_by {
        column_name(e)?;
    }
    for term in &window_def.order_by {
        column_name(&term.expr)?;
        if term.nulls_last.is_some() {
            return Err(unsupported(span, "NULLS FIRST/LAST".into()));
        }
    }
    Ok(())
}

/// The scalar functions this validator accepts anywhere an expression is
/// (#307, #647, #1046): the one table in
/// [`crate::functions::is_known_column_scalar`] -- this and
/// `codegen::batch::is_known_scalar_function` both delegate to it, so the
/// two cannot drift -- plus the map functions.
pub(crate) fn is_known_scalar_function(name: &str, arity: usize) -> bool {
    crate::functions::is_known_column_scalar(name, arity)
        || crate::vm::map_fns::is_map_function_call(name, arity)
}

fn arg_count(args: &FunctionArgs) -> usize {
    match args {
        FunctionArgs::Star => 0,
        FunctionArgs::List(list) => list.len(),
    }
}

fn validate_result_column(col: &mut crate::parser::ast::ResultColumn) -> Result<()> {
    use crate::parser::ast::ResultColumn;
    match col {
        ResultColumn::Star | ResultColumn::TableStar { .. } => Ok(()),
        // `alias` (#307) only renames this column's output header; it
        // doesn't change how `expr` itself validates below.
        ResultColumn::Expr { expr, alias: _ } => match &expr.kind {
            ExprKind::Column { .. } => column_name(expr).map(|_| ()),
            // #788: a numeric scalar takes any expression, aggregates
            // included, so it validates as one (the strict
            // column-or-literal check below is for the extract functions).
            ExprKind::FunctionCall {
                name,
                args,
                tail: None,
                ..
            } if crate::functions::takes_any_expression(name, arg_count(args)) => {
                validate_expr(expr, true)
            }
            ExprKind::FunctionCall {
                name,
                distinct,
                args,
                tail,
            } if matches!(tail.as_deref(), Some(t) if t.over.is_some()) => {
                if *distinct {
                    return Err(unsupported(
                        expr.span,
                        "DISTINCT inside a window function".into(),
                    ));
                }
                // The guard above makes the `else` unreachable; a typed
                // error keeps it total without an `expect` (db-core#231).
                let Some(window_def) = tail.as_deref().and_then(|t| t.over.as_ref()) else {
                    return Err(unsupported(
                        expr.span,
                        "window function call without an OVER clause".into(),
                    ));
                };
                validate_window_call(expr.span, name, args, window_def)
            }
            // A range-vector call (#308, ADR 0018 §Opcodes): stream-only,
            // like `SINCE`/`UNTIL` -- `codegen::batch`/`codegen::row`
            // reject a `Select` whose only column carries a `RANGE` tail
            // just as they reject one carrying `Select::scope`, so this
            // validator only needs to accept the shape, not decide which
            // engine may run it.
            ExprKind::FunctionCall {
                name,
                distinct,
                args,
                tail,
            } if matches!(tail.as_deref(), Some(t) if t.range.is_some()) => {
                if *distinct {
                    return Err(unsupported(
                        expr.span,
                        "DISTINCT inside a range-vector call".into(),
                    ));
                }
                // Range-vector functions (`count_over_time`, ...) only
                // exist behind `vm-stream` -- a consumer built without
                // it (column-rs's `vm-batch`-only build, per this
                // Cargo.toml's own feature-isolation comment) can't
                // execute one regardless of its name, so reject
                // unconditionally rather than pulling `vm::stream` in
                // just to validate a name it will never run. Each `cfg`
                // arm below produces the whole match arm's result, so
                // exactly one compiles -- no unreachable-code fallthrough.
                #[cfg(not(feature = "vm-stream"))]
                {
                    Err(unsupported(
                        expr.span,
                        format!("range-vector function {name}: requires the vm-stream feature"),
                    ))
                }
                #[cfg(feature = "vm-stream")]
                {
                    if crate::vm::stream::RangeAggFunc::from_name(name).is_none() {
                        return Err(unsupported(
                            expr.span,
                            format!("unknown range-vector function {name}"),
                        ));
                    }
                    match args {
                        FunctionArgs::Star => Ok(()),
                        FunctionArgs::List(list) => match list.as_slice() {
                            [] => Ok(()),
                            [arg] => match &arg.kind {
                                ExprKind::Column { .. } => column_name(arg).map(|_| ()),
                                _ => Err(unsupported(
                                    arg.span,
                                    format!("{name}(...): argument must be a bare column"),
                                )),
                            },
                            _ => Err(unsupported(
                                expr.span,
                                format!("{name}(...) takes at most one argument"),
                            )),
                        },
                    }
                }
            }
            ExprKind::FunctionCall {
                name,
                distinct,
                args,
                ..
            } if is_known_agg_name(name) => {
                validate_distinct(expr.span, name, *distinct, args)?;
                validate_aggregate_call(expr.span, name, args)
            }
            // A scalar call (#307) is validated like any other expression,
            // its arguments included: `l[-1]`, `f(g(x))` (#826).
            _ => validate_expr(expr, true),
        },
    }
}

/// A `SELECT`-list item's classification, just enough to check the
/// "columns outside an aggregate must be GROUP BY keys" rule below.
enum ItemKind {
    Column,
    Star,
    Agg,
    Window,
    Expr,
}

/// True if `expr` contains an aggregate call anywhere in its tree
/// (`SUM(x) * 2`, `SUM(x) / COUNT(*)`, #496) -- used by [`item_kind`] to
/// classify such an expression as aggregate, so the query is checked (and
/// planned) as an aggregation. It walks every node [`validate_expr`] lets
/// an aggregate sit under.
fn expr_contains_agg(expr: &AstExpr) -> bool {
    match &expr.kind {
        ExprKind::FunctionCall { name, .. } if is_known_agg_name(name) => true,
        ExprKind::FunctionCall {
            args: FunctionArgs::List(list),
            ..
        } => list.iter().any(expr_contains_agg),
        ExprKind::Binary { lhs, rhs, .. }
        | ExprKind::Is { lhs, rhs, .. }
        | ExprKind::Like {
            expr: lhs,
            pattern: rhs,
            ..
        } => expr_contains_agg(lhs) || expr_contains_agg(rhs),
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::Paren(inner) => expr_contains_agg(inner),
        _ => false,
    }
}

/// The first column `expr` reads outside an aggregate call that is not one
/// of `group_by` (#623), if any. A subexpression equal to one of the
/// `terms` written out (`id / 2` under `GROUP BY id / 2`, #869) is a key
/// as a whole, so the columns inside it are grouped.
fn ungrouped_column(
    expr: &AstExpr,
    group_by: &[String],
    terms: &[AstExpr],
) -> Result<Option<String>> {
    if !matches!(expr.kind, ExprKind::Column { .. })
        && terms.iter().any(|t| crate::parser::ast::same_expr(expr, t))
    {
        return Ok(None);
    }
    Ok(match &expr.kind {
        ExprKind::Column { .. } => {
            let name = column_name(expr)?;
            (!group_by.contains(&name)).then_some(name)
        }
        ExprKind::FunctionCall { name, .. } if is_known_agg_name(name) => None,
        ExprKind::FunctionCall {
            args: FunctionArgs::List(list),
            ..
        } => {
            for arg in list {
                if let Some(name) = ungrouped_column(arg, group_by, terms)? {
                    return Ok(Some(name));
                }
            }
            None
        }
        ExprKind::Binary { lhs, rhs, .. }
        | ExprKind::Is { lhs, rhs, .. }
        | ExprKind::Like {
            expr: lhs,
            pattern: rhs,
            ..
        } => match ungrouped_column(lhs, group_by, terms)? {
            Some(name) => Some(name),
            None => ungrouped_column(rhs, group_by, terms)?,
        },
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::Paren(inner) => ungrouped_column(inner, group_by, terms)?,
        _ => None,
    })
}

/// The names of `select`'s plain-column `GROUP BY` keys; an expression
/// key (#869) is matched as a whole by [`ungrouped_column`] instead.
fn group_column_names(select: &Select) -> Result<Vec<String>> {
    select
        .group_by
        .iter()
        .filter(|e| matches!(e.kind, ExprKind::Column { .. }))
        .map(column_name)
        .collect()
}

fn item_kind(col: &crate::parser::ast::ResultColumn) -> Result<ItemKind> {
    use crate::parser::ast::ResultColumn;
    Ok(match col {
        ResultColumn::Star | ResultColumn::TableStar { .. } => ItemKind::Star,
        ResultColumn::Expr { expr, .. } => match &expr.kind {
            // A catalog-qualified column is rejected here with its span,
            // not folded into an empty name that the GROUP BY check would
            // then compare against (db-core#232).
            ExprKind::Column { .. } => {
                column_name(expr)?;
                ItemKind::Column
            }
            ExprKind::FunctionCall { tail, .. } if matches!(tail.as_deref(), Some(t) if t.over.is_some()) => {
                ItemKind::Window
            }
            // A scalar call (#307) is a computed expression, not an
            // aggregate -- `is_known_agg_name` is the real distinction
            // `validate_result_column` already draws for the same call.
            ExprKind::FunctionCall { name, .. } if is_known_agg_name(name) => ItemKind::Agg,
            _ if expr_contains_agg(expr) => ItemKind::Agg,
            _ => ItemKind::Expr,
        },
    })
}

/// Validates a scalar expression against the batch subset. `allow_agg`
/// gates whether an aggregate `FunctionCall` reachable from here is a
/// select-item-level expression (`SUM(x) * 2`, #496 -- `true`, threaded
/// through every recursive call so a nested aggregate two `Binary` levels
/// down is still allowed) or anything else this validator reaches an
/// expression from (`WHERE`, an aggregate's own argument, ...), where an
/// aggregate is never valid regardless of nesting depth -- `false`.
fn validate_expr(expr: &mut AstExpr, allow_agg: bool) -> Result<()> {
    match &mut expr.kind {
        ExprKind::Literal(_) => Ok(()),
        ExprKind::Column {
            catalog: Some(_), ..
        } => Err(unsupported(expr.span, "catalog-qualified column".into())),
        ExprKind::Column { .. } => Ok(()),
        ExprKind::Unary {
            op: UnaryOp::Not | UnaryOp::Minus | UnaryOp::Plus,
            expr: inner,
        } => validate_expr(inner, allow_agg),
        ExprKind::Unary { op, .. } => Err(unsupported(expr.span, format!("unary operator {op:?}"))),
        // `expr IS [NOT] NULL` may parse as `Is{lhs, rhs: NULL literal,
        // negated}` instead of the dedicated `IsNull` node.
        ExprKind::Is { lhs, rhs, .. }
            if matches!(rhs.kind, ExprKind::Literal(AstLiteral::Null)) =>
        {
            validate_expr(lhs, allow_agg)
        }
        ExprKind::Binary { op, lhs, rhs } => {
            ast_binop_allowed(*op, expr.span)?;
            validate_expr(lhs, allow_agg)?;
            validate_expr(rhs, allow_agg)
        }
        ExprKind::IsNull { expr: inner, .. } => validate_expr(inner, allow_agg),
        ExprKind::Like {
            expr: inner,
            pattern,
            escape: None,
            ..
        } => {
            validate_expr(inner, allow_agg)?;
            validate_expr(pattern, allow_agg)
        }
        ExprKind::Like {
            escape: Some(_), ..
        } => Err(unsupported(expr.span, "LIKE ... ESCAPE".into())),
        ExprKind::Paren(inner) => validate_expr(inner, allow_agg),
        ExprKind::InSubquery {
            expr: inner,
            subquery,
            negated: false,
        } => {
            // The planner compiles `x IN (SELECT ...)` as a per-row semi-
            // join; an aggregate on its left would be evaluated per row
            // and never merged.
            validate_expr(inner, false)?;
            validate_select(subquery)
        }
        ExprKind::InSubquery { negated: true, .. } => {
            Err(unsupported(expr.span, "NOT IN (SELECT ...)".into()))
        }
        ExprKind::Exists { subquery, .. } => validate_select(subquery),
        // #496: an aggregate composed with arithmetic (`SUM(x) * 2`,
        // `SUM(x) + SUM(y)`, `SUM(x) / COUNT(*)`) is only valid where an
        // aggregate itself is valid (a `SELECT`-list expression), not
        // inside `WHERE` or another aggregate's argument -- `allow_agg`
        // distinguishes the two, both of which reach `validate_expr`.
        ExprKind::FunctionCall {
            name,
            distinct,
            args,
            tail: None,
        } if allow_agg && is_known_agg_name(name) => {
            if *distinct {
                return Err(unsupported(
                    expr.span,
                    "DISTINCT inside an aggregate".into(),
                ));
            }
            validate_aggregate_call(expr.span, name, args)
        }
        ExprKind::FunctionCall { name, .. } if is_known_agg_name(name) => Err(unsupported(
            expr.span,
            format!("aggregate function {name} not allowed here"),
        )),
        // #827: a list literal's elements. db-core's lists hold strings,
        // so `[1, 2]` is refused rather than turned into `['1', '2']`
        // (which would then sort `'10'` before `'9'`).
        ExprKind::FunctionCall {
            name,
            args: FunctionArgs::List(args),
            tail: None,
            ..
        } if name.eq_ignore_ascii_case("list_value") => args
            .iter()
            .find(|a| {
                !matches!(
                    a.kind,
                    ExprKind::Literal(AstLiteral::Str(_) | AstLiteral::Null)
                )
            })
            .map_or(Ok(()), |a| {
                Err(unsupported(
                    a.span,
                    "a list holds string literals or NULL (db-core lists are lists of strings)"
                        .into(),
                ))
            }),
        // A scalar function (json_extract, the map functions of #621...)
        // anywhere an expression is: `WHERE map_get_ci(h, 'host') = 'x'`.
        ExprKind::FunctionCall {
            name,
            distinct: false,
            args: FunctionArgs::List(args),
            tail: None,
        } if is_known_scalar_function(name, args.len()) => {
            check_literal_args(name, args)?;
            // Only a numeric or branching scalar may wrap an aggregate
            // (#788, #725).
            let allow = allow_agg && crate::functions::takes_any_expression(name, args.len());
            args.iter_mut().try_for_each(|a| validate_expr(a, allow))
        }
        // #1046: `CAST(x AS VARCHAR|TEXT|DATE)`. Only these are accepted;
        // the engine rewrites the cast over a TIMESTAMP column before
        // planning and refuses it over anything else, so any other type
        // stays refused here.
        ExprKind::Cast {
            expr: inner,
            type_name,
        } => {
            // The type's first word, before any size (`VARCHAR(10)`, as
            // DuckDB ignores it) or second word (`DOUBLE PRECISION`).
            let head = type_name
                .split(|c: char| c.is_whitespace() || c == '(')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            // #948: and the casts the VM answers by DuckDB's rules.
            if head == "DATE" || crate::functions::column_cast_fn(&head).is_some() {
                validate_expr(inner, allow_agg)
            } else {
                Err(unsupported(
                    expr.span,
                    format!("unsupported expression form: CAST AS {type_name}"),
                ))
            }
        }
        other => Err(unsupported(
            expr.span,
            format!("unsupported expression form: {}", kind_name(other)),
        )),
    }
}

/// Validates a `Select` parsed by [`super::row`]'s shared grammar against
/// column-rs's analytics subset, rejecting anything outside it with
/// [`ParseError::Unexpected`] -- ADR 0002's "column's grammar becomes an
/// enforced subset" (parsing succeeds, validation declines), not a second
/// parser that can't parse these constructs at all. On success, mutates
/// `select` in place to resolve every table-alias-qualified column
/// reference to the real table name (see [`resolve_expr_aliases`]), so
/// [`crate::codegen::batch`] never has to know aliases existed.
fn validate_select(select: &mut Select) -> Result<()> {
    if select.with_clause.is_some() {
        return Err(unsupported(select.span, "WITH clause".into()));
    }
    if !select.compound.is_empty() {
        return Err(unsupported(select.span, "UNION".into()));
    }
    lower_in_between(select)?;
    // (alias, real_table) in FROM-then-JOIN order; deferred into `aliases`
    // below rather than inserted directly, so a self-join (two aliases for
    // the same real table -- e.g. `log AS a JOIN log AS b`, ADR-0022,
    // #372) can be detected and excluded: rewriting both `a.col`/`b.col`
    // to the same `log.col` would collapse the only thing that
    // distinguishes the two sides, so neither alias is rewritten in that
    // case -- `a.col`/`b.col` stay literal, and a consumer that needs to
    // tell the two `log` occurrences apart (`engine::resolve`) resolves
    // them itself from the un-rewritten aliases.
    let mut alias_order: Vec<(String, String)> = Vec::new();
    let from_name;
    let mut has_cross_join = false;
    // The alias that qualifies an `UNNEST`'s column, `l` in `UNNEST(x) AS l`.
    let mut unnest_alias: Option<String> = None;
    let mut unnests = 0usize;
    normalize_select_list_unnest(select)?;
    {
        let Some(from_clause) = select.from.as_mut() else {
            return Err(unsupported(select.span, "SELECT without FROM".into()));
        };
        // db-core#95: a `FROM`-subquery's mandatory alias is the name the
        // enclosing query refers to it by, so it takes `from_name`'s place
        // in the alias table below.
        from_name = match &mut from_clause.first.kind {
            TableRefKind::Name(name) => name.clone(),
            TableRefKind::Subquery(subselect) => {
                let Some(alias) = from_clause.first.alias.clone() else {
                    return Err(unsupported(
                        from_clause.first.span,
                        "a subquery in FROM requires an alias".into(),
                    ));
                };
                validate_select(subselect)?;
                alias
            }
            TableRefKind::Unnest { .. } => {
                return Err(unsupported(
                    from_clause.first.span,
                    "UNNEST needs a table before it in FROM".into(),
                ))
            }
        };
        if let Some(alias) = &from_clause.first.alias {
            alias_order.push((alias.clone(), from_name.clone()));
        }

        for j in &mut from_clause.joins {
            if j.natural {
                return Err(unsupported(j.table.span, "NATURAL join".into()));
            }
            let table = match &mut j.table.kind {
                TableRefKind::Name(table) => table.clone(),
                TableRefKind::Subquery(_) => {
                    return Err(unsupported(j.table.span, "subquery in JOIN".into()))
                }
                TableRefKind::Unnest { expr, column } => {
                    unnests = unnests.saturating_add(1);
                    if unnests > 1 {
                        return Err(unsupported(j.table.span, "more than one UNNEST".into()));
                    }
                    if j.op != JoinOp::Cross || j.constraint.is_some() {
                        return Err(unsupported(
                            j.table.span,
                            "UNNEST takes a comma or CROSS JOIN, no ON".into(),
                        ));
                    }
                    if matches!(expr.kind, ExprKind::Literal(_)) {
                        return Err(unsupported(
                            j.table.span,
                            "UNNEST of a literal: it expands a list column".into(),
                        ));
                    }
                    unnest_alias.clone_from(&j.table.alias);
                    if column.is_none() {
                        *column = Some(UNNEST_COLUMN.to_string());
                    }
                    continue;
                }
            };
            if let Some(alias) = &j.table.alias {
                alias_order.push((alias.clone(), table.clone()));
            }
            if j.op == JoinOp::Cross {
                has_cross_join = true;
            }
            match &j.constraint {
                Some(JoinConstraint::On(expr)) => {
                    extract_equi_join(expr)?;
                }
                // `USING (a, b)` hashes on `a` and filters on the rest after
                // the join (#771), which an outer join cannot do: its
                // unmatched rows would be dropped.
                Some(JoinConstraint::Using(columns))
                    if matches!((j.op == JoinOp::Inner, columns.len()), (false, 2..)) =>
                {
                    return Err(unsupported(
                        j.table.span,
                        "USING with several columns is supported on an INNER JOIN only".into(),
                    ))
                }
                Some(JoinConstraint::Using(_)) => {}
                None if j.op == JoinOp::Cross => {}
                None => return Err(unsupported(j.table.span, "join without ON".into())),
            }
        }
    }

    let mut real_name_counts: HashMap<String, usize> = HashMap::new();
    for (_, real) in &alias_order {
        let count = real_name_counts.entry(real.clone()).or_insert(0);
        *count = count.saturating_add(1);
    }
    let mut aliases: HashMap<String, String> = HashMap::new();
    for (alias, real) in alias_order {
        if real_name_counts.get(&real) == Some(&1) {
            aliases.insert(alias, real);
        }
    }

    if let Some(alias) = unnest_alias {
        aliases.insert(alias, String::new());
    }

    if !aliases.is_empty() {
        if let Some(where_clause) = &mut select.where_clause {
            resolve_expr_aliases(where_clause, &aliases);
        }
        for col in &mut select.columns {
            if let crate::parser::ast::ResultColumn::Expr { expr, .. } = col {
                resolve_expr_aliases(expr, &aliases);
            }
        }
        for e in &mut select.group_by {
            resolve_expr_aliases(e, &aliases);
        }
        if let Some(having) = &mut select.having {
            resolve_expr_aliases(having, &aliases);
        }
        for term in &mut select.order_by {
            resolve_expr_aliases(&mut term.expr, &aliases);
        }
        if let Some(from_clause) = select.from.as_mut() {
            for j in &mut from_clause.joins {
                if let Some(JoinConstraint::On(expr)) = &mut j.constraint {
                    resolve_expr_aliases(expr, &aliases);
                }
                if let TableRefKind::Unnest { expr, .. } = &mut j.table.kind {
                    resolve_expr_aliases(expr, &aliases);
                }
            }
        }
    }

    if let Some(where_clause) = &mut select.where_clause {
        validate_expr(where_clause, false)?;
    }

    resolve_group_by_ordinals(select)?;
    for (i, e) in select.group_by.iter_mut().enumerate() {
        validate_group_term(e, i)?;
    }

    resolve_order_by_ordinals(select)?;
    order_by_select_items_as_positions(select);

    // Each term (#645: any number, most significant first) is a column,
    // an aggregate, or a select item's position (#930).
    for term in &select.order_by {
        if term.nulls_last.is_some() {
            return Err(unsupported(select.span, "NULLS FIRST/LAST".into()));
        }
        match &term.expr.kind {
            ExprKind::Column { .. } => {
                column_name(&term.expr)?;
            }
            // In range: `resolve_order_by_ordinals` checked it.
            ExprKind::Literal(AstLiteral::Integer(_)) => {}
            ExprKind::FunctionCall {
                name,
                distinct,
                args,
                tail,
            } if is_known_agg_name(name)
                && !matches!(tail.as_deref(), Some(t) if t.over.is_some()) =>
            {
                validate_distinct(term.expr.span, name, *distinct, args)?;
                validate_aggregate_call(term.expr.span, name, args)?;
            }
            _ => {
                return Err(unsupported(
                    term.expr.span,
                    format!(
                        "an ORDER BY term must be a column, an aggregate or a select-list \
                         item; found {} that is not in the select list",
                        kind_name(&term.expr.kind)
                    ),
                ))
            }
        }
    }

    let limit_ok = match &select.limit {
        Some(l) => matches!(&l.limit.kind, ExprKind::Literal(AstLiteral::Integer(n)) if *n >= 0),
        None => true,
    };
    if let Some(l) = &select.limit {
        if !limit_ok {
            return Err(unsupported(l.limit.span, "non-integer LIMIT".into()));
        }
        if let Some(offset) = &l.offset {
            if !matches!(&offset.kind, ExprKind::Literal(AstLiteral::Integer(n)) if *n >= 0) {
                return Err(unsupported(offset.span, "non-integer OFFSET".into()));
            }
        }
    }

    if has_cross_join && select.limit.is_none() {
        return Err(unsupported(
            select.span,
            "CROSS JOIN requires a LIMIT (bounded-execution rule -- an unconditional cross \
             product has no natural row cap)"
                .into(),
        ));
    }

    for col in &mut select.columns {
        validate_result_column(col)?;
    }

    // Classify the select items for the grouping rule below. Window
    // queries have their own, separate semantics and are exempt.
    let items: Vec<ItemKind> = select
        .columns
        .iter()
        .map(item_kind)
        .collect::<Result<_>>()?;
    let has_window = items.iter().any(|c| matches!(c, ItemKind::Window));
    let has_agg = items.iter().any(|c| matches!(c, ItemKind::Agg));
    let has_expr = items.iter().any(|c| matches!(c, ItemKind::Expr));
    if has_window && has_expr {
        return Err(unsupported(
            select.span,
            "a computed expression alongside a window function is not supported".into(),
        ));
    }
    if has_agg && !has_window {
        // Standard SQL (#623): every column a select item reads outside an
        // aggregate must be a `GROUP BY` key, so the item is a function of
        // its group. A column or computed expression may also be grouped
        // by its own `AS <alias>` (#307); whether that name is the alias or
        // a real column is the planner's call (`resolve_group_by`), which
        // has the schema. Order and repetition are free; the planner
        // projects the select list from the merged keys and aggregates.
        // Without `GROUP BY` the whole input is one group, and only
        // aggregates (and expressions over them) describe it.
        let group_by = group_column_names(select)?;
        for (col, item) in select.columns.iter().zip(&items) {
            let crate::parser::ast::ResultColumn::Expr { expr, alias } = col else {
                continue;
            };
            let grouped_by_alias = alias.as_ref().is_some_and(|a| group_by.contains(a));
            let message = match item {
                ItemKind::Star | ItemKind::Window => continue,
                ItemKind::Column | ItemKind::Expr if grouped_by_alias => continue,
                ItemKind::Column if select.group_by.is_empty() => {
                    "a plain column alongside an aggregate requires GROUP BY".to_string()
                }
                ItemKind::Expr if select.group_by.is_empty() => {
                    "a computed expression alongside an aggregate requires GROUP BY".to_string()
                }
                ItemKind::Column | ItemKind::Expr | ItemKind::Agg => {
                    match ungrouped_column(expr, &group_by, &select.group_by)? {
                        Some(name) => {
                            format!("column `{name}` must be a GROUP BY key or inside an aggregate")
                        }
                        None => continue,
                    }
                }
            };
            return Err(unsupported(select.span, message));
        }
    }
    if let Some(having) = &select.having {
        validate_having(having, select, has_agg, has_window)?;
    }

    Ok(())
}

/// Rewrites each integer `ORDER BY k` term (#752) to the `k`-th select
/// item, 1-based as in SQLite: its alias when it has one -- the form the
/// planner already sorts on by label -- or its column or aggregate call.
/// Any other item (a computed expression, #930) keeps the position, which
/// the planner sorts on directly. `k` outside `1..=N` is sqlite3's "out of
/// range" error.
fn resolve_order_by_ordinals(select: &mut Select) -> Result<()> {
    let count = select.columns.len();
    for (i, term) in select.order_by.iter_mut().enumerate() {
        let ExprKind::Literal(AstLiteral::Integer(k)) = term.expr.kind else {
            continue;
        };
        let item = usize::try_from(k)
            .ok()
            .and_then(|k| k.checked_sub(1))
            .and_then(|k| select.columns.get(k))
            .ok_or_else(|| {
                unsupported(
                    term.expr.span,
                    format!(
                        "{} ORDER BY term out of range - should be between 1 and {count}",
                        ordinal(i.saturating_add(1))
                    ),
                )
            })?;
        let kind = match item {
            crate::parser::ast::ResultColumn::Expr {
                alias: Some(alias), ..
            } => ExprKind::Column {
                table: None,
                catalog: None,
                name: alias.clone(),
            },
            crate::parser::ast::ResultColumn::Expr { expr, alias: None } => match &expr.kind {
                ExprKind::Column { .. } => expr.kind.clone(),
                ExprKind::FunctionCall { name, tail, .. }
                    if is_known_agg_name(name)
                        || matches!(tail.as_deref(), Some(t) if t.over.is_some()) =>
                {
                    expr.kind.clone()
                }
                _ => continue,
            },
            _ => {
                return Err(unsupported(
                    term.expr.span,
                    format!("ORDER BY {k} refers to `*`; name the column instead"),
                ))
            }
        };
        term.expr.kind = kind;
    }
    Ok(())
}

/// Rewrites each integer `GROUP BY k` term (#869) to the `k`-th select
/// item's expression, 1-based as in DuckDB, so the planner groups on it
/// like a written-out expression and matches the item to it. `k` outside
/// `1..=N`, `*`, or an item containing an aggregate is refused.
fn resolve_group_by_ordinals(select: &mut Select) -> Result<()> {
    let count = select.columns.len();
    for (i, term) in select.group_by.iter_mut().enumerate() {
        let ExprKind::Literal(AstLiteral::Integer(k)) = term.kind else {
            continue;
        };
        let item = usize::try_from(k)
            .ok()
            .and_then(|k| k.checked_sub(1))
            .and_then(|k| select.columns.get(k))
            .ok_or_else(|| {
                unsupported(
                    term.span,
                    format!(
                        "{} GROUP BY term out of range - should be between 1 and {count}",
                        ordinal(i.saturating_add(1))
                    ),
                )
            })?;
        let crate::parser::ast::ResultColumn::Expr { expr, .. } = item else {
            return Err(unsupported(
                term.span,
                format!("GROUP BY {k} refers to `*`; name the column instead"),
            ));
        };
        if expr_contains_agg(expr) {
            return Err(unsupported(
                term.span,
                format!("GROUP BY {k} refers to an aggregate; GROUP BY cannot contain aggregates"),
            ));
        }
        *term = expr.clone();
    }
    Ok(())
}

/// Checks the `index`-th `GROUP BY` term (#869): a column, or a scalar
/// expression the select list would accept. An aggregate is refused by
/// name, as is anything else the subset can't compute, with the term's
/// position rather than a dump of its tree.
fn validate_group_term(term: &mut AstExpr, index: usize) -> Result<()> {
    if matches!(term.kind, ExprKind::Column { .. }) {
        return column_name(term).map(|_| ());
    }
    let position = ordinal(index.saturating_add(1));
    if expr_contains_agg(term) {
        return Err(unsupported(
            term.span,
            format!("{position} GROUP BY term contains an aggregate; GROUP BY cannot contain aggregates"),
        ));
    }
    validate_expr(term, false).map_err(|e| match e {
        ParseError::Unsupported { message, span } => {
            unsupported(span, format!("{position} GROUP BY term: {message}"))
        }
        other => other,
    })
}

/// Rewrites each `ORDER BY` expression written the same way as a select
/// item (#930: `ORDER BY id / 2` beside `SELECT id / 2`, spans and
/// parentheses aside) to that item's 1-based position, which the planner
/// sorts on. A column or an aggregate call keeps its own form, sorted on
/// by name or label as before.
fn order_by_select_items_as_positions(select: &mut Select) {
    for term in &mut select.order_by {
        let keep = match &term.expr.kind {
            ExprKind::Column { .. } | ExprKind::Literal(AstLiteral::Integer(_)) => true,
            ExprKind::FunctionCall { name, .. } => is_known_agg_name(name),
            _ => false,
        };
        if keep {
            continue;
        }
        let position = select.columns.iter().position(|col| {
            matches!(col, crate::parser::ast::ResultColumn::Expr { expr, .. }
                if crate::parser::ast::same_expr(expr, &term.expr))
        });
        let Some(k) = position.and_then(|p| i64::try_from(p.saturating_add(1)).ok()) else {
            continue;
        };
        term.expr.kind = ExprKind::Literal(AstLiteral::Integer(k));
    }
}

/// `1st`, `2nd`, `3rd`, `4th`, ... as sqlite3 numbers a clause's terms.
fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, r) if r != 11 => "st",
        (2, r) if r != 12 => "nd",
        (3, r) if r != 13 => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// Validates `HAVING` (#644): an expression over the groups, so the same
/// rule as a select item -- a column outside an aggregate must be a
/// `GROUP BY` key, or a select-list alias, which the planner substitutes
/// -- with aggregates allowed, `COUNT(DISTINCT x)` included. Without
/// `GROUP BY`, the query must aggregate: its one group is the whole input.
fn validate_having(
    having: &AstExpr,
    select: &Select,
    has_agg: bool,
    has_window: bool,
) -> Result<()> {
    if has_window {
        return Err(unsupported(
            having.span,
            "HAVING alongside a window function".into(),
        ));
    }
    // `validate_expr` refuses `DISTINCT` inside an expression; here a
    // `COUNT(DISTINCT x)` is checked on its own and validated as `COUNT(x)`.
    let mut plain = having.clone();
    clear_distinct(&mut plain)?;
    validate_expr(&mut plain, true)?;
    let group_by = group_column_names(select)?;
    if select.group_by.is_empty() && !has_agg && !expr_contains_agg(having) {
        return Err(unsupported(
            having.span,
            "HAVING requires GROUP BY or an aggregate".into(),
        ));
    }
    let mut known = group_by;
    known.extend(select.columns.iter().filter_map(|col| match col {
        crate::parser::ast::ResultColumn::Expr {
            alias: Some(alias), ..
        } => Some(alias.clone()),
        _ => None,
    }));
    match ungrouped_column(having, &known, &select.group_by)? {
        Some(name) => Err(unsupported(
            having.span,
            format!("column `{name}` must be a GROUP BY key or inside an aggregate"),
        )),
        None => Ok(()),
    }
}

/// Checks every `DISTINCT` aggregate call in `expr` and clears its flag.
fn clear_distinct(expr: &mut AstExpr) -> Result<()> {
    let span = expr.span;
    match &mut expr.kind {
        ExprKind::FunctionCall {
            name,
            distinct,
            args,
            ..
        } if is_known_agg_name(name) => {
            validate_distinct(span, name, *distinct, args)?;
            *distinct = false;
            Ok(())
        }
        ExprKind::Binary { lhs, rhs, .. }
        | ExprKind::Is { lhs, rhs, .. }
        | ExprKind::Like {
            expr: lhs,
            pattern: rhs,
            ..
        } => {
            clear_distinct(lhs)?;
            clear_distinct(rhs)
        }
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::IsNull { expr: inner, .. }
        | ExprKind::Paren(inner) => clear_distinct(inner),
        _ => Ok(()),
    }
}

fn from_outcome(message: String, span: Span) -> ParseError {
    ParseError::Unexpected { message, span }
}

/// Parses `sql_text`, validating it against column-rs's analytics subset
/// and resolving table aliases in place. The returned [`Select`] is the
/// same AST [`crate::codegen::row`] consumes -- there is one AST (#153).
pub fn parse(sql_text: &str) -> Result<Select> {
    match crate::parser::row::parse_select_with_subscripts(sql_text) {
        ParseOutcome::Accepted(mut select) => {
            validate_select(&mut select)?;
            Ok(*select)
        }
        ParseOutcome::Unsupported { message, span } | ParseOutcome::Invalid { message, span } => {
            Err(from_outcome(message, span))
        }
    }
}

/// Which `EXPLAIN` form (if any) prefixed a query: bare `EXPLAIN` renders
/// the compiled `Program`'s opcode listing, `EXPLAIN QUERY PLAN` renders
/// the plan tree -- two distinct outputs (#55), not a single bool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Explain {
    /// No `EXPLAIN` prefix -- run the query normally.
    None,
    /// Bare `EXPLAIN`: opcode listing.
    Opcodes,
    /// `EXPLAIN QUERY PLAN`: plan tree.
    QueryPlan,
}

/// Parses `EXPLAIN [QUERY PLAN] <select>`, returning which `EXPLAIN` form
/// (if any) prefixed it along with the parsed/validated query. The
/// distinction (#55) falls out of unifying on `row`'s grammar for free --
/// its `parse_explain_stmt` already tracks bare `EXPLAIN` vs `EXPLAIN
/// QUERY PLAN` via `ast::Explain::query_plan`.
pub fn parse_explain(sql_text: &str) -> Result<(Explain, Select)> {
    let starts_with_explain = sql_text
        .split_whitespace()
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("EXPLAIN"));
    if !starts_with_explain {
        return Ok((Explain::None, parse(sql_text)?));
    }
    match crate::parser::row::parse_explain_with_subscripts(sql_text) {
        ParseOutcome::Accepted(explain) => {
            let form = if explain.query_plan {
                Explain::QueryPlan
            } else {
                Explain::Opcodes
            };
            // This entry point's return type (`Select`) predates #524's
            // `EXPLAIN UPDATE`/`EXPLAIN DELETE` widening — `column-rs`'s
            // analytics subset has no UPDATE/DELETE codegen to hand an
            // `Update`/`Delete` body to, so those remain `Unsupported`
            // here (row's own `parse_explain`/`compile_statement` do
            // support them).
            let mut select = match explain.body {
                crate::parser::ast::ExplainBody::Select(select) => *select,
                crate::parser::ast::ExplainBody::Update(update) => {
                    return Err(unsupported(
                        update.span,
                        "EXPLAIN UPDATE is not supported here".to_string(),
                    ))
                }
                crate::parser::ast::ExplainBody::Delete(delete) => {
                    return Err(unsupported(
                        delete.span,
                        "EXPLAIN DELETE is not supported here".to_string(),
                    ))
                }
            };
            validate_select(&mut select)?;
            Ok((form, select))
        }
        ParseOutcome::Unsupported { message, span } | ParseOutcome::Invalid { message, span } => {
            Err(from_outcome(message, span))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1046: `EXTRACT(part FROM x)` lowers to the `date_part(part, x)`
    /// call, which the subset accepts; the row dialect never sees the
    /// `EXTRACT` token, so there a call to `extract` fails as sqlite3's
    /// does.
    #[test]
    fn extract_parses_as_a_date_part_call() {
        let select =
            parse("SELECT extract(year FROM ts) FROM t WHERE extract(hour FROM ts) > 3").unwrap();
        let text = format!("{}", select.columns[0]);
        assert!(text.contains("date_part('year', ts)"), "{text}");
        let w = format!("{}", select.where_clause.unwrap());
        assert!(w.contains("date_part('hour', ts) > 3"), "{w}");
    }

    /// #1046: the string and date/time families are on the allow-list in
    /// every clause an expression sits in; `date_part`'s part must be a
    /// quoted literal, and only VARCHAR/TEXT/DATE casts parse.
    #[test]
    fn string_and_time_functions_validate_everywhere() {
        for sql in [
            "SELECT lower(s), upper(s), length(s), substr(s, 1, 2), substring(s, 2), trim(s), ltrim(s, 'x'), rtrim(s), replace(s, 'a', 'b'), instr(s, 'a'), concat(s, 'x'), concat_ws('-', s, 'y') FROM t",
            "SELECT starts_with(s, 'a'), contains(s, 'b'), strpos(s, 'c'), left(s, 2), right(s, 2), lpad(s, 5, 'x'), rpad(s, 5, 'y'), split_part(s, ',', 1) FROM t",
            "SELECT year(ts), month(ts), day(ts), hour(ts), minute(ts), second(ts), date_part('year', ts), epoch(ts), epoch_ms(ts), strftime(ts, '%Y') FROM t",
            "SELECT id FROM t WHERE upper(s) = 'X' AND year(ts) = 2026 GROUP BY lower(s) HAVING count(*) > 1",
            "SELECT id, upper(s) FROM t ORDER BY upper(s), id",
            "SELECT CAST(ts AS VARCHAR), CAST(ts AS DATE), CAST(ts AS TEXT) FROM t",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
        // A non-literal date_part part, and a CAST to a type the column
        // dialect does not cast to (#948 added VARCHAR, INTEGER, BIGINT and
        // DOUBLE), stay refused.
        assert!(parse("SELECT date_part(s, ts) FROM t").is_err());
        assert!(parse("SELECT CAST(f AS REAL) FROM t").is_err());
        assert!(parse("SELECT n::REAL FROM t").is_err());
        // Math and the sqlite3-only date functions stay off (#1021).
        assert!(parse("SELECT floor(f) FROM t").is_err());
        assert!(parse("SELECT julianday(ts) FROM t").is_err());
        assert!(parse("SELECT datetime(ts) FROM t").is_err());
    }

    /// #679: `x [NOT] ILIKE p` parses as `[NOT] ilike(x, p)`, which the
    /// column subset accepts; `ILIKE ... ESCAPE` is refused.
    #[test]
    fn ilike_parses_as_a_call() {
        let select = parse("SELECT a FROM t WHERE a ILIKE 'x%' AND b NOT ILIKE 'y'").unwrap();
        let text = format!("{}", select.where_clause.unwrap());
        assert!(text.contains("ilike(a, 'x%')"), "{text}");
        assert!(text.contains("NOT ilike(b, 'y')"), "{text}");
        assert!(parse("SELECT a FROM t WHERE a ILIKE 'x' ESCAPE '!'").is_err());
    }
    // parser_column_lower_in_list_6b7539d1: `list.is_empty()`
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_list_6b7539d1__v1_an_empty_list_is_refused() {
        let err = parse("SELECT a FROM t WHERE a IN ()").unwrap_err();
        assert!(format!("{err}").contains("empty list"), "{err}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_list_6b7539d1__v2_a_non_empty_list_is_lowered() {
        assert!(parse("SELECT a FROM t WHERE a IN (1)").is_ok());
    }

    // parser_column_lower_in_list_1e9ef1e6: `level.len() > 1`
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_list_1e9ef1e6__v1_two_items_are_joined() {
        let where_clause = parse("SELECT a FROM t WHERE a IN (1, 2)")
            .unwrap()
            .where_clause
            .unwrap();
        assert_eq!(format!("{where_clause}"), "a = 1 OR a = 2");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_list_1e9ef1e6__v2_one_item_is_not_joined() {
        let where_clause = parse("SELECT a FROM t WHERE a IN (1)")
            .unwrap()
            .where_clause
            .unwrap();
        assert_eq!(format!("{where_clause}"), "a = 1");
    }

    // parser_column_lower_in_list_10248898: `let Some(lhs) = pairs.next()`
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_list_10248898__v1_a_pair_is_joined() {
        let where_clause = parse("SELECT a FROM t WHERE a NOT IN (1, 2)")
            .unwrap()
            .where_clause
            .unwrap();
        assert_eq!(format!("{where_clause}"), "a != 1 AND a != 2");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_list_10248898__v2_an_odd_item_is_carried_up() {
        // The last of five is alone at the first two levels; order is kept.
        let where_clause = parse("SELECT a FROM t WHERE a IN (1, 2, 3, 4, 5)")
            .unwrap()
            .where_clause
            .unwrap();
        assert_eq!(
            format!("{where_clause}"),
            "a = 1 OR a = 2 OR a = 3 OR a = 4 OR a = 5"
        );
    }

    /// #716: `x IN (a, b, c)` is an `OR` chain of equalities and
    /// `x NOT IN (...)` an `AND` chain of inequalities, wherever an
    /// expression sits: WHERE, HAVING, the select list, an aggregate's
    /// argument, a function's argument, a `CASE`.
    #[test]
    fn in_list_is_lowered_to_comparisons_everywhere() {
        let where_of = |sql: &str| format!("{}", parse(sql).unwrap().where_clause.unwrap());
        assert_eq!(
            where_of("SELECT a FROM t WHERE a IN (1, 2, 3)"),
            "a = 1 OR a = 2 OR a = 3"
        );
        assert_eq!(
            where_of("SELECT a FROM t WHERE a NOT IN (1, 2)"),
            "a != 1 AND a != 2"
        );
        assert_eq!(where_of("SELECT a FROM t WHERE a IN (1)"), "a = 1");
        // The items may be expressions, and the subject is repeated.
        assert_eq!(
            where_of("SELECT a FROM t WHERE a + 1 IN (b, 2 * c)"),
            "a + 1 = b OR a + 1 = 2 * c"
        );
        // Nested under other operators.
        assert_eq!(
            where_of("SELECT a FROM t WHERE NOT (a IN (1, 2)) AND b IN (3)"),
            "NOT (a = 1 OR a = 2) AND b = 3"
        );

        let select = parse("SELECT a IN (1, 2) FROM t GROUP BY a HAVING a IN (3, 4)").unwrap();
        assert_eq!(format!("{}", select.having.unwrap()), "a = 3 OR a = 4");
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected an expression column");
        };
        assert_eq!(format!("{expr}"), "a = 1 OR a = 2");

        let col_text = |sql: &str| {
            let select = parse(sql).unwrap();
            match &select.columns[0] {
                ResultColumn::Expr { expr, .. } => format!("{expr}"),
                other => format!("{other:?}"),
            }
        };
        assert_eq!(
            col_text("SELECT sum(a IN (1, 2)) FROM t"),
            "sum(a = 1 OR a = 2)"
        );
        assert_eq!(
            col_text("SELECT map_get_ci(h, 'k') IN ('x') FROM t"),
            "map_get_ci(h, 'k') = 'x'"
        );
    }

    /// #717: `x BETWEEN lo AND hi` is `x >= lo AND x <= hi`, and
    /// `x NOT BETWEEN lo AND hi` is `x < lo OR x > hi`, in every position
    /// an expression sits.
    #[test]
    fn between_is_lowered_to_comparisons_everywhere() {
        let where_of = |sql: &str| format!("{}", parse(sql).unwrap().where_clause.unwrap());
        assert_eq!(
            where_of("SELECT a FROM t WHERE a BETWEEN 1 AND 5"),
            "a >= 1 AND a <= 5"
        );
        assert_eq!(
            where_of("SELECT a FROM t WHERE a NOT BETWEEN 1 AND 5"),
            "a < 1 OR a > 5"
        );
        // Bounds and subject may be expressions; the subject is repeated.
        assert_eq!(
            where_of("SELECT a FROM t WHERE a + 1 BETWEEN b AND 2 * c"),
            "a + 1 >= b AND a + 1 <= 2 * c"
        );
        // Nested under other operators, and next to an IN list.
        assert_eq!(
            where_of("SELECT a FROM t WHERE NOT (a BETWEEN 1 AND 2) OR b IN (3)"),
            "NOT (a >= 1 AND a <= 2) OR b = 3"
        );

        let select =
            parse("SELECT a BETWEEN 1 AND 2 FROM t GROUP BY a HAVING a BETWEEN 3 AND 4").unwrap();
        assert_eq!(format!("{}", select.having.unwrap()), "a >= 3 AND a <= 4");
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected an expression column");
        };
        assert_eq!(format!("{expr}"), "a >= 1 AND a <= 2");
        let select = parse("SELECT map_get_ci(h, 'k') BETWEEN 'a' AND 'b' FROM t").unwrap();
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected an expression column");
        };
        assert_eq!(
            format!("{expr}"),
            "map_get_ci(h, 'k') >= 'a' AND map_get_ci(h, 'k') <= 'b'"
        );
    }

    /// #725: `CASE` is `__select(cond, then, else)`, one per `WHEN`, NULL
    /// for a missing `ELSE`, in every position an expression sits.
    #[test]
    fn case_is_lowered_to_nested_selects_everywhere() {
        let where_of = |sql: &str| format!("{}", parse(sql).unwrap().where_clause.unwrap());
        assert_eq!(
            where_of("SELECT a FROM t WHERE CASE WHEN a > 1 THEN b ELSE c END"),
            "__select(a > 1, b, c)"
        );
        assert_eq!(
            where_of("SELECT a FROM t WHERE CASE WHEN a > 1 THEN b END"),
            "__select(a > 1, b, NULL)"
        );
        assert_eq!(
            where_of(
                "SELECT a FROM t WHERE CASE WHEN a > 1 THEN 1 WHEN a > 0 THEN 2 ELSE 3 END = 2"
            ),
            "__select(a > 1, 1, __select(a > 0, 2, 3)) = 2"
        );
        // A simple CASE compares its operand with each WHEN value.
        assert_eq!(
            where_of("SELECT a FROM t WHERE CASE a WHEN 1 THEN 'x' WHEN NULL THEN 'y' END = 'x'"),
            "__select(a = 1, 'x', __select(a = NULL, 'y', NULL)) = 'x'"
        );
        // Under another CASE, an IN list and a BETWEEN.
        assert_eq!(
            where_of(
                "SELECT a FROM t WHERE CASE WHEN a IN (1, 2) THEN a BETWEEN 0 AND 5 ELSE false END"
            ),
            "__select(a = 1 OR a = 2, a >= 0 AND a <= 5, FALSE)"
        );

        let select = parse(
            "SELECT sum(CASE WHEN a > 0 THEN 1 ELSE 0 END) FROM t GROUP BY b HAVING CASE WHEN sum(a) > 1 THEN true ELSE false END",
        )
        .unwrap();
        assert_eq!(
            format!("{}", select.having.unwrap()),
            "__select(sum(a) > 1, TRUE, FALSE)"
        );
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected an expression column");
        };
        assert_eq!(format!("{expr}"), "sum(__select(a > 0, 1, 0))");
    }

    /// #725: `NULLIF(a, b)` is `CASE WHEN a = b THEN NULL ELSE a END`;
    /// `COALESCE` and `IFNULL` stay calls the planner compiles itself.
    #[test]
    fn nullif_is_lowered_and_coalesce_is_kept() {
        let where_of = |sql: &str| format!("{}", parse(sql).unwrap().where_clause.unwrap());
        assert_eq!(
            where_of("SELECT a FROM t WHERE NULLIF(a, 0) > 1"),
            "__select(a = 0, NULL, a) > 1"
        );
        assert_eq!(
            where_of("SELECT a FROM t WHERE COALESCE(a, b, 0) > 1"),
            "COALESCE(a, b, 0) > 1"
        );
        assert_eq!(
            where_of("SELECT a FROM t WHERE IFNULL(a, 0) > 1"),
            "IFNULL(a, 0) > 1"
        );
        // One argument is not a COALESCE of the dialect.
        assert!(parse("SELECT a FROM t WHERE COALESCE(a) > 1").is_err());
        // A branching scalar may wrap an aggregate, like ROUND (#788).
        assert!(parse("SELECT COALESCE(sum(a), 0) FROM t").is_ok());
        assert!(parse("SELECT CASE WHEN sum(a) > 1 THEN 1 ELSE 0 END FROM t").is_ok());
        // ...but not in a WHERE.
        assert!(parse("SELECT a FROM t WHERE COALESCE(sum(a), 0) > 1").is_err());
    }

    // parser_column_lower_in_between_expr_4b4fcdd9 (the NULLIF arm):
    // `name.eq_ignore_ascii_case("nullif") && list.len() == 2`
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_between_expr_4b4fcdd9__v1_nullif_of_two_is_lowered() {
        let where_clause = parse("SELECT a FROM t WHERE nullif(a, 0) > 1")
            .unwrap()
            .where_clause
            .unwrap();
        assert_eq!(format!("{where_clause}"), "__select(a = 0, NULL, a) > 1");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_between_expr_4b4fcdd9__v2_nullif_of_one_is_left_to_be_refused()
    {
        // Not lowered, and no such function in the dialect.
        assert!(parse("SELECT a FROM t WHERE nullif(a) > 1").is_err());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_lower_in_between_expr_4b4fcdd9__v3_another_function_is_kept() {
        let where_clause = parse("SELECT a FROM t WHERE abs(a) > 1")
            .unwrap()
            .where_clause
            .unwrap();
        assert_eq!(format!("{where_clause}"), "abs(a) > 1");
    }

    /// #716: an `IN` list is left alone where it is not the column
    /// subset's `IN (list)`: a subquery keeps its own rules, and an empty
    /// list is a syntax error in DuckDB too.
    #[test]
    fn in_subquery_is_untouched_and_an_empty_list_is_refused() {
        let select = parse("SELECT a FROM t WHERE a IN (SELECT b FROM u)").unwrap();
        assert!(matches!(
            select.where_clause.unwrap().kind,
            ExprKind::InSubquery { .. }
        ));
        let err = parse("SELECT a FROM t WHERE a IN ()").unwrap_err();
        assert!(format!("{err}").contains("empty list"), "{err}");
        // NOT IN (SELECT ...) is still refused, as before.
        assert!(parse("SELECT a FROM t WHERE a NOT IN (SELECT b FROM u)").is_err());
    }

    use crate::parser::ast::ResultColumn;

    /// #621: `m['k']` is `map_extract_value(m, 'k')`, and a scalar
    /// function is allowed in WHERE.
    #[test]
    fn a_subscript_parses_as_map_extract_value() {
        let select = parse("SELECT h['k'] FROM t WHERE map_get_ci(h, 'Host') = 'x'").unwrap();
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected an expression column");
        };
        let ExprKind::FunctionCall { name, args, .. } = &expr.kind else {
            panic!("expected a call, got {:?}", expr.kind);
        };
        assert_eq!(name, "map_extract_value");
        let FunctionArgs::List(args) = args else {
            panic!("expected arguments");
        };
        assert!(matches!(&args[1].kind, ExprKind::Literal(AstLiteral::Str(k)) if k == "k"));
        assert!(parse("SELECT h['k' FROM t").is_err());
        // Unknown functions are still refused, in WHERE too.
        assert!(parse("SELECT a FROM t WHERE nosuch(a) = 1").is_err());
    }

    /// Test-only helper: the bare (possibly qualified) column name behind
    /// one `SELECT`-list item, or `None` if it isn't a plain column.
    fn bare_col(rc: &ResultColumn) -> Option<String> {
        match rc {
            ResultColumn::Expr { expr, alias: None }
                if matches!(expr.kind, ExprKind::Column { .. }) =>
            {
                column_name(expr).ok()
            }
            _ => None,
        }
    }

    fn col_names(select: &Select) -> Vec<String> {
        select.columns.iter().filter_map(bare_col).collect()
    }

    fn is_star(rc: &ResultColumn) -> bool {
        matches!(rc, ResultColumn::Star)
    }

    /// The table this `FROM`/subquery-alias resolves to.
    fn from_name(select: &Select) -> &str {
        let from = select.from.as_ref().unwrap();
        match &from.first.kind {
            TableRefKind::Name(name) => name,
            TableRefKind::Subquery(_) | TableRefKind::Unnest { .. } => {
                from.first.alias.as_deref().unwrap()
            }
        }
    }

    fn where_expr(select: &Select) -> &AstExpr {
        select.where_clause.as_ref().unwrap()
    }

    #[test]
    fn parse_explain_distinguishes_opcodes_query_plan_and_none() {
        let (explain, query) = parse_explain("EXPLAIN SELECT id FROM orders").unwrap();
        assert_eq!(explain, Explain::Opcodes);
        assert_eq!(from_name(&query), "orders");

        let (explain, _) = parse_explain("EXPLAIN QUERY PLAN SELECT id FROM orders").unwrap();
        assert_eq!(explain, Explain::QueryPlan);

        let (explain, _) = parse_explain("SELECT id FROM orders").unwrap();
        assert_eq!(explain, Explain::None);
    }

    // #524: this entry point's return type is `Select`-only —
    // `column-rs`'s analytics subset has no UPDATE/DELETE codegen — so
    // an `EXPLAIN UPDATE`/`EXPLAIN DELETE` body is `Unsupported` here
    // even though `row`'s own `parse_explain` now accepts it.
    #[test]
    fn parse_explain_rejects_update_and_delete_bodies() {
        assert!(parse_explain("EXPLAIN UPDATE orders SET id = 1").is_err());
        assert!(parse_explain("EXPLAIN DELETE FROM orders").is_err());
    }

    #[test]
    fn parses_columns_and_where() {
        let q = parse("SELECT id, amount FROM orders WHERE amount > 10").unwrap();
        assert_eq!(col_names(&q), vec!["id".to_string(), "amount".to_string()]);
        assert!(matches!(
            &where_expr(&q).kind,
            ExprKind::Binary {
                op: AstBinOp::Gt,
                ..
            }
        ));
    }

    /// The canonical form of #802: one `Unnest` join, its column named.
    fn unnest_of(q: &Select) -> (String, Option<String>) {
        let joins = &q.from.as_ref().unwrap().joins;
        assert_eq!(joins.len(), 1);
        let TableRefKind::Unnest { expr, column } = &joins[0].table.kind else {
            panic!("not an UNNEST join: {:?}", joins[0]);
        };
        (expr.to_string(), column.clone())
    }

    #[test]
    fn parses_unnest_in_from_and_the_select_list() {
        for sql in [
            "SELECT label FROM events, UNNEST(labels) AS l(label)",
            "SELECT l.label FROM events CROSS JOIN UNNEST(labels) AS l(label)",
        ] {
            let q = parse(sql).unwrap();
            assert_eq!(unnest_of(&q), ("labels".into(), Some("label".into())));
            assert_eq!(col_names(&q), vec!["label".to_string()], "{sql}");
        }
        let q = parse("SELECT id, UNNEST(labels) AS label FROM events").unwrap();
        assert_eq!(unnest_of(&q), ("labels".into(), Some("unnest".into())));
        assert!(matches!(
            &q.columns[1],
            ResultColumn::Expr { alias: Some(a), .. } if a == "label"
        ));
        let q = parse("SELECT unnest FROM events, UNNEST(labels)").unwrap();
        assert_eq!(unnest_of(&q), ("labels".into(), Some("unnest".into())));
    }

    // parser_column_validate_select_7ae16433 (`validate_select`):
    // `j.op != JoinOp::Cross || j.constraint.is_some()` (#802).
    fn revalidated_unnest_join(op: JoinOp, constraint: Option<JoinConstraint>) -> Result<()> {
        let mut q = parse("SELECT label FROM events, UNNEST(labels) AS l(label)").unwrap();
        let join = &mut q.from.as_mut().unwrap().joins[0];
        join.op = op;
        join.constraint = constraint;
        validate_select(&mut q)
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_7ae16433__v1_a_cross_join_without_a_condition_is_an_unnest(
    ) {
        assert!(revalidated_unnest_join(JoinOp::Cross, None).is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_7ae16433__v2_another_join_kind_is_rejected() {
        assert!(revalidated_unnest_join(JoinOp::Left, None).is_err());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_7ae16433__v3_a_condition_is_rejected() {
        let one = AstExpr {
            kind: ExprKind::Literal(AstLiteral::Integer(1)),
            span: Span::UNKNOWN,
        };
        assert!(revalidated_unnest_join(JoinOp::Cross, Some(JoinConstraint::On(one))).is_err());
    }

    #[test]
    fn rejects_unsupported_unnest_shapes() {
        for sql in [
            "SELECT id FROM events, UNNEST(a) AS x(x), UNNEST(b) AS y(y)",
            "SELECT UNNEST(a), UNNEST(b) FROM events",
            "SELECT id FROM events, UNNEST(a) AS x(x) UNNEST(b)",
            "SELECT id FROM events LEFT JOIN UNNEST(a) AS x(x) ON 1 = 1",
            "SELECT id FROM UNNEST(a) AS x(x)",
            "SELECT id FROM events, UNNEST(a) AS x(x, y)",
            "SELECT id FROM events, UNNEST('a') AS x(x)",
        ] {
            assert!(parse(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn parses_unary_minus() {
        let q = parse("SELECT id FROM orders WHERE amount = -5").unwrap();
        let ExprKind::Binary { op, rhs, .. } = &where_expr(&q).kind else {
            panic!("expected Binary")
        };
        assert_eq!(*op, AstBinOp::Eq);
        assert!(matches!(
            rhs.kind,
            ExprKind::Unary {
                op: UnaryOp::Minus,
                ..
            }
        ));
    }

    #[test]
    fn unary_minus_is_chainable_and_unary_plus_is_a_no_op() {
        let q = parse("SELECT id FROM orders WHERE amount = - -5").unwrap();
        let ExprKind::Binary { rhs, .. } = &where_expr(&q).kind else {
            panic!("expected Binary")
        };
        let ExprKind::Unary {
            op: UnaryOp::Minus,
            expr: inner,
        } = &rhs.kind
        else {
            panic!("expected outer unary minus")
        };
        assert!(matches!(
            inner.kind,
            ExprKind::Unary {
                op: UnaryOp::Minus,
                ..
            }
        ));

        let q = parse("SELECT id FROM orders WHERE amount = +5").unwrap();
        let ExprKind::Binary { rhs, .. } = &where_expr(&q).kind else {
            panic!("expected Binary")
        };
        // Unary `+` is validated as a no-op (accepted, not rejected) but
        // -- unlike the retired `expr::Expr` lowering -- is no longer
        // rewritten away: `codegen::batch::compile_expr` treats it as a
        // pass-through at compile time instead.
        assert!(matches!(
            rhs.kind,
            ExprKind::Unary {
                op: UnaryOp::Plus,
                ..
            }
        ));
    }

    #[test]
    fn unary_minus_binds_tighter_than_multiplication() {
        let q = parse("SELECT id FROM orders WHERE amount = -2 * 3").unwrap();
        let ExprKind::Binary { rhs, .. } = &where_expr(&q).kind else {
            panic!("expected Binary")
        };
        let ExprKind::Binary {
            op: AstBinOp::Mul,
            lhs,
            ..
        } = &rhs.kind
        else {
            panic!("expected Mul")
        };
        assert!(matches!(
            lhs.kind,
            ExprKind::Unary {
                op: UnaryOp::Minus,
                ..
            }
        ));
    }

    #[test]
    fn parses_string_concat() {
        let q = parse("SELECT id FROM orders WHERE name = 'a' || 'b'").unwrap();
        let ExprKind::Binary { rhs, .. } = &where_expr(&q).kind else {
            panic!("expected Binary")
        };
        assert!(matches!(
            rhs.kind,
            ExprKind::Binary {
                op: AstBinOp::Concat,
                ..
            }
        ));
    }

    #[test]
    fn concat_binds_tighter_than_multiplication_matching_sqlite_not_duckdb() {
        // Behavior change from unification (#57): this subset now uses
        // `row`'s (sqlite-rs's) operator precedence, where `||` binds
        // *tighter* than `*`/`/`.
        let q = parse("SELECT id FROM orders WHERE x = 2 * 3 || 'x'").unwrap();
        let ExprKind::Binary { rhs, .. } = &where_expr(&q).kind else {
            panic!("expected Binary")
        };
        let ExprKind::Binary {
            op: AstBinOp::Mul,
            rhs: inner_rhs,
            ..
        } = &rhs.kind
        else {
            panic!("expected Mul at the top")
        };
        assert!(matches!(
            inner_rhs.kind,
            ExprKind::Binary {
                op: AstBinOp::Concat,
                ..
            }
        ));
    }

    #[test]
    fn parses_group_by_aggregate() {
        let q = parse("SELECT region, SUM(amount) FROM t WHERE x > 10 GROUP BY region").unwrap();
        assert_eq!(col_names(&q), vec!["region".to_string()]);
        assert!(matches!(item_kind(&q.columns[1]).unwrap(), ItemKind::Agg));
        assert_eq!(
            q.group_by
                .iter()
                .map(|e| column_name(e).unwrap())
                .collect::<Vec<_>>(),
            vec!["region".to_string()]
        );
    }

    #[test]
    fn bare_column_with_aggregate_and_no_group_by_is_rejected() {
        let err = parse("SELECT active, MAX(id) FROM t").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }));
    }

    #[test]
    fn aggregate_only_with_no_group_by_and_no_bare_column_is_fine() {
        assert!(parse("SELECT MAX(id) FROM t").is_ok());
        assert!(parse("SELECT COUNT(*), SUM(amount) FROM t").is_ok());
    }

    #[test]
    fn bare_column_not_a_group_by_key_is_rejected() {
        let err = parse("SELECT active, SUM(amount) FROM t GROUP BY region").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }));
    }

    /// #623: the select list may name the keys in any order, and compute
    /// on them.
    #[test]
    fn select_list_group_by_keys_in_any_order_or_computed_are_accepted() {
        assert!(parse("SELECT year, region, SUM(amount) FROM t GROUP BY region, year").is_ok());
        assert!(parse("SELECT year - 1 AS y, SUM(amount) FROM t GROUP BY year").is_ok());
        // A column grouped by its own alias; the planner decides whether
        // the name is the alias or a real column.
        assert!(parse("SELECT region AS r, COUNT(*) FROM t GROUP BY r").is_ok());
    }

    /// #869: a `GROUP BY` term may be an expression; a select item (or a
    /// part of one, or HAVING) written the same way is that key, so its
    /// columns count as grouped. Spans and redundant parentheses differ.
    #[test]
    fn group_by_expression_groups_a_matching_select_item() {
        for sql in [
            "SELECT id / 1000, COUNT(*) FROM t GROUP BY id / 1000",
            "SELECT (id / 1000) + 1, COUNT(*) FROM t GROUP BY id / 1000",
            "SELECT regexp_extract(r, '(n)', 1), COUNT(*) FROM t GROUP BY REGEXP_EXTRACT(r, '(n)', 1)",
            "SELECT region, COUNT(*) FROM t GROUP BY region, amount > 10",
            "SELECT COUNT(*) FROM t GROUP BY id / 1000 HAVING id / 1000 > 2",
        ] {
            assert!(parse(sql).is_ok(), "{sql}: {:?}", parse(sql));
        }
        // The columns inside a key are grouped only through the whole key.
        let err = parse("SELECT id, COUNT(*) FROM t GROUP BY id / 1000").unwrap_err();
        assert!(
            err.to_string()
                .contains("column `id` must be a GROUP BY key"),
            "{err}"
        );
        let err = parse("SELECT id * 2, COUNT(*) FROM t GROUP BY id / 1000").unwrap_err();
        assert!(err.to_string().contains("column `id`"), "{err}");
    }

    /// #869: `GROUP BY k` is the k-th select item's expression, 1-based.
    #[test]
    fn group_by_position_names_the_select_item() {
        let q = parse("SELECT region, COUNT(*) FROM t GROUP BY 1").unwrap();
        assert!(matches!(&q.group_by[0].kind, ExprKind::Column { name, .. } if name == "region"));
        let q = parse("SELECT COUNT(*), id / 1000 AS k FROM t GROUP BY 2").unwrap();
        assert!(matches!(
            q.group_by[0].kind,
            ExprKind::Binary {
                op: AstBinOp::Div,
                ..
            }
        ));
    }

    /// #869: a position outside the select list is DuckDB's range error,
    /// naming which term; a position naming an aggregate or `*` is refused.
    #[test]
    fn group_by_position_out_of_range_aggregate_or_star_is_refused() {
        for (sql, want) in [
            (
                "SELECT region, COUNT(*) FROM t GROUP BY 0",
                "1st GROUP BY term out of range - should be between 1 and 2",
            ),
            (
                "SELECT region, COUNT(*) FROM t GROUP BY region, 3",
                "2nd GROUP BY term out of range - should be between 1 and 2",
            ),
            (
                "SELECT region, COUNT(*) FROM t GROUP BY 2",
                "GROUP BY 2 refers to an aggregate",
            ),
            (
                "SELECT region, SUM(amount) * 2 FROM t GROUP BY 2",
                "GROUP BY 2 refers to an aggregate",
            ),
            ("SELECT * FROM t GROUP BY 1", "GROUP BY 1 refers to `*`"),
        ] {
            let err = parse(sql).unwrap_err();
            assert!(err.to_string().contains(want), "{sql}: {err}");
        }
    }

    /// #869: an aggregate, or a form the subset can't compute, is refused
    /// naming the term's position -- never a `Debug` dump of the AST.
    #[test]
    fn group_by_aggregate_or_unsupported_term_names_the_term_without_a_dump() {
        for (sql, want) in [
            (
                "SELECT region, COUNT(*) FROM t GROUP BY region, COUNT(*)",
                "2nd GROUP BY term contains an aggregate",
            ),
            (
                "SELECT COUNT(*) FROM t GROUP BY SUM(amount) + 1",
                "1st GROUP BY term contains an aggregate",
            ),
            (
                "SELECT COUNT(*) FROM t GROUP BY (SELECT 1)",
                "1st GROUP BY term: unsupported expression form: a subquery",
            ),
            // #1046 lifted the string functions onto the allow-list, so a
            // still-refused one (math, #1021) pins the message.
            (
                "SELECT COUNT(*) FROM t GROUP BY floor(region)",
                "1st GROUP BY term: unsupported expression form: a call to floor()",
            ),
        ] {
            let err = parse(sql).unwrap_err().to_string();
            assert!(err.contains(want), "{sql}: {err}");
            assert!(
                !err.contains("FunctionCall") && !err.contains("span"),
                "{sql}: {err}"
            );
        }
    }

    /// #869: a refused ORDER BY term names its kind, not its `Debug` tree.
    #[test]
    fn order_by_refusal_has_no_ast_dump() {
        let err = parse("SELECT region FROM t ORDER BY (SELECT 1)")
            .unwrap_err()
            .to_string();
        assert!(err.contains("found a subquery"), "{err}");
        assert!(!err.contains("Subquery(") && !err.contains("span"), "{err}");
    }

    /// #929: a literal `regexp_extract` pattern outside the subset is
    /// refused at parse time, whether or not a row would reach the call; a
    /// computed pattern is left to the call itself.
    #[test]
    fn regexp_extract_literal_pattern_is_checked_at_parse_time() {
        for (pattern, reason) in [
            ("(n|s)", "alternation"),
            ("[", "missing `]`"),
            ("\\d", "escape"),
        ] {
            let sql =
                format!("SELECT a FROM t WHERE 1 = 0 AND regexp_extract(a, '{pattern}', 1) = ''");
            let err = parse(&sql).unwrap_err().to_string();
            assert!(
                err.contains("regexp_extract: ") && err.contains(reason),
                "{sql}: {err}"
            );
        }
        assert!(parse("SELECT regexp_extract(a, '^(n)?x$', 1) FROM t").is_ok());
        assert!(parse("SELECT regexp_extract(a, b, 1) FROM t").is_ok());
    }

    /// #623 review: `LIKE` over an aggregate is an aggregate expression
    /// (it used to classify as a per-row one and reach the planner
    /// unmerged); an aggregate inside `IN (SELECT ...)` is refused rather
    /// than evaluated per row.
    #[test]
    fn like_over_an_aggregate_parses_and_in_subquery_over_one_is_refused() {
        assert!(parse("SELECT region, MIN(region) LIKE 'a%' FROM t GROUP BY region").is_ok());
        assert!(parse("SELECT MIN(region) LIKE 'a%', amount FROM t").is_err());
        let err = parse("SELECT SUM(amount) IN (SELECT amount FROM t) FROM t").unwrap_err();
        assert!(err.to_string().contains("not allowed here"), "{err}");
    }

    // parser_column_validate_distinct_eac99047 (`validate_distinct`):
    // `distinct && !(name.eq_ignore_ascii_case("COUNT") && matches!(args, List))`
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_distinct_eac99047__v1_not_distinct_passes() {
        assert!(parse("SELECT SUM(amount) FROM t").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_distinct_eac99047__v2_distinct_sum_is_refused() {
        assert!(parse("SELECT SUM(DISTINCT amount) FROM t").is_err());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_distinct_eac99047__v3_distinct_count_passes() {
        assert!(parse("SELECT COUNT(DISTINCT amount) FROM t").is_ok());
    }

    /// #633: `COUNT(DISTINCT x)` parses in the select list and `ORDER BY`;
    /// every other `DISTINCT` aggregate is refused by name.
    /// #788: `round`/`abs` take any expression, an aggregate included,
    /// but only where an aggregate is valid, and only at their own arities.
    #[test]
    fn numeric_scalars_take_expressions_and_aggregates_where_those_are_valid() {
        for sql in [
            "SELECT ROUND(amount) FROM t",
            "SELECT round(amount * 2, 1) FROM t",
            "SELECT abs(amount - 3) FROM t",
            "SELECT ROUND(SUM(amount) / 100.0, 2) FROM t",
            "SELECT region, round(avg(amount), 1) FROM t GROUP BY region",
            "SELECT abs(min(amount) - max(amount)) FROM t",
            "SELECT amount FROM t WHERE round(amount) = 3",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
        for (sql, why) in [
            ("SELECT round(amount, 1, 2) FROM t", "arity 3"),
            ("SELECT abs(amount, 1) FROM t", "arity 2"),
            (
                "SELECT amount FROM t WHERE round(SUM(amount)) > 1",
                "aggregate in WHERE",
            ),
        ] {
            assert!(parse(sql).is_err(), "{sql}: {why}");
        }
    }

    #[test]
    fn count_distinct_is_the_one_distinct_aggregate() {
        for ok in [
            "SELECT COUNT(DISTINCT amount) FROM t",
            "SELECT region, count(distinct amount) FROM t GROUP BY region",
            "SELECT region, COUNT(DISTINCT amount) FROM t GROUP BY region \
             ORDER BY COUNT(DISTINCT amount) DESC",
            "SELECT COUNT(DISTINCT amount * 2) FROM t",
        ] {
            assert!(parse(ok).is_ok(), "{ok}");
        }
        for (bad, message) in [
            (
                "SELECT SUM(DISTINCT amount) FROM t",
                "only COUNT(DISTINCT x)",
            ),
            ("SELECT COUNT(DISTINCT *) FROM t", ""),
            (
                "SELECT COUNT(*) FROM t ORDER BY MAX(DISTINCT amount)",
                "only COUNT(DISTINCT x)",
            ),
            (
                "SELECT COUNT(DISTINCT amount) + 1 FROM t",
                "DISTINCT inside an aggregate",
            ),
        ] {
            let err = parse(bad).unwrap_err();
            assert!(err.to_string().contains(message), "{bad}: {err}");
        }
    }

    /// #623: standard SQL; a key need not be selected.
    #[test]
    fn group_by_key_omitted_from_select_list_is_accepted() {
        assert!(parse("SELECT SUM(amount) FROM t GROUP BY region").is_ok());
    }

    #[test]
    fn select_list_matching_group_by_keys_exactly_is_accepted() {
        assert!(parse("SELECT region, year, SUM(amount) FROM t GROUP BY region, year").is_ok());
    }

    #[test]
    fn computed_expressions_in_the_select_list_are_accepted() {
        assert!(parse("SELECT -x FROM t").is_ok());
        assert!(parse("SELECT a || b FROM t").is_ok());
        assert!(parse("SELECT x * 2 + 1 FROM t").is_ok());
    }

    #[test]
    fn computed_select_expression_alongside_aggregate_without_group_by_is_rejected() {
        let err = parse("SELECT x * 2, SUM(amount) FROM t").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }));
    }

    #[test]
    fn computed_select_expression_alongside_window_function_is_rejected() {
        let err = parse("SELECT x * 2, ROW_NUMBER() OVER (ORDER BY id) FROM t").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }));
    }

    #[test]
    fn window_function_alongside_a_bare_column_needs_no_group_by() {
        assert!(
            parse("SELECT id, ROW_NUMBER() OVER (PARTITION BY region ORDER BY id) FROM t").is_ok()
        );
    }

    #[test]
    fn parses_distinct() {
        let q = parse("SELECT DISTINCT a, b FROM t").unwrap();
        assert!(matches!(
            q.distinct,
            Some(crate::parser::ast::Distinctness::Distinct)
        ));
        assert_eq!(col_names(&q), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn plain_select_is_not_distinct() {
        let q = parse("SELECT a FROM t").unwrap();
        assert!(q.distinct.is_none());
    }

    #[test]
    fn parses_order_by_and_limit() {
        let q = parse("SELECT id FROM t ORDER BY id DESC LIMIT 5").unwrap();
        let term = q.order_by.first().unwrap();
        assert_eq!(column_name(&term.expr).unwrap(), "id");
        assert_eq!(term.desc, Some(true));
        assert!(matches!(
            q.limit.as_ref().unwrap().limit.kind,
            ExprKind::Literal(AstLiteral::Integer(5))
        ));
    }

    #[test]
    fn parses_limit_with_offset() {
        let q = parse("SELECT id FROM t LIMIT 5 OFFSET 10").unwrap();
        let limit = q.limit.as_ref().unwrap();
        assert!(matches!(
            limit.limit.kind,
            ExprKind::Literal(AstLiteral::Integer(5))
        ));
        assert!(matches!(
            limit.offset.as_ref().unwrap().kind,
            ExprKind::Literal(AstLiteral::Integer(10))
        ));
    }

    #[test]
    fn a_query_without_offset_lowers_none() {
        let q = parse("SELECT id FROM t LIMIT 5").unwrap();
        assert!(q.limit.as_ref().unwrap().offset.is_none());
    }

    #[test]
    fn order_by_references_a_select_list_aggregate() {
        let q = parse(
            "SELECT customer_id, COUNT(event_id), SUM(amount) FROM events \
             GROUP BY customer_id ORDER BY COUNT(event_id) DESC",
        )
        .unwrap();
        let term = q.order_by.first().unwrap();
        assert!(matches!(
            &term.expr.kind,
            ExprKind::FunctionCall { tail, .. }
                if !matches!(tail.as_deref(), Some(t) if t.over.is_some())
        ));
        assert_eq!(term.desc, Some(true));
    }

    #[test]
    fn order_by_references_count_star() {
        let q = parse("SELECT COUNT(*) FROM t ORDER BY COUNT(*)").unwrap();
        let term = q.order_by.first().unwrap();
        assert!(matches!(
            &term.expr.kind,
            ExprKind::FunctionCall {
                args: FunctionArgs::Star,
                tail,
                ..
            } if !matches!(tail.as_deref(), Some(t) if t.over.is_some())
        ));
    }

    /// #752: `ORDER BY k` is the `k`-th select item -- its alias, or a
    /// column or aggregate expression as written.
    #[test]
    fn order_by_ordinal_resolves_to_the_select_item() {
        let q = parse(
            "SELECT user_name, count(*) FROM t GROUP BY user_name ORDER BY 2 DESC, 1 LIMIT 5",
        )
        .unwrap();
        assert!(matches!(
            &q.order_by[0].expr.kind,
            ExprKind::FunctionCall {
                args: FunctionArgs::Star,
                ..
            }
        ));
        assert_eq!(q.order_by[0].desc, Some(true));
        assert!(matches!(
            &q.order_by[1].expr.kind,
            ExprKind::Column { name, .. } if name == "user_name"
        ));

        let q = parse("SELECT id, amount * 2 AS twice FROM t ORDER BY 2").unwrap();
        assert!(matches!(
            &q.order_by[0].expr.kind,
            ExprKind::Column { table: None, name, .. } if name == "twice"
        ));
    }

    #[test]
    fn order_by_ordinal_out_of_range_or_unsortable_is_unsupported() {
        for (sql, message) in [
            (
                "SELECT id, amount FROM t ORDER BY 0",
                "1st ORDER BY term out of range - should be between 1 and 2",
            ),
            (
                "SELECT id, amount FROM t ORDER BY id, 3",
                "2nd ORDER BY term out of range - should be between 1 and 2",
            ),
            (
                "SELECT * FROM t ORDER BY 1",
                "ORDER BY 1 refers to `*`; name the column instead",
            ),
        ] {
            let err = parse(sql).unwrap_err();
            assert!(
                matches!(err, ParseError::Unsupported { .. }),
                "{sql}: {err:?}"
            );
            assert!(err.to_string().ends_with(message), "{sql}: {err}");
        }
    }

    #[test]
    fn ordinal_names_terms_like_sqlite3() {
        let names: Vec<String> = [1, 2, 3, 4, 11, 12, 13, 21, 22, 23, 101, 111]
            .into_iter()
            .map(ordinal)
            .collect();
        assert_eq!(
            names,
            [
                "1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "23rd",
                "101st", "111th"
            ]
        );
    }

    /// #930: an expression is sortable only as a select item; one that
    /// is not in the select list is refused, saying so.
    #[test]
    fn order_by_rejects_non_aggregate_expression() {
        let err = parse("SELECT id FROM t ORDER BY id + 1").unwrap_err();
        assert!(
            format!("{err}").contains("found an expression that is not in the select list"),
            "{err}"
        );
    }

    /// #930: a computed select item is sorted on by position, written as a
    /// number or as the same expression (spans and parentheses aside); a
    /// column or an aggregate keeps its own form.
    #[test]
    fn order_by_a_computed_item_is_its_position() {
        let position = |sql: &str| -> Vec<ExprKind> {
            parse(sql)
                .unwrap()
                .order_by
                .into_iter()
                .map(|t| t.expr.kind)
                .collect()
        };
        let two = ExprKind::Literal(AstLiteral::Integer(2));
        assert_eq!(
            position("SELECT id, amount * 2 FROM t ORDER BY 2"),
            std::slice::from_ref(&two)
        );
        assert_eq!(
            position("SELECT id, amount * 2 FROM t ORDER BY (amount * 2)"),
            std::slice::from_ref(&two)
        );
        assert_eq!(
            position("SELECT id, regexp_extract(r, '(n)', 1) FROM t ORDER BY REGEXP_EXTRACT(r, '(n)', 1)"),
            [two]
        );
        assert!(matches!(
            &position("SELECT id, COUNT(*) FROM t GROUP BY id ORDER BY 2")[..],
            [ExprKind::FunctionCall { .. }]
        ));
        assert!(matches!(
            &position("SELECT id, amount FROM t ORDER BY 1")[..],
            [ExprKind::Column { .. }]
        ));
    }

    #[test]
    fn parses_count_star() {
        let q = parse("SELECT COUNT(*) FROM t").unwrap();
        assert!(matches!(item_kind(&q.columns[0]).unwrap(), ItemKind::Agg));
    }

    #[test]
    fn rejects_trailing_garbage() {
        let err = parse("SELECT id FROM t GARBAGE EXTRA").unwrap_err();
        assert!(matches!(err, ParseError::Unexpected { .. }));
    }

    #[test]
    fn parses_inner_join() {
        let q = parse("SELECT orders.id, customers.name FROM orders JOIN customers ON orders.cust_id = customers.id").unwrap();
        assert_eq!(from_name(&q), "orders");
        assert_eq!(
            col_names(&q),
            vec!["orders.id".to_string(), "customers.name".to_string()]
        );
        let join = &q.from.as_ref().unwrap().joins[0];
        assert_eq!(join.op, JoinOp::Inner);
        assert_eq!(join.table.name(), Some("customers"));
        let Some(JoinConstraint::On(on_expr)) = &join.constraint else {
            panic!("expected ON")
        };
        assert_eq!(
            extract_equi_join(on_expr).unwrap(),
            ("orders.cust_id".to_string(), "customers.id".to_string())
        );
    }

    /// #771: `USING (k)` with one key column parses; the planner reads it
    /// as `ON <from>.k = <joined>.k`.
    #[test]
    fn parses_using_join_with_one_key_column() {
        let q = parse("SELECT t.id FROM t LEFT JOIN u USING (k)").unwrap();
        let join = &q.from.as_ref().unwrap().joins[0];
        assert_eq!(join.op, JoinOp::Left);
        assert_eq!(
            join.constraint,
            Some(JoinConstraint::Using(vec!["k".to_string()]))
        );
    }

    /// #771: `USING (a, b)` hashes on `a` and filters on `b`, which only an
    /// inner join can do; an outer join is refused with the reason.
    #[test]
    fn using_with_several_columns_is_inner_only() {
        let q = parse("SELECT t.id FROM t JOIN u USING (a, b)").unwrap();
        assert_eq!(
            q.from.as_ref().unwrap().joins[0].constraint,
            Some(JoinConstraint::Using(vec![
                "a".to_string(),
                "b".to_string()
            ]))
        );
        let err = parse("SELECT t.id FROM t LEFT JOIN u USING (a, b)").unwrap_err();
        assert!(
            err.to_string()
                .contains("USING with several columns is supported on an INNER JOIN only"),
            "{err}"
        );
    }

    /// #771: `t.*` parses; the resolver of whoever runs the query expands it.
    #[test]
    fn table_star_parses() {
        let q = parse("SELECT t.* FROM t JOIN u USING (k)").unwrap();
        assert!(matches!(
            q.columns[0],
            crate::parser::ast::ResultColumn::TableStar { .. }
        ));
    }

    #[test]
    fn parses_left_join() {
        let q = parse("SELECT id FROM t LEFT JOIN u ON t.k = u.k").unwrap();
        let join = &q.from.as_ref().unwrap().joins[0];
        assert_eq!(join.op, JoinOp::Left);
        assert_eq!(join.table.name(), Some("u"));
    }

    #[test]
    fn parses_in_subquery() {
        let q =
            parse("SELECT id FROM orders WHERE region_key IN (SELECT rkey FROM regions)").unwrap();
        let ExprKind::InSubquery { expr, subquery, .. } = &where_expr(&q).kind else {
            panic!("expected InSubquery")
        };
        assert_eq!(column_name(expr).unwrap(), "region_key");
        assert_eq!(from_name(subquery), "regions");
        assert_eq!(col_names(subquery), vec!["rkey".to_string()]);
    }

    #[test]
    fn row_number_over_partition_and_order_by() {
        let q = parse("SELECT ROW_NUMBER() OVER (PARTITION BY region ORDER BY id) FROM t").unwrap();
        assert!(matches!(
            item_kind(&q.columns[0]).unwrap(),
            ItemKind::Window
        ));
    }

    #[test]
    fn row_number_rejects_arguments() {
        let err = parse("SELECT ROW_NUMBER(id) OVER (ORDER BY id) FROM t").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }));
    }

    #[test]
    fn rank_and_dense_rank_over_order_by_only() {
        for name in ["RANK", "DENSE_RANK"] {
            let q = parse(&format!("SELECT {name}() OVER (ORDER BY id) FROM t")).unwrap();
            assert_eq!(q.columns.len(), 1);
            assert!(matches!(
                item_kind(&q.columns[0]).unwrap(),
                ItemKind::Window
            ));
        }
    }

    #[test]
    fn lag_and_lead_default_and_explicit_offset() {
        assert!(
            parse("SELECT LAG(amount) OVER (PARTITION BY region ORDER BY id DESC) FROM t").is_ok()
        );
        assert!(parse("SELECT LEAD(amount, 2) OVER (ORDER BY id) FROM t").is_ok());
    }

    #[test]
    fn first_value_last_value_and_aggregate_as_window() {
        for sql in [
            "SELECT FIRST_VALUE(amount) OVER (ORDER BY id) FROM t",
            "SELECT LAST_VALUE(amount) OVER (ORDER BY id) FROM t",
            "SELECT SUM(amount) OVER (PARTITION BY region) FROM t",
            "SELECT AVG(amount) OVER (PARTITION BY region) FROM t",
        ] {
            let q = parse(sql).unwrap();
            assert!(
                matches!(item_kind(&q.columns[0]).unwrap(), ItemKind::Window),
                "{sql:?}"
            );
        }
    }

    #[test]
    fn count_over_supports_star_and_column() {
        assert!(parse("SELECT COUNT(*) OVER (PARTITION BY region) FROM t").is_ok());
        assert!(parse("SELECT COUNT(id) OVER (PARTITION BY region) FROM t").is_ok());
    }

    #[test]
    fn window_over_named_window_reference_reads_its_definition() {
        let q = parse(
            "SELECT ROW_NUMBER() OVER w FROM t WINDOW w AS (PARTITION BY region ORDER BY id)",
        )
        .unwrap();
        assert!(matches!(
            item_kind(&q.columns[0]).unwrap(),
            ItemKind::Window
        ));
    }

    #[test]
    fn window_frame_clause_is_unsupported() {
        let err = parse(
            "SELECT SUM(amount) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t",
        )
        .unwrap_err();
        assert!(format!("{err:?}").contains("window frames"), "{err:?}");
    }

    #[test]
    fn window_filter_clause_parses() {
        let q = parse("SELECT SUM(amount) FILTER (WHERE amount > 0) OVER (ORDER BY id) FROM t")
            .unwrap();
        assert!(matches!(
            item_kind(&q.columns[0]).unwrap(),
            ItemKind::Window
        ));
    }

    #[test]
    fn sum_without_over_is_still_a_plain_aggregate() {
        let q = parse("SELECT SUM(amount) FROM t").unwrap();
        assert!(matches!(item_kind(&q.columns[0]).unwrap(), ItemKind::Agg));
    }

    #[test]
    fn parses_select_star() {
        let q = parse("SELECT * FROM t").unwrap();
        assert!(is_star(&q.columns[0]));
    }

    #[test]
    fn parses_select_star_alongside_columns() {
        let q = parse("SELECT id, * FROM t").unwrap();
        assert_eq!(col_names(&q), vec!["id".to_string()]);
        assert!(is_star(&q.columns[1]));
    }

    #[test]
    fn parses_table_alias_and_rewrites_qualified_select_column() {
        let q = parse("SELECT o.id FROM orders o").unwrap();
        assert_eq!(from_name(&q), "orders");
        assert_eq!(col_names(&q), vec!["orders.id".to_string()]);
    }

    #[test]
    fn parses_join_aliases_and_rewrites_on_clause_and_where() {
        let q = parse(
            "SELECT o.id, c.name FROM orders o JOIN customers c ON o.cust_id = c.id WHERE c.id > 1",
        )
        .unwrap();
        assert_eq!(
            col_names(&q),
            vec!["orders.id".to_string(), "customers.name".to_string()]
        );
        let join = &q.from.as_ref().unwrap().joins[0];
        assert_eq!(join.table.name(), Some("customers"));
        let Some(JoinConstraint::On(on_expr)) = &join.constraint else {
            panic!("expected ON")
        };
        assert_eq!(
            extract_equi_join(on_expr).unwrap(),
            ("orders.cust_id".to_string(), "customers.id".to_string())
        );
        assert!(matches!(
            &where_expr(&q).kind,
            ExprKind::Binary {
                op: AstBinOp::Gt,
                ..
            }
        ));
        let ExprKind::Binary { lhs, .. } = &where_expr(&q).kind else {
            panic!("expected a Binary WHERE expression")
        };
        assert_eq!(column_name(lhs).unwrap(), "customers.id");
    }

    /// A self-join (`FROM log AS a JOIN log AS b`, ADR-0022, #372): both
    /// aliases resolve to the same real table, so neither is rewritten --
    /// `a.host`/`b.host` must stay literal (not collapse to `log.host`
    /// twice, which would destroy the only thing disambiguating the two
    /// sides).
    #[test]
    fn self_join_leaves_both_aliases_unrewritten() {
        let q =
            parse("SELECT a.host, b.host FROM log AS a JOIN log AS b ON a.host = b.host").unwrap();
        assert_eq!(
            col_names(&q),
            vec!["a.host".to_string(), "b.host".to_string()]
        );
        let join = &q.from.as_ref().unwrap().joins[0];
        let Some(JoinConstraint::On(on_expr)) = &join.constraint else {
            panic!("expected ON")
        };
        assert_eq!(
            extract_equi_join(on_expr).unwrap(),
            ("a.host".to_string(), "b.host".to_string())
        );
    }

    /// Three aliases colliding on one real table (`log AS a JOIN log AS b
    /// JOIN log AS c`): the "exactly one alias claims this real name"
    /// gate excludes all three from rewriting, not just a pairwise
    /// collision -- `a.host`/`b.host`/`c.host` all stay literal.
    #[test]
    fn three_way_self_join_leaves_every_alias_unrewritten() {
        let q = parse(
            "SELECT a.host, b.host, c.host FROM log AS a \
             JOIN log AS b ON a.host = b.host \
             JOIN log AS c ON b.host = c.host",
        )
        .unwrap();
        assert_eq!(
            col_names(&q),
            vec![
                "a.host".to_string(),
                "b.host".to_string(),
                "c.host".to_string()
            ]
        );
    }

    /// An ordinary (non-colliding) join alongside a self-joined pair in
    /// the same query still gets its own alias rewritten normally -- the
    /// collision exclusion is scoped to the real names that actually
    /// collide, not the whole query.
    #[test]
    fn self_join_pair_does_not_suppress_rewriting_for_an_unrelated_alias() {
        let q = parse(
            "SELECT a.host, b.host, c.name FROM log AS a \
             JOIN log AS b ON a.host = b.host \
             JOIN hosts AS c ON a.host = c.name",
        )
        .unwrap();
        assert_eq!(
            col_names(&q),
            vec![
                "a.host".to_string(),
                "b.host".to_string(),
                "hosts.name".to_string()
            ]
        );
    }

    #[test]
    fn parses_cross_join_with_limit() {
        let q = parse("SELECT id FROM a CROSS JOIN b LIMIT 10").unwrap();
        let join = &q.from.as_ref().unwrap().joins[0];
        assert_eq!(join.op, JoinOp::Cross);
        assert!(matches!(
            q.limit.as_ref().unwrap().limit.kind,
            ExprKind::Literal(AstLiteral::Integer(10))
        ));
    }

    #[test]
    fn cross_join_without_limit_is_rejected() {
        let err = parse("SELECT id FROM a CROSS JOIN b").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }));
    }

    /// MC/DC vector (obligation `parser_column_validate_select_4cae2899`, the CROSS JOIN LIMIT rule
    /// `has_cross_join && select.limit.is_none()`): both leaves true --
    /// the query is rejected.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_4cae2899__v1_cross_join_without_limit_is_rejected() {
        let err = parse("SELECT id FROM a CROSS JOIN b").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }));
    }

    /// MC/DC vector (obligation `parser_column_validate_select_4cae2899`): leaf B (`limit.is_none()`)
    /// false with a CROSS JOIN present -- accepted.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_4cae2899__v2_cross_join_with_limit_is_accepted() {
        let q = parse("SELECT id FROM a CROSS JOIN b LIMIT 10").unwrap();
        assert!(matches!(
            q.limit.as_ref().unwrap().limit.kind,
            ExprKind::Literal(AstLiteral::Integer(10))
        ));
    }

    /// MC/DC vector (obligation `parser_column_validate_select_4cae2899`): leaf A (`has_cross_join`)
    /// false with no LIMIT -- accepted.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_4cae2899__v3_non_cross_join_without_limit_is_accepted() {
        let q = parse("SELECT id FROM t RIGHT JOIN u ON t.k = u.k").unwrap();
        assert!(q.limit.is_none());
    }

    /// MC/DC vector (obligation `parser_column_validate_expr_a300f79e`, #496's
    /// aggregate-in-expression arm `allow_agg && is_known_agg_name(name)`):
    /// both leaves true -- an aggregate composed with arithmetic in the
    /// SELECT list is accepted.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_expr_a300f79e__v1_aggregate_arithmetic_in_the_select_list_is_accepted(
    ) {
        let q = parse("SELECT SUM(amount) * 2 FROM t").unwrap();
        assert_eq!(q.columns.len(), 1);
    }

    /// MC/DC vector (obligation `parser_column_validate_expr_a300f79e`): leaf A
    /// (`allow_agg`) false -- the same aggregate inside WHERE is rejected.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_expr_a300f79e__v2_aggregate_in_where_is_rejected() {
        let err = parse("SELECT id FROM t WHERE SUM(amount) * 2 > 10").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }), "{err:?}");
    }

    /// MC/DC vector (obligation `parser_column_validate_expr_a300f79e`): leaf B
    /// (`is_known_agg_name`) false -- a scalar function outside the batch
    /// list (`floor`: math stays off it, #1021; `length`/`abs` joined in
    /// #788/#1046) in the SELECT list skips the aggregate arm and lands on
    /// the column grammar's generic "unsupported expression form"
    /// rejection, not the "not allowed here" aggregate error.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_expr_a300f79e__v3_scalar_function_skips_the_aggregate_arm() {
        let err = parse("SELECT floor(region) * 2 FROM t").unwrap_err();
        let text = format!("{err:?}");
        assert!(text.contains("unsupported expression form"), "{text}");
        assert!(!text.contains("not allowed here"), "{text}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_8e763e04__v1_agg_without_window_validates_group_by_keys()
    {
        let err = parse("SELECT foo, SUM(amount) FROM t").unwrap_err();
        assert!(matches!(err, ParseError::Unsupported { .. }));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_8e763e04__v2_no_agg_skips_group_by_key_validation() {
        let q = parse("SELECT foo, bar FROM t").unwrap();
        assert_eq!(q.columns.len(), 2);
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_8e763e04__v3_agg_with_window_skips_group_by_key_validation(
    ) {
        let q =
            parse("SELECT region, SUM(amount), ROW_NUMBER() OVER (ORDER BY id) FROM t").unwrap();
        assert_eq!(q.columns.len(), 3);
    }

    #[test]
    fn parses_right_join() {
        let q = parse("SELECT id FROM t RIGHT JOIN u ON t.k = u.k").unwrap();
        assert_eq!(q.from.as_ref().unwrap().joins[0].op, JoinOp::Right);
    }

    #[test]
    fn parses_right_outer_join() {
        let q = parse("SELECT id FROM t RIGHT OUTER JOIN u ON t.k = u.k").unwrap();
        assert_eq!(q.from.as_ref().unwrap().joins[0].op, JoinOp::Right);
    }

    #[test]
    fn parses_full_join() {
        let q = parse("SELECT id FROM t FULL JOIN u ON t.k = u.k").unwrap();
        assert_eq!(q.from.as_ref().unwrap().joins[0].op, JoinOp::Full);
    }

    #[test]
    fn parses_full_outer_join() {
        let q = parse("SELECT id FROM t FULL OUTER JOIN u ON t.k = u.k").unwrap();
        assert_eq!(q.from.as_ref().unwrap().joins[0].op, JoinOp::Full);
    }

    #[test]
    fn parses_not() {
        let q = parse("SELECT id FROM t WHERE NOT amount > 10").unwrap();
        assert!(matches!(
            &where_expr(&q).kind,
            ExprKind::Unary {
                op: UnaryOp::Not,
                ..
            }
        ));
    }

    #[test]
    fn parses_is_null() {
        let q = parse("SELECT id FROM t WHERE amount IS NULL").unwrap();
        match &where_expr(&q).kind {
            ExprKind::IsNull { negated, .. } => assert!(!negated),
            ExprKind::Is { negated, .. } => assert!(!negated),
            other => panic!("expected IsNull-shaped expr, found {other:?}"),
        }
    }

    #[test]
    fn parses_is_not_null() {
        let q = parse("SELECT id FROM t WHERE amount IS NOT NULL").unwrap();
        match &where_expr(&q).kind {
            ExprKind::IsNull { negated, .. } => assert!(negated),
            ExprKind::Is { negated, .. } => assert!(negated),
            other => panic!("expected IsNull-shaped expr, found {other:?}"),
        }
    }

    // --- Span tests: `row`'s shared tokenizer now supplies these, not a
    // second one -- exact positions are its call, not re-asserted here. ---

    #[test]
    fn error_span_points_at_a_real_location() {
        let err = parse("SELECT id FROM t GARBAGE EXTRA").unwrap_err();
        assert!(!err.span().is_unknown());
    }

    #[test]
    fn error_span_tracks_line_number_across_newlines() {
        let err = parse("SELECT id\nFROM t\nGARBAGE EXTRA").unwrap_err();
        assert_eq!(err.span().line, 3);
    }

    #[test]
    fn eof_error_has_a_real_span_not_unknown() {
        let err = parse("SELECT id FROM").unwrap_err();
        assert!(!err.span().is_unknown());
    }

    #[test]
    fn multibyte_characters_advance_byte_offset_correctly() {
        let q = parse("SELECT id FROM t WHERE name = 'café'").unwrap();
        assert!(q.where_clause.is_some());
    }

    // db-core#219 tagged MC/DC vectors for the two #198-era decisions in
    // `validate_select` (obligations `column_700`, `column_706`); the
    // snapshot had not been regenerated since #198.

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_184ed0c3__v1_window_beside_computed_expr_is_rejected() {
        assert!(parse("SELECT id + 1, ROW_NUMBER() OVER (ORDER BY id) FROM t").is_err());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_184ed0c3__v2_window_beside_bare_column_is_accepted() {
        assert!(parse("SELECT id, ROW_NUMBER() OVER (ORDER BY id) FROM t").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_184ed0c3__v3_computed_expr_without_window_is_accepted() {
        assert!(parse("SELECT id + 1 FROM t").is_ok());
    }

    // #307: these four used to be MC/DC vectors for a 3-leaf `has_agg &&
    // !has_window && has_expr` decision that no longer exists -- an
    // unaliased computed expression alongside an aggregate is still
    // rejected, but now via the per-item `select_keys` loop under
    // `parser_column_validate_select_8e763e04` (`has_agg && !has_window`), not a standalone `&&
    // has_expr` leaf. Kept as ordinary regression tests, not re-tagged,
    // since there is no longer a matching multi-leaf decision to name.
    #[test]
    fn agg_beside_computed_expr_without_group_by_is_rejected() {
        assert!(parse("SELECT SUM(amount), id + 1 FROM t").is_err());
    }

    #[test]
    fn computed_expr_without_agg_is_accepted() {
        assert!(parse("SELECT id + 1 FROM t").is_ok());
    }

    #[test]
    fn agg_without_computed_expr_is_accepted() {
        assert!(parse("SELECT region, SUM(amount) FROM t GROUP BY region").is_ok());
    }

    #[test]
    fn agg_with_window_and_expr_is_rejected_upstream() {
        assert!(
            parse("SELECT SUM(amount), id + 1, ROW_NUMBER() OVER (ORDER BY id) FROM t").is_err()
        );
    }

    // parser_column_validate_select_b892af2d (`validate_select`):
    // `has_window && has_expr` -- MC/DC vectors (`mcdc__<id>__vN`, joined to
    // tests/mcdc/obligations.json by `make test-mcdc`).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_b892af2d__v1_window_beside_expr_is_rejected() {
        assert!(parse("SELECT id + 1, ROW_NUMBER() OVER (ORDER BY id) FROM t").is_err());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_b892af2d__v2_expr_without_window_is_accepted() {
        assert!(parse("SELECT id + 1 FROM t").is_ok());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_b892af2d__v3_window_without_expr_is_accepted() {
        assert!(parse("SELECT id, ROW_NUMBER() OVER (ORDER BY id) FROM t").is_ok());
    }

    // --- resolve_expr_aliases ---------------------------------------------
    //
    // `FROM orders o` registers `o -> orders`; every `o.col` reachable
    // from the query must come back as `orders.col`. Checked through the
    // AST's Debug rendering so one helper covers every operator arm
    // without a bespoke walker per shape: the table-ref's own
    // `alias: Some("o")` legitimately survives, so the probe is
    // specifically the *column* qualifier field `table: Some(..)`.

    fn assert_alias_resolved(sql: &str) -> Select {
        let q = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let dbg = format!("{q:?}");
        assert!(dbg.contains("table: Some(\"orders\")"), "{sql}: {dbg}");
        assert!(
            !dbg.contains("table: Some(\"o\")"),
            "{sql}: alias `o` survived resolution: {dbg}"
        );
        q
    }

    #[test]
    fn alias_resolves_through_unary_paren_and_binary_operators() {
        assert_alias_resolved("SELECT o.id FROM orders o WHERE -o.amount > 1 AND (o.a + o.b) > 2");
    }

    #[test]
    fn alias_resolves_through_is_null_like_and_in_subquery() {
        assert_alias_resolved("SELECT o.id FROM orders o WHERE o.a IS NULL");
        assert_alias_resolved("SELECT o.id FROM orders o WHERE o.name LIKE o.pattern");
        assert_alias_resolved("SELECT o.id FROM orders o WHERE o.id IN (SELECT id FROM other)");
        // #716: an IN list is lowered to comparisons first, which are
        // then resolved like any others.
        assert_alias_resolved("SELECT o.id FROM orders o WHERE o.a IN (o.b, 2)");
        assert_alias_resolved("SELECT o.id FROM orders o WHERE o.a NOT IN (o.b, 2)");
        // #717: the same for BETWEEN.
        assert_alias_resolved("SELECT o.id FROM orders o WHERE o.a BETWEEN o.lo AND o.hi");
        assert_alias_resolved("SELECT o.id FROM orders o WHERE o.a NOT BETWEEN o.lo AND 9");
    }

    #[test]
    fn alias_resolves_through_aggregate_args_group_by_and_order_by() {
        assert_alias_resolved(
            "SELECT o.region, COUNT(o.id) FROM orders o GROUP BY o.region ORDER BY o.region",
        );
    }

    #[test]
    fn alias_resolves_through_window_filter_partition_and_order() {
        assert_alias_resolved(
            "SELECT SUM(o.amount) FILTER (WHERE o.amount > 0) \
             OVER (PARTITION BY o.region ORDER BY o.id) FROM orders o",
        );
    }

    #[test]
    fn alias_resolves_on_both_sides_of_a_join_on_clause() {
        let q =
            assert_alias_resolved("SELECT o.id FROM orders o JOIN items i ON o.id = i.order_id");
        let dbg = format!("{q:?}");
        assert!(dbg.contains("table: Some(\"items\")"), "{dbg}");
        assert!(!dbg.contains("table: Some(\"i\")"), "{dbg}");
    }

    /// #725: `CASE` is in the subset now; its operand, conditions and
    /// results are resolved like any other expression's columns.
    #[test]
    fn alias_resolves_inside_a_case() {
        let q = assert_alias_resolved(
            "SELECT CASE o.a WHEN o.b THEN o.c ELSE o.d END FROM orders o WHERE CASE WHEN o.e > 1 THEN o.f ELSE o.g END",
        );
        let dbg = format!("{q:?}");
        assert!(dbg.contains("table: Some(\"orders\")"), "{dbg}");
    }

    #[test]
    fn alias_resolution_walks_shapes_the_subset_then_rejects() {
        // Resolution runs before validation, so these arms of
        // `resolve_expr_aliases` are exercised even though `validate_expr`
        // declines the shape afterwards -- the rejection is the observable
        // outcome, the walk is the point.
        for sql in [
            "SELECT o.id FROM orders o WHERE o.name LIKE o.p ESCAPE '\\'",
            "SELECT CAST(o.a AS REAL) FROM orders o",
            "SELECT o.id FROM orders o WHERE o.a COLLATE NOCASE = 'x'",
            "SELECT o.id FROM orders o WHERE o.a IS o.b",
        ] {
            assert!(
                parse(sql).is_err(),
                "{sql}: expected the subset to reject this"
            );
        }
    }

    // --- ParseError / column_name / ast_binop_allowed ----------------------

    // parser_column_check_literal_args_2c88179f (#647): `i == 0 &&
    // name.eq_ignore_ascii_case("date_trunc") && !matches!(arg.kind,
    // Literal(Str | Null))`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_check_literal_args_2c88179f__v1_date_trunc_part_from_a_column_is_refused(
    ) {
        let err = parse("SELECT date_trunc(s, ts) FROM t").unwrap_err();
        assert!(err.to_string().contains("quoted literal"), "{err}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_check_literal_args_2c88179f__v2_second_argument_may_be_a_column() {
        assert!(parse("SELECT date_trunc('day', ts) FROM t").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_check_literal_args_2c88179f__v3_another_function_takes_a_column_first() {
        assert!(parse("SELECT round(n, 2) FROM t").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_check_literal_args_2c88179f__v4_quoted_or_null_part_is_accepted() {
        assert!(parse("SELECT date_trunc('day', ts) FROM t").is_ok());
        assert!(parse("SELECT date_trunc(NULL, ts) FROM t").is_ok());
    }

    // parser_column_check_literal_args_917197e3 (#1046): `i == 0 &&
    // name.eq_ignore_ascii_case("date_part") && !matches!(arg.kind,
    // Literal(Str | Null))`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_check_literal_args_917197e3__v1_date_part_part_from_a_column_is_refused()
    {
        let err = parse("SELECT date_part(s, ts) FROM t").unwrap_err();
        assert!(err.to_string().contains("quoted literal"), "{err}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_check_literal_args_917197e3__v2_second_argument_may_be_a_column() {
        assert!(parse("SELECT date_part('year', ts) FROM t").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_check_literal_args_917197e3__v3_another_function_takes_a_column_first() {
        assert!(parse("SELECT round(n, 2) FROM t").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_check_literal_args_917197e3__v4_quoted_or_null_part_is_accepted() {
        assert!(parse("SELECT date_part('year', ts) FROM t").is_ok());
        assert!(parse("SELECT date_part(NULL, ts) FROM t").is_ok());
    }

    // parser_column_validate_expr_6ce40909 (#948): `head == "DATE" ||
    // column_cast_fn(&head).is_some()` -- the casts the column dialect takes.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_expr_6ce40909__v1_a_date_cast_is_taken() {
        assert!(parse("SELECT CAST(ts AS DATE) FROM t").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_expr_6ce40909__v2_a_number_cast_is_taken() {
        assert!(parse("SELECT CAST(s AS BIGINT), s::DOUBLE FROM t").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_expr_6ce40909__v3_another_type_is_refused() {
        let err = parse("SELECT CAST(s AS REAL) FROM t").unwrap_err();
        assert!(err.to_string().contains("CAST AS REAL"), "{err}");
    }

    /// #948: `x::TYPE` takes one word (and a size), so a word after it is
    /// an alias; it binds tighter than an operator, as in DuckDB.
    #[test]
    fn a_postfix_cast_takes_one_type_word() {
        let select = parse("SELECT s::DOUBLE d, -s::INT, s::VARCHAR(10) FROM t").unwrap();
        assert_eq!(select.columns.len(), 3);
        let kind = |i: usize| match &select.columns[i] {
            ResultColumn::Expr { expr, alias } => (expr.kind.clone(), alias.clone()),
            other => panic!("{other:?}"),
        };
        assert!(
            matches!(&kind(0), (ExprKind::Cast { type_name, .. }, Some(a)) if type_name == "DOUBLE" && a == "d")
        );
        assert!(
            matches!(&kind(1).0, ExprKind::Unary { expr, .. } if matches!(expr.kind, ExprKind::Cast { .. }))
        );
        assert!(
            matches!(&kind(2).0, ExprKind::Cast { type_name, .. } if type_name == "VARCHAR(10)")
        );
    }

    #[test]
    fn parse_error_span_and_display_cover_every_variant() {
        // A truncated query surfaces as `Unexpected` ("found Eof"), not
        // `UnexpectedEof`: `parse()` maps every shared-grammar outcome
        // through `from_outcome`, which only ever builds `Unexpected`.
        let truncated = parse("SELECT id FROM").unwrap_err();
        assert!(
            truncated.to_string().starts_with("unexpected token at"),
            "{truncated}"
        );

        let rejected = parse("SELECT id FROM orders WHERE amount << 2 = 0").unwrap_err();
        let span = rejected.span();
        assert!(!span.is_unknown());
        // #752: a query that parsed but falls outside the subset says so,
        // not "unexpected token".
        assert!(matches!(rejected, ParseError::Unsupported { .. }));
        assert!(
            rejected.to_string().starts_with("unsupported at"),
            "{rejected}"
        );

        // `UnexpectedEof` is part of the public error type even though no
        // current code path constructs it -- its `span()`/`Display` arms
        // are still contract, exercised here by direct construction.
        let eof = ParseError::UnexpectedEof { span };
        assert_eq!(eof.span(), span);
        assert!(
            eof.to_string().starts_with("unexpected end of query at"),
            "{eof}"
        );
    }

    #[test]
    fn catalog_qualified_column_and_non_column_join_operand_are_rejected() {
        assert!(parse("SELECT db.orders.id FROM orders").is_err());
        assert!(parse("SELECT o.id FROM orders o JOIN items i ON o.id + 1 = i.oid").is_err());
    }

    // #496: an aggregate composed with arithmetic (`validate_expr`'s new
    // `FunctionCall` arm) and an expression inside an aggregate's argument
    // (`validate_aggregate_arg`) are both accepted now; a nested aggregate
    // and an aggregate in `WHERE` are still rejected, with their own
    // dedicated messages rather than falling through to the generic
    // "unsupported expression form".

    #[test]
    fn aggregate_composed_with_arithmetic_is_accepted() {
        assert!(parse("SELECT SUM(amount) * 2 FROM t").is_ok());
        assert!(parse("SELECT SUM(amount) + 1 FROM t").is_ok());
        assert!(parse("SELECT SUM(amount) + SUM(id) FROM t").is_ok());
        assert!(parse("SELECT SUM(amount) / COUNT(*) FROM t").is_ok());
        assert!(parse("SELECT region, SUM(amount) / COUNT(*) FROM t GROUP BY region").is_ok());
    }

    #[test]
    fn expression_inside_an_aggregate_is_accepted() {
        assert!(parse("SELECT SUM(amount * 2) FROM t").is_ok());
    }

    #[test]
    fn nested_aggregate_is_rejected_with_a_dedicated_message() {
        let err = parse("SELECT SUM(COUNT(*)) FROM t").unwrap_err();
        assert!(err.to_string().contains("nested aggregate"), "{err}");
    }

    #[test]
    fn aggregate_in_where_is_rejected_with_a_dedicated_message() {
        let err = parse("SELECT id FROM t WHERE SUM(amount) > 10").unwrap_err();
        assert!(err.to_string().contains("not allowed here"), "{err}");
    }

    #[test]
    fn aggregate_composed_with_arithmetic_in_where_is_still_rejected() {
        assert!(parse("SELECT id FROM t WHERE SUM(amount) * 2 > 10").is_err());
    }

    // parser_column_validate_having_82655197: select.group_by.is_empty() && !has_agg && !expr_contains_agg(having)
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_having_82655197__v1_group_by_present() {
        assert!(parse("SELECT a FROM t GROUP BY a HAVING a > 1").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_having_82655197__v2_select_has_an_aggregate() {
        assert!(parse("SELECT COUNT(*) FROM t HAVING COUNT(*) > 1").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_having_82655197__v3_only_having_has_an_aggregate() {
        assert!(parse("SELECT a FROM t HAVING SUM(b) > 1").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_having_82655197__v4_nothing_to_group_on() {
        assert!(parse("SELECT a FROM t HAVING a > 1").is_err());
    }

    // parser_column_ungrouped_column_92d34643:
    // !matches!(expr.kind, ExprKind::Column { .. }) && terms.iter().any(|t| same_expr(expr, t))
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_ungrouped_column_92d34643__v1_expression_is_a_key() {
        assert!(parse("SELECT a / 2, COUNT(*) FROM t GROUP BY a / 2").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_ungrouped_column_92d34643__v2_column_is_checked_by_name() {
        assert!(parse("SELECT a, COUNT(*) FROM t GROUP BY a").is_ok());
        assert!(parse("SELECT a, COUNT(*) FROM t GROUP BY a / 2").is_err());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_ungrouped_column_92d34643__v3_expression_is_not_a_key() {
        assert!(parse("SELECT a * 2, COUNT(*) FROM t GROUP BY a / 2").is_err());
    }

    // parser_column_validate_select_34a0e9e2 (#930): an ORDER BY call is
    // sorted on as an aggregate only if it is one, and not a window call.
    // is_known_agg_name(name) && !matches!(tail.as_deref(), Some(t) if t.over.is_some())
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_34a0e9e2__v1_aggregate_call() {
        assert!(parse("SELECT a, COUNT(*) FROM t GROUP BY a ORDER BY COUNT(*)").is_ok());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_34a0e9e2__v2_scalar_call_not_in_the_list() {
        let err = parse("SELECT a FROM t ORDER BY regexp_extract(a, '(n)', 1)").unwrap_err();
        assert!(err.to_string().contains("not in the select list"), "{err}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_validate_select_34a0e9e2__v3_aggregate_window_call() {
        assert!(parse("SELECT a FROM t ORDER BY SUM(a) OVER ()").is_err());
    }

    // parser_column_resolve_order_by_ordinals_74b29f21 (#930): a position
    // naming an aggregate or window call becomes that call; any other
    // computed item stays a position.
    // is_known_agg_name(name) || matches!(tail.as_deref(), Some(t) if t.over.is_some())
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_resolve_order_by_ordinals_74b29f21__v1_aggregate_item() {
        let q = parse("SELECT a, COUNT(*) FROM t GROUP BY a ORDER BY 2").unwrap();
        assert!(matches!(
            q.order_by[0].expr.kind,
            ExprKind::FunctionCall { .. }
        ));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_resolve_order_by_ordinals_74b29f21__v2_window_item() {
        // The window call is copied in and refused by the term check, as
        // before #930.
        assert!(parse("SELECT a, row_number() OVER (ORDER BY a) FROM t ORDER BY 2").is_err());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_column_resolve_order_by_ordinals_74b29f21__v3_scalar_item_stays_a_position() {
        let q = parse("SELECT a, regexp_extract(a, '(n)', 1) FROM t ORDER BY 2").unwrap();
        assert_eq!(
            q.order_by[0].expr.kind,
            ExprKind::Literal(AstLiteral::Integer(2))
        );
    }
}
