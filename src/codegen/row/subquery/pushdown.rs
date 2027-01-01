// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Predicate push-down into `FROM`-subqueries and views (#532) — see
//! `super`'s module doc.
//!
//! Runs once, right after [`super::expand_views`]/[`super::expand_with_clause`]
//! have rewritten every view/CTE reference into a `TableRefKind::Subquery`,
//! and before any scan/join codegen or catalog resolution happens. Splits
//! the enclosing `SELECT`'s own `WHERE` into top-level `AND`-conjuncts
//! (the same split [`super::hoist_uncorrelated_where_subqueries`] uses) and
//! moves a conjunct into a `FROM`-subquery's own `WHERE` when doing so is
//! provably safe:
//!
//! - the subquery is a plain single-table `SELECT` (no `JOIN` of its own,
//!   no `DISTINCT`/aggregate/`GROUP BY`/`HAVING`/`LIMIT`, not a compound
//!   `UNION`; [`push_into_compounds`] handles those) — anything else could change which rows survive a filter
//!   applied *before* that operation instead of after;
//! - the subquery's projection is either a bare `SELECT *` (any column
//!   name passes through unchanged) or a list of plain column references,
//!   optionally aliased (`SELECT a, b AS c FROM t` — each output name is
//!   exactly that one column, alias or not) — a *computed* result column
//!   has no single underlying column a predicate on it could be rewritten
//!   against, so a conjunct touching one is left alone;
//! - every column the conjunct references resolves unambiguously to that
//!   one subquery (qualified with its alias, or unqualified when the
//!   enclosing `FROM` has no `JOIN` at all to be ambiguous with).
//!
//! Nothing moves below the side of a join that an outer join pads with
//! `NULL`s (#1125).
//!
//! A conjunct containing its own subquery expression (`Subquery`/`Exists`/
//! `InSubquery`/`InSubqueryMulti`) is never pushed — reasoning about a
//! second scope nested inside the moved predicate is out of scope here,
//! matching this pass's conservative default of leaving anything
//! unrecognized exactly where it was. Pushing is applied recursively, so
//! a predicate can chain through nested views/CTEs.

use super::correlation::top_level_and_conjuncts;
use crate::codegen::row::select::select_has_aggregate;
use crate::codegen::row::select::window::select_has_window;
use crate::codegen::row::{resolve_from_table_schema, TableSchema};
use crate::parser::ast::{
    BinaryOp, CompoundOp, Expr, ExprKind, FromClause, FunctionArgs, JoinOp, ResultColumn, Select,
    TableRef, TableRefKind,
};
use crate::parser::row::grammar::children;
use crate::parser::Span;
use crate::value::Collation;

/// How a `FROM`-subquery's projection maps an output column name back to
/// the underlying expression a pushed predicate should reference instead.
/// Shared with [`super::flatten`], which needs the identical projection-
/// shape eligibility check when rewriting the *rest* of the enclosing
/// query's references to a flattened subquery's alias.
pub(super) enum ColumnMap {
    /// `SELECT * FROM t` — any bare name passes through unchanged.
    Wildcard,
    /// `SELECT t.*, t.* FROM t` (`copies` >= 2 times) — names resolve as
    /// for [`Self::Wildcard`] (the first copy); only an enclosing `*`
    /// has to repeat (#650).
    Repeated(usize),
    /// `SELECT a, b AS c, ... FROM t` — each output name (its alias, or
    /// its own name when unaliased) maps to exactly that column; a
    /// computed expression is never in this list.
    Explicit(Vec<(String, Expr)>),
}

/// Recursively pushes safely-movable outer `WHERE` conjuncts into
/// `select`'s own `FROM`-subqueries/views (#532), then descends into
/// whatever subqueries remain so a pushed predicate keeps chaining
/// through nested views/CTEs.
pub fn push_down_where_predicates(select: &mut Select) {
    let require_qualified = select
        .from
        .as_ref()
        .is_none_or(|from| !from.joins.is_empty());

    if let Some(where_expr) = select.where_clause.clone() {
        let mut remaining = Vec::new();
        let mut any_pushed = false;
        for conjunct in top_level_and_conjuncts(&where_expr) {
            if push_conjunct_into_subqueries(select, conjunct, require_qualified) {
                any_pushed = true;
            } else {
                remaining.push(conjunct.clone());
            }
        }
        if any_pushed {
            select.where_clause = rebuild_conjunction(remaining);
        }
    }

    recurse_into_from_subqueries(select);
}

fn push_conjunct_into_subqueries(
    select: &mut Select,
    conjunct: &Expr,
    require_qualified: bool,
) -> bool {
    let Some(from) = &mut select.from else {
        return false;
    };
    if pads_earlier_tables(from) {
        return false;
    }
    if try_push_into_table_ref(&mut from.first, conjunct, require_qualified) {
        return true;
    }
    // Moving a term below the side an outer join pads with NULLs would
    // add NULL rows instead of dropping them.
    from.joins
        .iter_mut()
        .filter(|join| matches!(join.op, JoinOp::Inner | JoinOp::Cross))
        .any(|join| try_push_into_table_ref(&mut join.table, conjunct, require_qualified))
}

/// Whether a `RIGHT` or `FULL` join pads the tables before it.
fn pads_earlier_tables(from: &FromClause) -> bool {
    from.joins
        .iter()
        .any(|join| matches!(join.op, JoinOp::Right | JoinOp::Full))
}

/// Whether `e` is never true when its columns are NULL, so that an outer
/// join's padding row is dropped by it whatever rows were filtered below.
fn rejects_null(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Paren(inner) => rejects_null(inner),
        ExprKind::Binary { op, .. } => matches!(
            op,
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        ),
        ExprKind::Between { .. } | ExprKind::In { .. } | ExprKind::Like { .. } => true,
        _ => false,
    }
}

fn try_push_into_table_ref(
    table_ref: &mut TableRef,
    conjunct: &Expr,
    require_qualified: bool,
) -> bool {
    let TableRefKind::Subquery(inner) = &mut table_ref.kind else {
        return false;
    };
    if !subquery_pushdown_safe(inner) {
        return false;
    }
    let Some(column_map) = subquery_column_map(inner) else {
        return false;
    };
    // A subquery in FROM always carries a mandatory alias (enforced by
    // the parser), so this is never actually `None`.
    let Some(alias) = table_ref.alias.as_deref() else {
        return false;
    };

    let mut candidate = conjunct.clone();
    if !rewrite_for_pushdown(&mut candidate, alias, &column_map, require_qualified) {
        return false;
    }

    inner.where_clause = Some(and_exprs(inner.where_clause.take(), candidate));
    true
}

/// Copies (not moves) each safe `WHERE` conjunct into every arm of a
/// compound `FROM`-subquery (#1125), as sqlite3 does: the arm compares
/// under its own column's type, so a row must pass there and again
/// outside, where a column whose arms disagree has no type. Runs on the
/// whole statement, after [`push_down_where_predicates`].
pub(crate) fn push_into_compounds(select: &mut Select, catalog: &[TableSchema]) {
    if let (Some(where_expr), Some(from)) = (&select.where_clause, &mut select.from) {
        if !pads_earlier_tables(from) {
            let require_qualified = !from.joins.is_empty();
            for conjunct in top_level_and_conjuncts(where_expr) {
                push_into_arms(&mut from.first, conjunct, require_qualified, catalog);
                for join in &mut from.joins {
                    // The outer term stays, so below a LEFT JOIN a copy
                    // of one that rejects the padding row is safe.
                    let inner = matches!(join.op, JoinOp::Inner | JoinOp::Cross);
                    if inner || rejects_null(conjunct) {
                        push_into_arms(&mut join.table, conjunct, require_qualified, catalog);
                    }
                }
            }
        }
    }
    if let Some(from) = &mut select.from {
        for table_ref in
            std::iter::once(&mut from.first).chain(from.joins.iter_mut().map(|j| &mut j.table))
        {
            if let TableRefKind::Subquery(inner) = &mut table_ref.kind {
                push_into_compounds(inner, catalog);
            }
        }
    }
    let _never_fails = super::walk::each_expression_subquery_mut(select, &mut |subquery| {
        push_into_compounds(subquery, catalog);
        Ok(())
    });
}

/// One arm's output columns: each name with the expression that makes it,
/// or `None` when a `*` cannot be expanded here.
fn arm_outputs(
    columns: &[ResultColumn],
    from: Option<&FromClause>,
    catalog: &[TableSchema],
) -> Option<Vec<(String, Expr)>> {
    let mut out = Vec::new();
    for column in columns {
        match column {
            ResultColumn::Expr { expr, alias } => {
                let name = match (&expr.kind, alias) {
                    (_, Some(alias)) => alias.clone(),
                    (ExprKind::Column { name, .. }, None) => name.clone(),
                    _ => String::new(),
                };
                out.push((name, expr.clone()));
            }
            ResultColumn::Star | ResultColumn::TableStar { .. } => {
                let from = from.filter(|f| f.joins.is_empty())?;
                let schema = resolve_from_table_schema(&from.first, catalog).ok()?;
                out.extend(schema.columns.iter().map(|name| {
                    let expr = Expr {
                        span: Span::default(),
                        kind: ExprKind::Column {
                            table: None,
                            catalog: None,
                            name: name.clone(),
                        },
                    };
                    (name.clone(), expr)
                }));
            }
        }
    }
    Some(out)
}

/// Whether `e` binds a parameter, which a copy would bind a second time.
fn has_parameter(e: &Expr) -> bool {
    matches!(e.kind, ExprKind::Param(_)) || children(e).into_iter().any(has_parameter)
}

/// Whether any arm of `inner` groups, aggregates or windows: a filter
/// above such an arm is not one below it.
fn any_arm_aggregates(inner: &Select) -> bool {
    let mut probe = inner.clone();
    probe.compound = Vec::new();
    let aggregates = |probe: &Select| {
        !probe.group_by.is_empty()
            || probe.having.is_some()
            || select_has_aggregate(probe)
            || select_has_window(probe)
    };
    if aggregates(&probe) {
        return true;
    }
    inner.compound.iter().any(|arm| {
        probe.columns.clone_from(&arm.columns);
        probe.group_by.clone_from(&arm.group_by);
        probe.having.clone_from(&arm.having);
        aggregates(&probe)
    })
}

/// The collation of each of an arm's output columns.
fn arm_collations(
    columns: &[ResultColumn],
    from: Option<&FromClause>,
    catalog: &[TableSchema],
) -> Vec<Collation> {
    let refs: Vec<&TableRef> = from
        .iter()
        .flat_map(|f| std::iter::once(&f.first).chain(f.joins.iter().map(|j| &j.table)))
        .collect();
    refs.iter()
        .map(|r| resolve_from_table_schema(r, catalog))
        .collect::<Result<Vec<_>, _>>()
        .map(|schemas| super::from_clause::core_collations(columns, &refs, &schemas))
        .unwrap_or_default()
}

fn push_into_arms(
    table_ref: &mut TableRef,
    conjunct: &Expr,
    require_qualified: bool,
    catalog: &[TableSchema],
) {
    let alias = table_ref.alias.clone().unwrap_or_default();
    let TableRefKind::Subquery(inner) = &mut table_ref.kind else {
        return;
    };
    if inner.compound.is_empty()
        || inner.recursion.is_some()
        || inner.limit.is_some()
        || has_parameter(conjunct)
        || any_arm_aggregates(inner)
    {
        return;
    }
    let Some(first) = arm_outputs(&inner.columns, inner.from.as_ref(), catalog) else {
        return;
    };
    let names: Vec<&String> = first.iter().map(|(name, _)| name).collect();
    let arms = std::iter::once((&inner.columns, inner.from.as_ref())).chain(
        inner
            .compound
            .iter()
            .map(|arm| (&arm.columns, arm.from.as_ref())),
    );
    let collations: Vec<Vec<Collation>> = arms
        .clone()
        .map(|(columns, from)| arm_collations(columns, from, catalog))
        .collect();
    // The collation the outer comparison uses: the first arm's.
    let outer = collations.first().cloned().unwrap_or_default();
    let dedups = inner
        .compound
        .iter()
        .any(|arm| arm.op != CompoundOp::UnionAll);
    if dedups && collations.iter().flatten().any(|c| *c != Collation::Binary) {
        return;
    }
    let mut pushed = Vec::new();
    for ((columns, from), own) in arms.zip(&collations) {
        let Some(outputs) = arm_outputs(columns, from, catalog) else {
            return;
        };
        if outputs.len() != names.len() {
            return;
        }
        let map = names
            .iter()
            .zip(outputs)
            .enumerate()
            .map(|(i, (name, (_, expr)))| {
                let expr = match (outer.get(i), own.get(i)) {
                    (Some(want), Some(have)) if want != have => collated(expr, *want),
                    _ => expr,
                };
                ((*name).clone(), expr)
            })
            .collect();
        let mut candidate = conjunct.clone();
        let map = ColumnMap::Explicit(map);
        if !rewrite_for_pushdown(&mut candidate, &alias, &map, require_qualified) {
            return;
        }
        pushed.push(candidate);
    }
    let wheres = std::iter::once(&mut inner.where_clause)
        .chain(inner.compound.iter_mut().map(|arm| &mut arm.where_clause));
    for (where_clause, term) in wheres.zip(pushed) {
        *where_clause = Some(and_exprs(where_clause.take(), term));
    }
}

fn collated(expr: Expr, collation: Collation) -> Expr {
    Expr {
        span: expr.span,
        kind: ExprKind::Collate {
            expr: Box::new(expr),
            collation: collation.name().to_string(),
        },
    }
}

/// Whether `inner`'s own shape rules out moving a filter earlier: a
/// `JOIN` of its own, `DISTINCT`, an aggregate/`GROUP BY`/`HAVING`, a
/// `LIMIT`, or a compound (`UNION`) body would all change which rows a
/// pre-filter leaves behind versus filtering the materialized result.
fn subquery_pushdown_safe(inner: &Select) -> bool {
    // A recursive CTE (#1077) is run as written.
    if inner.recursion.is_some() {
        return false;
    }
    if inner.distinct.is_some()
        || inner.having.is_some()
        || !inner.group_by.is_empty()
        || inner.limit.is_some()
        || !inner.compound.is_empty()
        || select_has_aggregate(inner)
    {
        return false;
    }
    inner
        .from
        .as_ref()
        .is_some_and(|from| from.joins.is_empty())
}

pub(super) fn subquery_column_map(inner: &Select) -> Option<ColumnMap> {
    if let [ResultColumn::Star] = inner.columns.as_slice() {
        return Some(ColumnMap::Wildcard);
    }
    // `SELECT t.* FROM t` projects what `SELECT * FROM t` does, and
    // `t.*, t.*` projects it twice (#650).
    if let (Some(ResultColumn::TableStar { table }), Some(from)) =
        (inner.columns.first(), inner.from.as_ref())
    {
        let first = &from.first;
        if from.joins.is_empty()
            && first
                .alias
                .as_deref()
                .or(first.name())
                .is_some_and(|name| name.eq_ignore_ascii_case(table))
            && inner.columns.iter().all(
                |c| matches!(c, ResultColumn::TableStar { table: t } if t.eq_ignore_ascii_case(table)),
            )
        {
            return Some(match inner.columns.len() {
                1 => ColumnMap::Wildcard,
                copies => ColumnMap::Repeated(copies),
            });
        }
    }
    let mut out = Vec::with_capacity(inner.columns.len());
    for col in &inner.columns {
        let ResultColumn::Expr { expr, alias } = col else {
            return None;
        };
        let ExprKind::Column {
            catalog: None,
            name,
            ..
        } = &expr.kind
        else {
            return None;
        };
        let output_name = alias.clone().unwrap_or_else(|| name.clone());
        out.push((output_name, expr.clone()));
    }
    Some(ColumnMap::Explicit(out))
}

/// Rewrites `expr` in place so every column reference it makes against
/// `alias` becomes the equivalent reference inside the subquery's own
/// scope, per `column_map`. Returns `false` (leaving `expr` partially,
/// harmlessly mutated — the caller discards it on failure) as soon as any
/// column can't be proven to belong solely to `alias` and be identity-
/// mapped, or a nested subquery expression is found.
fn rewrite_for_pushdown(
    expr: &mut Expr,
    alias: &str,
    column_map: &ColumnMap,
    require_qualified: bool,
) -> bool {
    match &mut expr.kind {
        ExprKind::Literal(_) | ExprKind::Param(_) => true,
        ExprKind::Column {
            table,
            catalog,
            name,
        } => {
            if catalog.is_some() {
                return false;
            }
            let qualifies = match table {
                Some(t) => t.eq_ignore_ascii_case(alias),
                None => !require_qualified,
            };
            if !qualifies {
                return false;
            }
            match column_map {
                ColumnMap::Wildcard | ColumnMap::Repeated(_) => {
                    *table = None;
                    true
                }
                ColumnMap::Explicit(cols) => {
                    let Some((_, underlying)) =
                        cols.iter().find(|(n, _)| n.eq_ignore_ascii_case(name))
                    else {
                        return false;
                    };
                    *expr = underlying.clone();
                    true
                }
            }
        }
        ExprKind::FunctionCall { args, .. } => match args {
            FunctionArgs::Star => true,
            FunctionArgs::List(list) => list
                .iter_mut()
                .all(|e| rewrite_for_pushdown(e, alias, column_map, require_qualified)),
        },
        ExprKind::Unary { expr: inner, .. } => {
            rewrite_for_pushdown(inner, alias, column_map, require_qualified)
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            rewrite_for_pushdown(lhs, alias, column_map, require_qualified)
                && rewrite_for_pushdown(rhs, alias, column_map, require_qualified)
        }
        ExprKind::Is { lhs, rhs, .. } => {
            rewrite_for_pushdown(lhs, alias, column_map, require_qualified)
                && rewrite_for_pushdown(rhs, alias, column_map, require_qualified)
        }
        ExprKind::IsNull { expr: inner, .. } => {
            rewrite_for_pushdown(inner, alias, column_map, require_qualified)
        }
        ExprKind::Between {
            expr: e, lo, hi, ..
        } => {
            rewrite_for_pushdown(e, alias, column_map, require_qualified)
                && rewrite_for_pushdown(lo, alias, column_map, require_qualified)
                && rewrite_for_pushdown(hi, alias, column_map, require_qualified)
        }
        ExprKind::In { expr: e, list, .. } => {
            rewrite_for_pushdown(e, alias, column_map, require_qualified)
                && list
                    .iter_mut()
                    .all(|item| rewrite_for_pushdown(item, alias, column_map, require_qualified))
        }
        ExprKind::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            rewrite_for_pushdown(e, alias, column_map, require_qualified)
                && rewrite_for_pushdown(pattern, alias, column_map, require_qualified)
                && match escape {
                    Some(esc) => rewrite_for_pushdown(esc, alias, column_map, require_qualified),
                    None => true,
                }
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            let operand_ok = match operand {
                Some(o) => rewrite_for_pushdown(o, alias, column_map, require_qualified),
                None => true,
            };
            let whens_ok = whens.iter_mut().all(|(w, t)| {
                rewrite_for_pushdown(w, alias, column_map, require_qualified)
                    && rewrite_for_pushdown(t, alias, column_map, require_qualified)
            });
            let else_ok = match else_ {
                Some(e) => rewrite_for_pushdown(e, alias, column_map, require_qualified),
                None => true,
            };
            operand_ok && whens_ok && else_ok
        }
        ExprKind::Cast { expr: e, .. } => {
            rewrite_for_pushdown(e, alias, column_map, require_qualified)
        }
        ExprKind::Collate { expr: e, .. } => {
            rewrite_for_pushdown(e, alias, column_map, require_qualified)
        }
        ExprKind::Paren(inner) => rewrite_for_pushdown(inner, alias, column_map, require_qualified),
        ExprKind::Subquery(_)
        | ExprKind::Exists { .. }
        | ExprKind::InSubquery { .. }
        | ExprKind::InSubqueryMulti { .. } => false,
    }
}

fn and_exprs(existing: Option<Expr>, addition: Expr) -> Expr {
    match existing {
        Some(e) => Expr {
            span: e.span,
            kind: ExprKind::Binary {
                op: BinaryOp::And,
                lhs: Box::new(e),
                rhs: Box::new(addition),
            },
        },
        None => addition,
    }
}

fn rebuild_conjunction(exprs: Vec<Expr>) -> Option<Expr> {
    let mut iter = exprs.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |acc, next| Expr {
        span: acc.span,
        kind: ExprKind::Binary {
            op: BinaryOp::And,
            lhs: Box::new(acc),
            rhs: Box::new(next),
        },
    }))
}

fn recurse_into_from_subqueries(select: &mut Select) {
    let Some(from) = &mut select.from else {
        return;
    };
    if let TableRefKind::Subquery(inner) = &mut from.first.kind {
        push_down_where_predicates(inner);
    }
    for join in &mut from.joins {
        if let TableRefKind::Subquery(inner) = &mut join.table.kind {
            push_down_where_predicates(inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::row::error::{parse_select, ParseOutcome};

    fn parse(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(select) => *select,
            other => panic!("expected Accepted, got {other:?}"),
        }
    }

    fn pushed(sql: &str) -> String {
        let mut select = parse(sql);
        push_down_where_predicates(&mut select);
        select.to_string()
    }

    fn column_map(sql: &str) -> Option<ColumnMap> {
        let TableRefKind::Subquery(inner) = parse(sql).from.unwrap().first.kind else {
            panic!("expected a subquery: {sql}");
        };
        subquery_column_map(&inner)
    }

    // codegen_row_subquery_pushdown_subquery_column_map_4f6b83fa: the
    // `Some(TableStar), Some(from)` pattern (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_pushdown_subquery_column_map_4f6b83fa__v1_a_leading_table_star_is_matched(
    ) {
        let map = column_map("SELECT * FROM (SELECT t.* FROM t) AS s");
        assert!(matches!(map, Some(ColumnMap::Wildcard)));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_pushdown_subquery_column_map_4f6b83fa__v2_other_projections_are_not(
    ) {
        let map = column_map("SELECT * FROM (SELECT a FROM t) AS s");
        assert!(matches!(map, Some(ColumnMap::Explicit(_))));
    }
    // codegen_row_subquery_pushdown_subquery_column_map_203ec6bc:
    // `joins.is_empty() && <qualifier names the FROM item> && <every item is that star>` (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_pushdown_subquery_column_map_203ec6bc__v1_the_name_or_the_alias_qualifies(
    ) {
        for sql in [
            "SELECT * FROM (SELECT t.* FROM t) AS s",
            "SELECT * FROM (SELECT T.* FROM t) AS s",
            "SELECT * FROM (SELECT x.* FROM t x) AS s",
        ] {
            assert!(
                matches!(column_map(sql), Some(ColumnMap::Wildcard)),
                "{sql}"
            );
        }
        for (sql, copies) in [
            ("SELECT * FROM (SELECT t.*, t.* FROM t) AS s", 2),
            ("SELECT * FROM (SELECT t.*, T.*, t.* FROM t) AS s", 3),
        ] {
            assert!(
                matches!(column_map(sql), Some(ColumnMap::Repeated(n)) if n == copies),
                "{sql}"
            );
        }
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_pushdown_subquery_column_map_203ec6bc__v2_a_join_is_not_a_single_table(
    ) {
        assert!(column_map("SELECT * FROM (SELECT t.* FROM t JOIN u ON 1) AS s").is_none());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_pushdown_subquery_column_map_203ec6bc__v3_a_qualifier_that_names_nothing_does_not_qualify(
    ) {
        // `t` is hidden behind the alias `x`.
        assert!(column_map("SELECT * FROM (SELECT t.* FROM t x) AS s").is_none());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_pushdown_subquery_column_map_203ec6bc__v4_a_mixed_projection_is_not_a_star(
    ) {
        assert!(column_map("SELECT * FROM (SELECT t.*, a FROM t) AS s").is_none());
        assert!(column_map("SELECT * FROM (SELECT t.*, x.* FROM t) AS s").is_none());
    }

    #[test]
    fn pushes_predicate_through_wildcard_projection() {
        let out = pushed("SELECT * FROM (SELECT a, b FROM t) AS sub WHERE sub.a = 1");
        assert!(out.contains("WHERE a = 1"), "{out}");
    }

    #[test]
    fn pushes_predicate_and_rewrites_aliased_column() {
        let out = pushed("SELECT * FROM (SELECT a, b AS c FROM t) AS sub WHERE sub.c = 1");
        assert!(out.contains("WHERE b = 1"), "{out}");
    }

    #[test]
    fn does_not_push_when_column_unknown_in_explicit_map() {
        let out = pushed("SELECT * FROM (SELECT a FROM t) AS sub WHERE sub.zzz = 1");
        assert!(out.contains("zzz"), "{out}");
    }

    #[test]
    fn does_not_push_when_subquery_has_group_by() {
        let out = pushed(
            "SELECT * FROM (SELECT a, count(*) AS c FROM t GROUP BY a) AS sub WHERE sub.a = 1",
        );
        assert!(out.contains("sub.a = 1"), "{out}");
    }

    #[test]
    fn does_not_push_when_subquery_has_distinct() {
        let out = pushed("SELECT * FROM (SELECT DISTINCT a FROM t) AS sub WHERE sub.a = 1");
        assert!(out.contains("sub.a = 1"), "{out}");
    }

    #[test]
    fn does_not_push_when_subquery_has_limit() {
        let out = pushed("SELECT * FROM (SELECT a FROM t LIMIT 5) AS sub WHERE sub.a = 1");
        assert!(out.contains("sub.a = 1"), "{out}");
    }

    #[test]
    fn does_not_push_when_subquery_is_compound() {
        let out =
            pushed("SELECT * FROM (SELECT a FROM t UNION SELECT a FROM t2) AS sub WHERE sub.a = 1");
        assert!(out.contains("sub.a = 1"), "{out}");
    }

    #[test]
    fn does_not_push_when_subquery_has_own_join() {
        let out = pushed(
            "SELECT * FROM (SELECT t.a FROM t JOIN t2 ON t.a = t2.a) AS sub WHERE sub.a = 1",
        );
        assert!(out.contains("sub.a = 1"), "{out}");
    }

    #[test]
    fn does_not_push_computed_projection() {
        let out = pushed("SELECT * FROM (SELECT a + 1 AS c FROM t) AS sub WHERE sub.c = 1");
        assert!(out.contains("sub.c = 1"), "{out}");
    }

    #[test]
    fn does_not_push_catalog_qualified_column() {
        let out = pushed("SELECT * FROM (SELECT a FROM t) AS sub WHERE main.sub.a = 1");
        assert!(out.contains("main.sub.a = 1"), "{out}");
    }

    #[test]
    fn requires_qualification_when_join_present() {
        let out = pushed("SELECT * FROM (SELECT a FROM t) AS sub JOIN t2 ON t2.x = 1 WHERE a = 1");
        assert!(out.contains("WHERE a = 1"), "{out}");
    }

    #[test]
    fn allows_unqualified_column_without_join() {
        let out = pushed("SELECT * FROM (SELECT a FROM t) AS sub WHERE a = 1");
        assert!(out.contains("(SELECT a FROM t WHERE a = 1)"), "{out}");
    }

    #[test]
    fn does_not_push_nested_subquery_expression() {
        let out =
            pushed("SELECT * FROM (SELECT a FROM t) AS sub WHERE sub.a IN (SELECT x FROM t2)");
        assert!(out.contains("sub.a IN"), "{out}");
    }

    #[test]
    fn pushes_into_second_join_table() {
        let out = pushed(
            "SELECT * FROM t0 JOIN (SELECT a FROM t) AS sub ON t0.x = sub.a WHERE sub.a = 1",
        );
        assert!(out.contains("(SELECT a FROM t WHERE a = 1)"), "{out}");
    }

    #[test]
    fn splits_conjuncts_pushing_only_the_movable_one() {
        let out = pushed("SELECT * FROM (SELECT a FROM t) AS sub WHERE sub.a = 1 AND sub.zzz = 1");
        assert!(out.contains("t WHERE a = 1"), "{out}");
        assert!(out.contains("sub.zzz = 1"), "{out}");
    }

    #[test]
    fn rewrite_for_pushdown_covers_every_expr_kind() {
        let out = pushed(
            "SELECT * FROM (SELECT a FROM t) AS sub WHERE \
             CASE WHEN sub.a BETWEEN 1 AND 10 THEN sub.a IN (1, 2) ELSE sub.a LIKE 'x' END \
               AND CAST(sub.a AS INTEGER) IS NULL \
               AND (-sub.a) IS NOT 1 \
               AND (sub.a) COLLATE NOCASE = 1 \
               AND foo(sub.a)",
        );
        assert!(out.contains("FROM t WHERE"), "{out}");
        assert!(!out.contains("sub.a"), "{out}");
    }

    #[test]
    fn does_not_push_like_escape_referencing_unmapped_column() {
        let out =
            pushed("SELECT * FROM (SELECT a FROM t) AS sub WHERE sub.a LIKE 'x' ESCAPE sub.zzz");
        assert!(out.contains("zzz"), "{out}");
    }

    #[test]
    fn does_not_push_exists_or_scalar_subquery_conjunct() {
        let out = pushed(
            "SELECT * FROM (SELECT a FROM t) AS sub WHERE EXISTS (SELECT 1 FROM t2 WHERE t2.x = sub.a)",
        );
        assert!(out.contains("EXISTS"), "{out}");

        let out = pushed("SELECT * FROM (SELECT a FROM t) AS sub WHERE (SELECT x FROM t2) = sub.a");
        assert!(out.contains("sub.a"), "{out}");
    }

    #[test]
    fn does_not_push_in_subquery_multi_conjunct() {
        let out = pushed(
            "SELECT * FROM (SELECT a FROM t) AS sub WHERE (sub.a, 1) IN (SELECT x, y FROM t2)",
        );
        assert!(out.contains("sub.a"), "{out}");
    }

    #[test]
    fn recurses_into_nested_subqueries() {
        let out = pushed(
            "SELECT * FROM (SELECT * FROM (SELECT a FROM t) AS inner1) AS outer1 WHERE outer1.a = 1",
        );
        assert!(out.contains("(SELECT a FROM t WHERE a = 1)"), "{out}");
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::push_down_where_predicates;
    use crate::parser::ast::{Select, TableRefKind};
    use crate::parser::row::{parse_select, ParseOutcome};

    fn sel(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(select) => *select,
            other => panic!("{sql:?} must parse, got {other:?}"),
        }
    }

    // codegen_row_subquery_pushdown_subquery_pushdown_safe_fa31beb2: the same six-way guard in `subquery_pushdown_safe`.
    // Observable: the outer `WHERE x > 1` lands in the subquery's own
    // `WHERE` only when every leaf is false.
    fn pushed_down(inner: &str) -> bool {
        let mut select = sel(&format!("SELECT x FROM ({inner}) AS s WHERE x > 1"));
        push_down_where_predicates(&mut select);
        match &select.from.as_ref().unwrap().first.kind {
            TableRefKind::Subquery(inner) => inner.where_clause.is_some(),
            TableRefKind::Name(_) | TableRefKind::Unnest { .. } => {
                panic!("pushdown must not flatten")
            }
        }
    }

    #[test]
    fn mcdc__codegen_row_subquery_pushdown_subquery_pushdown_safe_fa31beb2__v1_plain_subquery_receives_the_predicate(
    ) {
        assert!(pushed_down("SELECT a AS x FROM u"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_pushdown_subquery_pushdown_safe_fa31beb2__v2_distinct_blocks_pushdown(
    ) {
        assert!(!pushed_down("SELECT DISTINCT a AS x FROM u"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_pushdown_subquery_pushdown_safe_fa31beb2__v3_having_blocks_pushdown(
    ) {
        assert!(!pushed_down("SELECT a AS x FROM u GROUP BY a HAVING a > 0"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_pushdown_subquery_pushdown_safe_fa31beb2__v4_group_by_blocks_pushdown(
    ) {
        assert!(!pushed_down("SELECT a AS x FROM u GROUP BY a"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_pushdown_subquery_pushdown_safe_fa31beb2__v5_limit_blocks_pushdown(
    ) {
        assert!(!pushed_down("SELECT a AS x FROM u LIMIT 1"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_pushdown_subquery_pushdown_safe_fa31beb2__v6_compound_blocks_pushdown(
    ) {
        assert!(!pushed_down(
            "SELECT a AS x FROM u UNION ALL SELECT a AS x FROM u"
        ));
    }

    #[test]
    fn mcdc__codegen_row_subquery_pushdown_subquery_pushdown_safe_fa31beb2__v7_aggregate_blocks_pushdown(
    ) {
        assert!(!pushed_down("SELECT max(a) AS x FROM u"));
    }
}
