// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `FROM`-subquery flattening (#566): merges a simple `FROM`-subquery
//! directly into the enclosing query instead of materializing it, so
//! base-table indexes stay visible to the planner. Runs once, right
//! after [`super::expand_views`]/[`super::expand_with_clause`] and
//! *before* [`super::push_down_where_predicates`] — flattening a
//! subquery away removes the need to push a predicate into it at all.
//! Any subquery flattening declines to touch is left for the pushdown
//! pass to still optimize.
//!
//! Eligibility mirrors sqlite3's own `flattenSubquery()` conditions
//! (`select.c`), restricted to the common case named by #566:
//!
//! - the subquery's own `FROM` is exactly one real table (`Name`, not
//!   another subquery or a `JOIN`) — a stricter shape than pushdown's
//!   `subquery_pushdown_safe` needs, since flattening leaves no scope
//!   behind to hold a nested subquery/join;
//! - no `DISTINCT`, aggregate, `GROUP BY`, `HAVING`, `LIMIT`, or
//!   compound (`UNION`) body in the subquery — any of those would
//!   change which/how many rows survive once its scope is gone;
//! - the subquery's projection is a bare `SELECT *` or a list of plain
//!   (optionally aliased) column references, so every reference to its
//!   output can be rewritten to the underlying base-table column
//!   ([`super::pushdown`]'s `ColumnMap`, reused verbatim);
//! - the enclosing `JOIN` (if any) against this table is `INNER`/plain/
//!   `CROSS`, never `LEFT`/`RIGHT`/`FULL` — flattening would otherwise
//!   change `NULL`-extension semantics;
//! - every reference to the subquery's alias anywhere in the enclosing
//!   query (`WHERE`, result columns, `GROUP BY`, `HAVING`, `ORDER BY`)
//!   is a plain column reference this pass can rewrite; a reference
//!   *inside* a nested subquery expression (`Subquery`/`Exists`/
//!   `InSubquery`/`InSubqueryMulti`) aborts flattening for this table
//!   entirely rather than risk rewriting into the wrong scope.
//!
//! On success, the outer `TableRefKind::Subquery` becomes the inner
//! query's own `TableRefKind::Name`, the inner `WHERE` is `AND`ed onto
//! the outer `WHERE` (its own qualifier, if any, stripped since the
//! flattened table now takes the outer alias), and every rewritable
//! reference to the subquery's alias elsewhere in the outer query is
//! replaced by its underlying column expression.

use super::pushdown::{subquery_column_map, ColumnMap};
use crate::codegen::row::select::select_has_aggregate;
use crate::parser::ast::{
    BinaryOp, Expr, ExprKind, FunctionArgs, Join, JoinConstraint, JoinOp, ResultColumn, Select,
    TableRef, TableRefKind,
};

/// Recursively flattens every eligible `FROM`-subquery in `select` into
/// its enclosing query, then descends into whatever subqueries remain
/// (either genuinely ineligible, or newly exposed one level up) so
/// flattening chains through nested views/CTEs.
pub fn flatten_from_subqueries(select: &mut Select) {
    flatten(select, false);
}

/// [`flatten_from_subqueries`]; `outer` says `select` is (inside) a
/// subquery expression, whose WHERE may name the enclosing query's row.
fn flatten(select: &mut Select, outer: bool) {
    while try_flatten_one(select, outer) {}
    recurse_into_from_subqueries(select, outer);
    // #940: and a subquery expression's own FROM, as sqlite3 flattens
    // there too -- which also lets a derived table correlated to the
    // outer query (`(SELECT count(*) FROM (SELECT … WHERE b.k = a.k))`)
    // compile, its WHERE now in the subquery that sees the outer row.
    let _never_fails = super::walk::each_expression_subquery_mut(select, &mut |subquery| {
        flatten(subquery, true);
        Ok(())
    });
}

#[derive(Clone, Copy)]
enum TableRefSlot {
    First,
    Join(usize),
}

fn try_flatten_one(select: &mut Select, outer: bool) -> bool {
    let Some(num_joins) = select.from.as_ref().map(|f| f.joins.len()) else {
        return false;
    };
    if try_flatten_table_ref_at(select, TableRefSlot::First, outer) {
        return true;
    }
    for i in 0..num_joins {
        let Some(op) = select
            .from
            .as_ref()
            .and_then(|f| f.joins.get(i))
            .map(|j| j.op)
        else {
            continue;
        };
        if !matches!(op, JoinOp::Inner | JoinOp::Cross) {
            continue;
        }
        if try_flatten_table_ref_at(select, TableRefSlot::Join(i), outer) {
            return true;
        }
    }
    false
}

fn table_ref_at(from: &crate::parser::ast::FromClause, slot: TableRefSlot) -> Option<&TableRef> {
    match slot {
        TableRefSlot::First => Some(&from.first),
        TableRefSlot::Join(i) => from.joins.get(i).map(|j| &j.table),
    }
}

fn try_flatten_table_ref_at(select: &mut Select, slot: TableRefSlot, outer: bool) -> bool {
    let require_qualified = select
        .from
        .as_ref()
        .is_none_or(|from| !from.joins.is_empty());

    let Some(from) = select.from.as_ref() else {
        return false;
    };
    let Some(table_ref) = table_ref_at(from, slot) else {
        return false;
    };
    let TableRefKind::Subquery(inner) = &table_ref.kind else {
        return false;
    };
    if !subquery_flatten_safe(inner) {
        return false;
    }
    let Some(column_map) = subquery_column_map(inner) else {
        return false;
    };
    // #940: an unaliased derived table can be flattened only as its
    // FROM's one table -- nothing could qualify a reference to it.
    let given_alias = table_ref.alias.clone();
    if given_alias.is_none() && require_qualified {
        return false;
    }
    let Some(inner_from) = inner.from.as_ref() else {
        return false;
    };
    let TableRefKind::Name(inner_table_name) = &inner_from.first.kind else {
        return false;
    };
    let inner_table_name = inner_table_name.clone();
    let alias = given_alias
        .clone()
        .unwrap_or_else(|| super::from_clause::UNALIASED_SUBQUERY.to_string());
    // #940: the names the inner query's own table goes by. Anything else
    // a column names is the enclosing query's row (a correlated derived
    // table inside a subquery expression): kept as written below, never
    // retargeted at the flattened table.
    let own: Vec<String> = std::iter::once(inner_table_name.clone())
        .chain(inner_from.first.alias.clone())
        .collect();
    let is_own = |q: &str| own.iter().any(|n| n.eq_ignore_ascii_case(q));
    let projection: Vec<&Expr> = inner
        .columns
        .iter()
        .filter_map(|c| match c {
            ResultColumn::Expr { expr, .. } => Some(expr),
            _ => None,
        })
        .collect();
    if !columns_qualified_within(&projection, &is_own) {
        return false;
    }
    let inner_where = inner.where_clause.clone();
    // Inside a subquery expression an unqualified column may be the
    // outer row's; qualifying it with the flattened table would rebind it.
    if outer && require_qualified && inner_where.as_ref().is_some_and(has_unqualified_column) {
        return false;
    }

    // Every reference to `alias` outside this table's own FROM slot
    // must be provably rewritable (or provably absent) before any
    // mutation happens — an all-or-nothing check, since a partial
    // rewrite would corrupt the query on failure.
    if !rewrite_alias_in_select(select, &alias, &column_map, require_qualified) {
        return false;
    }

    if let Some(mut pred) = inner_where {
        qualify_with_outer_alias(&mut pred, require_qualified.then_some(alias.as_str()), &own);
        select.where_clause = Some(and_exprs(select.where_clause.take(), pred));
    }

    let Some(from) = select.from.as_mut() else {
        return false;
    };
    let target = match slot {
        TableRefSlot::First => Some(&mut from.first),
        TableRefSlot::Join(i) => from.joins.get_mut(i).map(|j| &mut j.table),
    };
    let Some(target) = target else {
        return false;
    };
    let span = target.span;
    *target = TableRef {
        kind: TableRefKind::Name(inner_table_name),
        schema: None,
        alias: given_alias,
        span,
    };
    true
}

/// Whether `inner`'s own shape is simple enough to flatten away
/// entirely: a single real base table in `FROM` (no `JOIN`, no nested
/// subquery), and none of `DISTINCT`/aggregate/`GROUP BY`/`HAVING`/
/// `LIMIT`/compound — the same rows-changing operations
/// [`super::pushdown::subquery_pushdown_safe`] rules out, plus #566's
/// extra "single real table" requirement (pushdown tolerates the
/// subquery's own `FROM` being anything with no `JOIN`; flattening
/// needs it to be a `Name` specifically, since there is no scope left
/// afterward to hold a nested subquery).
fn subquery_flatten_safe(inner: &Select) -> bool {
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
    let Some(from) = &inner.from else {
        return false;
    };
    from.joins.is_empty() && matches!(from.first.kind, TableRefKind::Name(_))
}

/// Rewrites every reference to `alias` across `select`'s own `WHERE`,
/// result columns, `GROUP BY`, `HAVING`, and `ORDER BY` — everywhere
/// *except* the `FROM` clause itself, which the caller replaces
/// separately. Returns `false`, leaving `select` unmodified, if any
/// such reference can't be proven safe to rewrite (an unmapped column,
/// or a reference nested inside a subquery expression).
fn rewrite_alias_in_select(
    select: &mut Select,
    alias: &str,
    column_map: &ColumnMap,
    require_qualified: bool,
) -> bool {
    let mut candidate = select.clone();
    // Alone in FROM, an outer `*` is the subquery's own column list, as
    // sqlite3 expands it (#922): one bare reference per output name, which
    // the rewrite below maps to the table's column under that name.
    if let ColumnMap::Explicit(columns) = column_map {
        if !require_qualified {
            candidate.columns = std::mem::take(&mut candidate.columns)
                .into_iter()
                .flat_map(|col| match col {
                    ResultColumn::Star => columns
                        .iter()
                        .map(|(name, expr)| ResultColumn::Expr {
                            expr: Expr {
                                kind: ExprKind::Column {
                                    table: None,
                                    catalog: None,
                                    name: name.clone(),
                                },
                                span: expr.span,
                            },
                            alias: None,
                        })
                        .collect(),
                    other => vec![other],
                })
                .collect();
        }
    }
    let ok = (|| {
        for col in &mut candidate.columns {
            match col {
                // A bare `*` expands to the flattened table's own columns,
                // which a `SELECT *` (or `t.*`) subquery projects too; after
                // an explicit list it would widen the result (#650).
                ResultColumn::Star => {
                    if matches!(column_map, ColumnMap::Explicit(_)) {
                        return false;
                    }
                }
                ResultColumn::TableStar { table } => {
                    // `alias.*` has no single underlying expression to
                    // rewrite to — bail rather than guess.
                    if table.eq_ignore_ascii_case(alias) {
                        return false;
                    }
                }
                ResultColumn::Expr {
                    expr,
                    alias: column_alias,
                } => {
                    let named = match &expr.kind {
                        ExprKind::Column { name, .. } => Some(name.clone()),
                        _ => None,
                    };
                    if !rewrite_expr(expr, alias, column_map, require_qualified) {
                        return false;
                    }
                    // A bare column is its result column's name. Rewriting
                    // `v` to the subquery's `a` (from `a AS v`) renamed this
                    // output column to `a`, so an enclosing `s.v` no longer
                    // resolved (#887): keep the name it had.
                    if let (None, Some(name)) = (&column_alias, named) {
                        let renamed = !matches!(
                            &expr.kind,
                            ExprKind::Column { name: now, .. } if now.eq_ignore_ascii_case(&name)
                        );
                        if renamed {
                            *column_alias = Some(name);
                        }
                    }
                }
            }
        }
        if let Some(w) = &mut candidate.where_clause {
            if !rewrite_expr(w, alias, column_map, require_qualified) {
                return false;
            }
        }
        for e in &mut candidate.group_by {
            if !rewrite_expr(e, alias, column_map, require_qualified) {
                return false;
            }
        }
        if let Some(h) = &mut candidate.having {
            if !rewrite_expr(h, alias, column_map, require_qualified) {
                return false;
            }
        }
        for term in &mut candidate.order_by {
            if !rewrite_expr(&mut term.expr, alias, column_map, require_qualified) {
                return false;
            }
        }
        if let ColumnMap::Repeated(copies) = column_map {
            if !expand_stars(&mut candidate, alias, *copies) {
                return false;
            }
        }
        // A sibling JOIN's own ON-condition can also reference this
        // alias (e.g. joining a third table against it).
        if let Some(from) = &mut candidate.from {
            for join in &mut from.joins {
                if let Some(JoinConstraint::On(cond)) = &mut join.constraint {
                    if !rewrite_expr(cond, alias, column_map, require_qualified) {
                        return false;
                    }
                }
            }
        }
        true
    })();
    if ok {
        *select = candidate;
    }
    ok
}

/// An outer `*` over a subquery that projects its table `copies` times:
/// once flattened, the table appears once, so spell the star out as one
/// `x.*` per FROM item, repeating the flattened `alias` (#650). False when
/// a FROM item has no name to qualify by.
fn expand_stars(select: &mut Select, alias: &str, copies: usize) -> bool {
    let Some(from) = &select.from else {
        return false;
    };
    let mut qualifiers = Vec::new();
    for item in std::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)) {
        let Some(qualifier) = item.alias.as_deref().or(item.name()) else {
            return false;
        };
        let times = if qualifier.eq_ignore_ascii_case(alias) {
            copies
        } else {
            1
        };
        qualifiers.extend(std::iter::repeat_n(qualifier.to_string(), times));
    }
    let columns = std::mem::take(&mut select.columns);
    select.columns = columns
        .into_iter()
        .flat_map(|col| match col {
            ResultColumn::Star => qualifiers
                .iter()
                .map(|table| ResultColumn::TableStar {
                    table: table.clone(),
                })
                .collect(),
            other => vec![other],
        })
        .collect();
    true
}

/// Rewrites a single expression in place, replacing every column
/// reference against `alias` with its underlying expression per
/// `column_map`. Returns `false` (caller discards the partially
/// mutated clone) as soon as a column can't be resolved, or a nested
/// subquery expression is found to reference `alias` at all (rewriting
/// into a different scope is out of scope for this pass).
fn rewrite_expr(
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
                return true;
            }
            let qualifies = match table {
                Some(t) => t.eq_ignore_ascii_case(alias),
                None => !require_qualified,
            };
            if !qualifies {
                return true;
            }
            match column_map {
                ColumnMap::Wildcard | ColumnMap::Repeated(_) => {
                    // The flattened table keeps `alias`; next to a sibling
                    // join the reference must too, or it turns ambiguous
                    // against a same-named column there (#650).
                    if !require_qualified {
                        *table = None;
                    }
                    true
                }
                ColumnMap::Explicit(cols) => {
                    match cols.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                        // `underlying` is always a bare `Column` (enforced by
                        // `subquery_column_map`), carrying no qualifier or
                        // one matching the subquery's own single table — a
                        // fine reference *inside* that subquery's unambiguous
                        // scope. The flattened table now lives in the outer
                        // scope under `alias`: when a sibling join is present,
                        // re-qualify explicitly so the result can't become
                        // ambiguous against a same-named column elsewhere in
                        // the outer FROM. When there is no sibling join,
                        // leave it unqualified instead — `Scope::single`
                        // (the codegen path a from-less-join query takes)
                        // has no notion of the FROM clause's own alias, so a
                        // qualified reference against it fails to resolve
                        // even outside this pass — a pre-existing gap
                        // unrelated to flattening (confirmed against
                        // `SELECT * FROM t AS x WHERE x.col > 1` on main).
                        Some((_, underlying)) => {
                            let ExprKind::Column { name: col_name, .. } = &underlying.kind else {
                                return false;
                            };
                            expr.kind = ExprKind::Column {
                                table: require_qualified.then(|| alias.to_string()),
                                catalog: None,
                                name: col_name.clone(),
                            };
                            true
                        }
                        None => false,
                    }
                }
            }
        }
        ExprKind::FunctionCall { args, .. } => match args {
            FunctionArgs::Star => true,
            FunctionArgs::List(list) => list
                .iter_mut()
                .all(|e| rewrite_expr(e, alias, column_map, require_qualified)),
        },
        ExprKind::Unary { expr: e, .. }
        | ExprKind::IsNull { expr: e, .. }
        | ExprKind::Cast { expr: e, .. }
        | ExprKind::Collate { expr: e, .. }
        | ExprKind::Paren(e) => rewrite_expr(e, alias, column_map, require_qualified),
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            rewrite_expr(lhs, alias, column_map, require_qualified)
                && rewrite_expr(rhs, alias, column_map, require_qualified)
        }
        ExprKind::Between {
            expr: e, lo, hi, ..
        } => {
            rewrite_expr(e, alias, column_map, require_qualified)
                && rewrite_expr(lo, alias, column_map, require_qualified)
                && rewrite_expr(hi, alias, column_map, require_qualified)
        }
        ExprKind::In { expr: e, list, .. } => {
            rewrite_expr(e, alias, column_map, require_qualified)
                && list
                    .iter_mut()
                    .all(|item| rewrite_expr(item, alias, column_map, require_qualified))
        }
        ExprKind::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            rewrite_expr(e, alias, column_map, require_qualified)
                && rewrite_expr(pattern, alias, column_map, require_qualified)
                && match escape {
                    Some(esc) => rewrite_expr(esc, alias, column_map, require_qualified),
                    None => true,
                }
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            let operand_ok = match operand {
                Some(o) => rewrite_expr(o, alias, column_map, require_qualified),
                None => true,
            };
            let whens_ok = whens.iter_mut().all(|(w, t)| {
                rewrite_expr(w, alias, column_map, require_qualified)
                    && rewrite_expr(t, alias, column_map, require_qualified)
            });
            let else_ok = match else_ {
                Some(e) => rewrite_expr(e, alias, column_map, require_qualified),
                None => true,
            };
            operand_ok && whens_ok && else_ok
        }
        ExprKind::Subquery(inner)
        | ExprKind::Exists {
            subquery: inner, ..
        } => !select_references_alias(inner, alias),
        ExprKind::InSubquery {
            expr: e, subquery, ..
        } => {
            rewrite_expr(e, alias, column_map, require_qualified)
                && !select_references_alias(subquery, alias)
        }
        ExprKind::InSubqueryMulti {
            exprs, subquery, ..
        } => {
            exprs
                .iter_mut()
                .all(|e| rewrite_expr(e, alias, column_map, require_qualified))
                && !select_references_alias(subquery, alias)
        }
    }
}

/// Conservative detector for whether `select` (a nested subquery
/// expression's body) references `alias` anywhere at all, at any
/// depth — used to veto rewriting into a scope this pass doesn't
/// attempt to reason about, rather than trying to distinguish a
/// genuinely correlated reference from a same-named but unrelated one.
fn select_references_alias(select: &Select, alias: &str) -> bool {
    select.columns.iter().any(|c| match c {
        ResultColumn::Star => false,
        ResultColumn::TableStar { table } => table.eq_ignore_ascii_case(alias),
        ResultColumn::Expr { expr, .. } => expr_references_alias(expr, alias),
    }) || select
        .where_clause
        .as_ref()
        .is_some_and(|e| expr_references_alias(e, alias))
        || select
            .group_by
            .iter()
            .any(|e| expr_references_alias(e, alias))
        || select
            .having
            .as_ref()
            .is_some_and(|e| expr_references_alias(e, alias))
        || select
            .order_by
            .iter()
            .any(|t| expr_references_alias(&t.expr, alias))
        || select.from.as_ref().is_some_and(|from| {
            table_ref_references_alias(&from.first, alias)
                || from.joins.iter().any(|j| join_references_alias(j, alias))
        })
}

fn table_ref_references_alias(table_ref: &TableRef, alias: &str) -> bool {
    matches!(&table_ref.kind, TableRefKind::Subquery(inner) if select_references_alias(inner, alias))
}

fn join_references_alias(join: &Join, alias: &str) -> bool {
    table_ref_references_alias(&join.table, alias)
        || matches!(&join.constraint, Some(JoinConstraint::On(e)) if expr_references_alias(e, alias))
}

fn expr_references_alias(expr: &Expr, alias: &str) -> bool {
    match &expr.kind {
        ExprKind::Literal(_) | ExprKind::Param(_) => false,
        ExprKind::Column { table, .. } => table
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(alias)),
        ExprKind::FunctionCall { args, .. } => match args {
            FunctionArgs::Star => false,
            FunctionArgs::List(list) => list.iter().any(|e| expr_references_alias(e, alias)),
        },
        ExprKind::Unary { expr: e, .. }
        | ExprKind::IsNull { expr: e, .. }
        | ExprKind::Cast { expr: e, .. }
        | ExprKind::Collate { expr: e, .. }
        | ExprKind::Paren(e) => expr_references_alias(e, alias),
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            expr_references_alias(lhs, alias) || expr_references_alias(rhs, alias)
        }
        ExprKind::Between {
            expr: e, lo, hi, ..
        } => {
            expr_references_alias(e, alias)
                || expr_references_alias(lo, alias)
                || expr_references_alias(hi, alias)
        }
        ExprKind::In { expr: e, list, .. } => {
            expr_references_alias(e, alias) || list.iter().any(|i| expr_references_alias(i, alias))
        }
        ExprKind::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            expr_references_alias(e, alias)
                || expr_references_alias(pattern, alias)
                || escape
                    .as_deref()
                    .is_some_and(|esc| expr_references_alias(esc, alias))
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            operand
                .as_deref()
                .is_some_and(|o| expr_references_alias(o, alias))
                || whens.iter().any(|(w, t)| {
                    expr_references_alias(w, alias) || expr_references_alias(t, alias)
                })
                || else_
                    .as_deref()
                    .is_some_and(|e| expr_references_alias(e, alias))
        }
        ExprKind::Subquery(inner)
        | ExprKind::Exists {
            subquery: inner, ..
        } => select_references_alias(inner, alias),
        ExprKind::InSubquery {
            expr: e, subquery, ..
        } => expr_references_alias(e, alias) || select_references_alias(subquery, alias),
        ExprKind::InSubqueryMulti {
            exprs, subquery, ..
        } => {
            exprs.iter().any(|e| expr_references_alias(e, alias))
                || select_references_alias(subquery, alias)
        }
    }
}

/// Rewrites every column reference in `expr`'s qualifier to `alias` —
/// the subquery's own `WHERE` was written against its single base
/// table, so every column in it belongs to that one table regardless
/// of whether the original reference happened to be qualified; once
/// flattened, that table lives in the outer scope under `alias`.
/// `alias` is `None` when there's no sibling join to disambiguate
/// against: `Scope::single` (the codegen path a from-less-join query
/// takes) has no notion of the FROM clause's own alias, so an
/// explicitly qualified reference against it fails to resolve even
/// outside this pass — a pre-existing gap unrelated to flattening
/// (confirmed against `SELECT * FROM t AS x WHERE x.col > 1` on main).
/// Whether every qualified column in `exprs` names one of the inner
/// query's own table names (`is_own`) -- an outer reference in a derived
/// table's select list can't be carried through flattening (#940).
fn columns_qualified_within(exprs: &[&Expr], is_own: &impl Fn(&str) -> bool) -> bool {
    let mut ok = true;
    for e in exprs {
        visit_columns(e, &mut |table: Option<&str>| {
            ok = ok && table.is_none_or(is_own);
        });
    }
    ok
}

/// Whether `expr` has a column reference without a table qualifier.
fn has_unqualified_column(expr: &Expr) -> bool {
    let mut found = false;
    visit_columns(expr, &mut |table: Option<&str>| {
        found = found || table.is_none();
    });
    found
}

/// Calls `f` with the qualifier of each column reference in `expr`
/// (subqueries left out: their columns are their own).
fn visit_columns<F: FnMut(Option<&str>)>(expr: &Expr, f: &mut F) {
    match &expr.kind {
        ExprKind::Column { table, .. } => f(table.as_deref()),
        ExprKind::Literal(_)
        | ExprKind::Param(_)
        | ExprKind::Subquery(_)
        | ExprKind::Exists { .. } => {}
        ExprKind::InSubquery { expr, .. } => visit_columns(expr, f),
        ExprKind::InSubqueryMulti { exprs, .. } => exprs.iter().for_each(|e| visit_columns(e, f)),
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. }
        | ExprKind::Collate { expr, .. }
        | ExprKind::Paren(expr) => visit_columns(expr, f),
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            visit_columns(lhs, f);
            visit_columns(rhs, f);
        }
        ExprKind::Between { expr, lo, hi, .. } => {
            visit_columns(expr, f);
            visit_columns(lo, f);
            visit_columns(hi, f);
        }
        ExprKind::In { expr, list, .. } => {
            visit_columns(expr, f);
            list.iter().for_each(|e| visit_columns(e, f));
        }
        ExprKind::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            visit_columns(expr, f);
            visit_columns(pattern, f);
            escape.iter().for_each(|e| visit_columns(e, f));
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            operand.iter().for_each(|e| visit_columns(e, f));
            for (w, t) in whens {
                visit_columns(w, f);
                visit_columns(t, f);
            }
            else_.iter().for_each(|e| visit_columns(e, f));
        }
        ExprKind::FunctionCall { args, .. } => {
            if let FunctionArgs::List(list) = args {
                list.iter().for_each(|e| visit_columns(e, f));
            }
        }
    }
}

fn qualify_with_outer_alias(expr: &mut Expr, alias: Option<&str>, own: &[String]) {
    match &mut expr.kind {
        // #940: only the inner table's own columns move to the outer
        // alias; another qualifier names the enclosing query's row.
        ExprKind::Column { table, .. } => {
            let mine = table
                .as_deref()
                .is_none_or(|t| own.iter().any(|n| n.eq_ignore_ascii_case(t)));
            if mine {
                *table = alias.map(str::to_string);
            }
        }
        ExprKind::Unary { expr: e, .. }
        | ExprKind::IsNull { expr: e, .. }
        | ExprKind::Cast { expr: e, .. }
        | ExprKind::Collate { expr: e, .. }
        | ExprKind::Paren(e) => qualify_with_outer_alias(e, alias, own),
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            qualify_with_outer_alias(lhs, alias, own);
            qualify_with_outer_alias(rhs, alias, own);
        }
        ExprKind::Between {
            expr: e, lo, hi, ..
        } => {
            qualify_with_outer_alias(e, alias, own);
            qualify_with_outer_alias(lo, alias, own);
            qualify_with_outer_alias(hi, alias, own);
        }
        ExprKind::In { expr: e, list, .. } => {
            qualify_with_outer_alias(e, alias, own);
            for item in list {
                qualify_with_outer_alias(item, alias, own);
            }
        }
        ExprKind::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            qualify_with_outer_alias(e, alias, own);
            qualify_with_outer_alias(pattern, alias, own);
            if let Some(esc) = escape {
                qualify_with_outer_alias(esc, alias, own);
            }
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                qualify_with_outer_alias(o, alias, own);
            }
            for (w, t) in whens {
                qualify_with_outer_alias(w, alias, own);
                qualify_with_outer_alias(t, alias, own);
            }
            if let Some(e) = else_ {
                qualify_with_outer_alias(e, alias, own);
            }
        }
        ExprKind::FunctionCall { args, .. } => {
            if let FunctionArgs::List(list) = args {
                for e in list {
                    qualify_with_outer_alias(e, alias, own);
                }
            }
        }
        ExprKind::Literal(_)
        | ExprKind::Param(_)
        | ExprKind::Subquery(_)
        | ExprKind::Exists { .. }
        | ExprKind::InSubquery { .. }
        | ExprKind::InSubqueryMulti { .. } => {}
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

fn recurse_into_from_subqueries(select: &mut Select, outer: bool) {
    let Some(from) = &mut select.from else {
        return;
    };
    if let TableRefKind::Subquery(inner) = &mut from.first.kind {
        flatten(inner, outer);
    }
    for join in &mut from.joins {
        if let TableRefKind::Subquery(inner) = &mut join.table.kind {
            flatten(inner, outer);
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

    fn flatten(sql: &str) -> Select {
        let mut select = parse(sql);
        flatten_from_subqueries(&mut select);
        select
    }

    /// Whether `select`'s first FROM table is a plain table after
    /// flattening (rather than still a subquery).
    fn first_is_table(select: &Select) -> bool {
        matches!(
            select.from.as_ref().map(|f| &f.first.kind),
            Some(TableRefKind::Name(_))
        )
    }

    /// The first select item's scalar subquery.
    fn scalar_subquery(select: &Select) -> &Select {
        match select.columns.first() {
            Some(ResultColumn::Expr { expr, .. }) => match &expr.kind {
                ExprKind::Subquery(sub) => sub,
                other => panic!("expected a scalar subquery: {other:?}"),
            },
            other => panic!("expected an expression: {other:?}"),
        }
    }

    // codegen_row_subquery_flatten_try_flatten_table_ref_at_2246ff95 (#940):
    // `given_alias.is_none() && require_qualified`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_try_flatten_table_ref_at_2246ff95__v1_unaliased_beside_a_join_stays(
    ) {
        assert!(!first_is_table(&flatten(
            "SELECT * FROM (SELECT a FROM t) JOIN u ON 1"
        )));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_try_flatten_table_ref_at_2246ff95__v2_aliased_beside_a_join_flattens(
    ) {
        assert!(first_is_table(&flatten(
            "SELECT s.a FROM (SELECT a FROM t) AS s JOIN u ON u.b = s.a"
        )));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_try_flatten_table_ref_at_2246ff95__v3_unaliased_alone_flattens(
    ) {
        assert!(first_is_table(&flatten("SELECT a FROM (SELECT a FROM t)")));
    }

    // codegen_row_subquery_flatten_try_flatten_table_ref_at_53ecc273 (#940):
    // `outer && require_qualified && inner_where…has_unqualified_column`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_try_flatten_table_ref_at_53ecc273__v1_unqualified_in_a_joined_expression_stays(
    ) {
        let top = flatten(
            "SELECT (SELECT count(*) FROM (SELECT a FROM t WHERE a = k) AS x \
             JOIN u ON u.b = x.a) FROM o",
        );
        assert!(!first_is_table(scalar_subquery(&top)));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_try_flatten_table_ref_at_53ecc273__v2_at_top_level_it_flattens(
    ) {
        assert!(first_is_table(&flatten(
            "SELECT x.a FROM (SELECT a FROM t WHERE a = 1) AS x JOIN u ON u.b = x.a"
        )));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_try_flatten_table_ref_at_53ecc273__v3_one_table_in_the_expression_flattens(
    ) {
        let top =
            flatten("SELECT (SELECT count(*) FROM (SELECT a FROM t WHERE a = k) AS x) FROM o");
        assert!(first_is_table(scalar_subquery(&top)));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_try_flatten_table_ref_at_53ecc273__v4_qualified_columns_flatten(
    ) {
        let top = flatten(
            "SELECT (SELECT count(*) FROM (SELECT a FROM t WHERE t.a = o.k) AS x \
             JOIN u ON u.b = x.a) FROM o",
        );
        let sub = scalar_subquery(&top);
        assert!(first_is_table(sub));
        // The outer row's `o.k` keeps its qualifier; `t.a` moves to `x`.
        let text = format!("{}", sub.where_clause.as_ref().unwrap());
        assert!(text.contains("o.k") && text.contains("x.a"), "{text}");
    }

    fn is_flattened(sql: &str) -> bool {
        matches!(flatten(sql).from.unwrap().first.kind, TableRefKind::Name(_))
    }

    fn star_qualifiers(select: &Select) -> Vec<String> {
        select
            .columns
            .iter()
            .map(|c| match c {
                ResultColumn::TableStar { table } => table.clone(),
                ResultColumn::Star => "*".to_string(),
                ResultColumn::Expr { .. } => "expr".to_string(),
            })
            .collect()
    }

    // codegen_row_subquery_flatten_rewrite_alias_in_select_07b51d2c:
    // `matches!(column_map, ColumnMap::Explicit(_))` (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_rewrite_alias_in_select_07b51d2c__v1_an_outer_star_after_an_explicit_list_is_not_flattened(
    ) {
        // Next to a join the star also covers `u`'s columns (#922).
        for sql in [
            "SELECT * FROM (SELECT a FROM t) AS s JOIN u ON s.a = u.a",
            "SELECT * FROM (SELECT b AS x, a FROM t) AS s JOIN u ON s.a = u.a",
        ] {
            assert!(!is_flattened(sql), "{sql}");
        }
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_rewrite_alias_in_select_07b51d2c__v2_an_outer_star_after_a_star_is_flattened(
    ) {
        for sql in [
            "SELECT * FROM (SELECT * FROM t) AS s",
            "SELECT * FROM (SELECT t.* FROM t) AS s",
            "SELECT * FROM (SELECT t.*, t.* FROM t) AS s",
        ] {
            assert!(is_flattened(sql), "{sql}");
        }
    }
    /// #922: alone in FROM, an outer `*` over an explicit list flattens to
    /// that list, each column under the subquery's output name.
    #[test]
    fn an_outer_star_alone_over_an_explicit_list_flattens_to_it() {
        let select = flatten("SELECT * FROM (SELECT b AS x, a FROM t) AS s WHERE x = 1");
        assert!(matches!(
            select.from.as_ref().unwrap().first.kind,
            TableRefKind::Name(_)
        ));
        let columns: Vec<(String, Option<String>)> = select
            .columns
            .iter()
            .map(|c| match c {
                ResultColumn::Expr {
                    expr:
                        Expr {
                            kind: ExprKind::Column { name, .. },
                            ..
                        },
                    alias,
                } => (name.clone(), alias.clone()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            columns,
            [
                ("b".to_string(), Some("x".to_string())),
                ("a".to_string(), None)
            ]
        );
    }

    // codegen_row_subquery_flatten_rewrite_alias_in_select_3d8792e1:
    // `let ColumnMap::Repeated(copies) = column_map` (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_rewrite_alias_in_select_3d8792e1__v1_a_repeated_projection_spells_the_star_out(
    ) {
        let select = flatten("SELECT * FROM (SELECT t.*, t.*, t.* FROM t) AS s");
        assert_eq!(star_qualifiers(&select), ["s", "s", "s"]);
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_rewrite_alias_in_select_3d8792e1__v2_other_projections_leave_the_star_alone(
    ) {
        let select = flatten("SELECT * FROM (SELECT * FROM t) AS s");
        assert_eq!(star_qualifiers(&select), ["*"]);
    }
    // codegen_row_subquery_flatten_rewrite_alias_in_select_71a2d962:
    // `!expand_stars(&mut candidate, alias, *copies)` (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_rewrite_alias_in_select_71a2d962__v1_a_from_item_without_a_name_blocks_flattening(
    ) {
        // The UNNEST has no alias, so the star cannot be qualified.
        assert!(!is_flattened(
            "SELECT * FROM (SELECT t.*, t.* FROM t) AS s JOIN UNNEST(1) ON 1"
        ));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_rewrite_alias_in_select_71a2d962__v2_named_from_items_flatten(
    ) {
        assert!(is_flattened(
            "SELECT * FROM (SELECT t.*, t.* FROM t) AS s JOIN u ON s.a = u.a"
        ));
    }
    // codegen_row_subquery_flatten_expand_stars_739752c8:
    // `qualifier.eq_ignore_ascii_case(alias)` (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_expand_stars_739752c8__v1_the_flattened_alias_repeats() {
        let select = flatten("SELECT * FROM (SELECT t.*, t.* FROM t) AS s JOIN u ON s.a = u.a");
        assert_eq!(star_qualifiers(&select), ["s", "s", "u"]);
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_expand_stars_739752c8__v2_another_from_item_appears_once()
    {
        let select = flatten("SELECT * FROM u JOIN (SELECT t.*, t.* FROM t) AS s ON s.a = u.a");
        assert_eq!(star_qualifiers(&select), ["u", "s", "s"]);
    }
    // codegen_row_subquery_flatten_rewrite_expr_84a93720: `!require_qualified` (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_rewrite_expr_84a93720__v1_alone_the_qualifier_is_dropped()
    {
        let select = flatten("SELECT s.a FROM (SELECT * FROM t) AS s");
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected Expr result column");
        };
        assert!(matches!(&expr.kind, ExprKind::Column { table: None, .. }));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_subquery_flatten_rewrite_expr_84a93720__v2_next_to_a_join_the_alias_stays()
    {
        let select = flatten("SELECT s.a FROM (SELECT * FROM t) AS s JOIN u ON s.a = u.a");
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected Expr result column");
        };
        assert!(
            matches!(&expr.kind, ExprKind::Column { table: Some(t), .. } if t == "s"),
            "{expr:?}"
        );
    }

    /// Every expression shape that can hold a reference to the alias,
    /// placed inside a nested subquery: flattening must refuse each (#650
    /// coverage of the reference scan).
    #[test]
    fn a_reference_to_the_alias_in_any_nested_shape_blocks_flattening() {
        let shapes = [
            "-s.a > 1",
            "NOT s.a",
            "s.a IS NULL",
            "CAST(s.a AS INTEGER) > 1",
            "(s.a) > 1",
            "s.a COLLATE NOCASE = 'x'",
            "s.a + 1 > 1",
            "s.a IS 1",
            "s.a BETWEEN 1 AND 2",
            "s.a IN (1, 2)",
            "s.a LIKE 'x' ESCAPE '!'",
            "CASE WHEN s.a THEN 1 ELSE 2 END > 1",
            "CASE s.a WHEN 1 THEN 1 END > 1",
            "abs(s.a) > 1",
            "abs(*) > 1 AND s.a",
            "EXISTS (SELECT 1 FROM v WHERE s.a = v.a)",
            "(SELECT s.a) > 1",
            "s.a IN (SELECT 1)",
            "(s.a, 1) IN (SELECT 1, 2)",
        ];
        for shape in shapes {
            let sql = format!(
                "SELECT s.a FROM (SELECT a FROM t) AS s \
                 WHERE EXISTS (SELECT 1 FROM v WHERE {shape})"
            );
            assert!(!is_flattened(&sql), "{shape}");
        }
        // The same reference in the nested query's own result columns,
        // GROUP BY, HAVING, ORDER BY, FROM subquery and ON clause.
        for sql in [
            "SELECT s.a FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT s.a FROM v)",
            "SELECT s.a FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v GROUP BY s.a)",
            "SELECT s.a FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v GROUP BY 1 HAVING s.a)",
            "SELECT s.a FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v ORDER BY s.a)",
            "SELECT s.a FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM (SELECT s.a FROM v))",
            "SELECT s.a FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v JOIN w ON s.a = w.a)",
        ] {
            assert!(!is_flattened(sql), "{sql}");
        }
    }

    /// `*` after an explicit column list in a repeated projection: the
    /// other result columns pass through unchanged (#650).
    #[test]
    fn a_repeated_projection_keeps_other_outer_columns() {
        let select = flatten("SELECT a, *, s.b FROM (SELECT t.*, t.* FROM t) AS s");
        assert_eq!(star_qualifiers(&select), ["expr", "s", "s", "expr"]);
    }

    #[test]
    fn flattens_star_subquery_into_base_table() {
        let select = flatten("SELECT * FROM (SELECT * FROM t) AS s WHERE s.a > 1");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Name(n) if n == "t"));
        assert_eq!(from.first.alias.as_deref(), Some("s"));
        // s.a > 1 rewritten to unqualified a > 1 (no sibling join).
        let where_str = format!("{:?}", select.where_clause.unwrap());
        assert!(where_str.contains("\"a\""));
        assert!(!where_str.contains("\"s\""));
    }

    #[test]
    fn flattens_explicit_column_list_and_rewrites_alias() {
        let select = flatten("SELECT s.x FROM (SELECT a AS x, b FROM t) AS s WHERE s.x > 1");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Name(n) if n == "t"));
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected Expr result column");
        };
        let ExprKind::Column { name, .. } = &expr.kind else {
            panic!("expected Column expr");
        };
        assert_eq!(name, "a");
    }

    #[test]
    fn merges_inner_where_with_outer_where() {
        let select = flatten("SELECT * FROM (SELECT * FROM t WHERE b > 0) AS s WHERE s.a > 1");
        let where_clause = select.where_clause.unwrap();
        assert!(matches!(
            where_clause.kind,
            ExprKind::Binary {
                op: BinaryOp::And,
                ..
            }
        ));
    }

    #[test]
    fn requalifies_when_sibling_join_present() {
        let select =
            flatten("SELECT s.a FROM (SELECT a FROM t) AS s JOIN u ON s.a = u.a WHERE s.a > 1");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Name(n) if n == "t"));
        let where_str = format!("{:?}", select.where_clause.unwrap());
        assert!(where_str.contains("\"s\""));
    }

    #[test]
    fn does_not_flatten_distinct_subquery() {
        let select = flatten("SELECT * FROM (SELECT DISTINCT a FROM t) AS s");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn does_not_flatten_aggregate_subquery() {
        let select = flatten("SELECT * FROM (SELECT count(*) FROM t) AS s");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn does_not_flatten_subquery_with_limit() {
        let select = flatten("SELECT * FROM (SELECT a FROM t LIMIT 5) AS s");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn does_not_flatten_subquery_with_having() {
        let select = flatten("SELECT * FROM (SELECT a FROM t GROUP BY a HAVING count(*) > 1) AS s");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn does_not_flatten_compound_subquery() {
        let select = flatten("SELECT * FROM (SELECT a FROM t UNION SELECT a FROM t2) AS s");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn does_not_flatten_subquery_with_join_in_its_own_from() {
        let select = flatten("SELECT * FROM (SELECT t.a FROM t JOIN u ON t.a = u.a) AS s");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn does_not_flatten_across_left_join() {
        let select = flatten("SELECT * FROM t LEFT JOIN (SELECT a FROM u) AS s ON t.a = s.a");
        let from = select.from.unwrap();
        assert!(matches!(
            &from.joins[0].table.kind,
            TableRefKind::Subquery(_)
        ));
    }

    #[test]
    fn bails_on_alias_star_reference() {
        let select = flatten("SELECT s.* FROM (SELECT a FROM t) AS s");
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn bails_when_alias_referenced_inside_nested_subquery() {
        let select = flatten(
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v WHERE v.x = s.a)",
        );
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn flattens_join_slot_subquery() {
        let select = flatten("SELECT t.a, s.a FROM t JOIN (SELECT a FROM u) AS s ON t.a = s.a");
        let from = select.from.unwrap();
        assert!(matches!(&from.joins[0].table.kind, TableRefKind::Name(n) if n == "u"));
    }

    #[test]
    fn rewrite_expr_covers_every_expr_kind_that_can_reference_the_alias() {
        let select = flatten(
            "SELECT s.a, count(s.a) FROM (SELECT a FROM t) AS s JOIN u ON s.a = u.a \
             WHERE CASE WHEN s.a BETWEEN 1 AND 10 THEN s.a IN (1, 2, 3) \
                        ELSE s.a LIKE 'x%' ESCAPE '\\' END \
               AND CAST(s.a AS INTEGER) IS NULL \
               AND (-s.a) IS NOT NULL \
               AND s.a IS 1 \
               AND (s.a) = 1 \
             GROUP BY s.a HAVING s.a > 1 ORDER BY s.a",
        );
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Name(n) if n == "t"));
        // Sibling join present, so require_qualified is true: every
        // rewritten reference is re-qualified as `s.a`, not bare `a`.
        let where_str = format!("{:?}", select.where_clause.unwrap());
        assert!(where_str.contains("\"s\""));
    }

    #[test]
    fn rewrite_expr_rejects_unmapped_column_in_nested_position() {
        // `s.missing` inside a CASE arm isn't in the explicit column
        // map, so the whole rewrite bails and the subquery stays put.
        let select = flatten(
            "SELECT * FROM (SELECT a FROM t) AS s WHERE CASE WHEN 1 THEN s.missing ELSE 0 END",
        );
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn inner_where_qualify_covers_every_expr_kind() {
        // The inner subquery's own WHERE gets re-qualified via
        // `qualify_with_outer_alias` once merged into the outer WHERE —
        // exercise that recursion's arms directly through a rich inner
        // predicate, in a sibling-join query (so `require_qualified` is
        // true and the alias actually gets substituted back in).
        let select = flatten(
            "SELECT s.a FROM (SELECT a FROM t \
               WHERE CASE WHEN a BETWEEN 1 AND 10 THEN a IN (1, 2) ELSE a LIKE 'y' END \
                 AND -a IS NOT NULL AND (a) = 1 AND foo(a, a)) AS s \
             JOIN u ON s.a = u.a",
        );
        let where_str = format!("{:?}", select.where_clause.unwrap());
        assert!(where_str.contains("\"s\""));
    }

    #[test]
    fn select_references_alias_checks_group_by_having_order_by_and_joins() {
        for sql in [
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v GROUP BY s.a)",
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v HAVING s.a > 1)",
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v ORDER BY s.a)",
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM v JOIN w ON s.a = w.a)",
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT s.* FROM v)",
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS (SELECT 1 FROM (SELECT 1 FROM v WHERE s.a = 1) AS z)",
        ] {
            let select = flatten(sql);
            let from = select.from.unwrap();
            assert!(
                matches!(&from.first.kind, TableRefKind::Subquery(_)),
                "expected {sql} to stay unflattened"
            );
        }
    }

    #[test]
    fn in_subquery_and_in_subquery_multi_veto_flattening_when_correlated() {
        let select = flatten(
            "SELECT * FROM (SELECT a FROM t) AS s \
             WHERE s.a IN (SELECT x FROM v WHERE v.x = s.a)",
        );
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));

        let select = flatten(
            "SELECT * FROM (SELECT a FROM t) AS s \
             WHERE (s.a, s.a) IN (SELECT x, y FROM v WHERE v.x = s.a)",
        );
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn expr_references_alias_covers_every_expr_kind() {
        let select = flatten(
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS ( \
                SELECT 1 FROM v WHERE \
                    CASE WHEN s.a BETWEEN 1 AND 10 THEN s.a IN (1, 2) ELSE s.a LIKE 'x' END \
                    AND CAST(s.a AS INTEGER) IS NULL \
                    AND (-s.a) \
                    AND foo(s.a) \
             )",
        );
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn expr_references_alias_descends_into_in_subquery_variants() {
        let select = flatten(
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS ( \
                SELECT 1 FROM v WHERE v.x IN (SELECT y FROM w WHERE w.y = s.a) \
             )",
        );
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));

        let select = flatten(
            "SELECT * FROM (SELECT a FROM t) AS s WHERE EXISTS ( \
                SELECT 1 FROM v WHERE (v.x, v.y) IN (SELECT p, q FROM w WHERE w.p = s.a) \
             )",
        );
        let from = select.from.unwrap();
        assert!(matches!(&from.first.kind, TableRefKind::Subquery(_)));
    }

    #[test]
    fn try_flatten_table_ref_at_early_return_branches() {
        // First table ref isn't a Subquery at all.
        let select = flatten("SELECT * FROM t");
        assert!(matches!(&select.from.unwrap().first.kind, TableRefKind::Name(n) if n == "t"));

        // Subquery's own FROM is missing entirely (`SELECT 1`).
        let select = flatten("SELECT * FROM (SELECT 1) AS s");
        assert!(matches!(
            &select.from.unwrap().first.kind,
            TableRefKind::Subquery(_)
        ));

        // Subquery's own FROM is itself a subquery, not a base table Name.
        let select = flatten("SELECT * FROM (SELECT * FROM (SELECT 1) AS z) AS s");
        assert!(matches!(
            &select.from.unwrap().first.kind,
            TableRefKind::Subquery(_)
        ));
    }

    #[test]
    fn flatten_from_subqueries_is_a_noop_without_a_from_clause() {
        let select = flatten("SELECT 1");
        assert!(select.from.is_none());
    }

    #[test]
    fn recurses_into_nested_from_subqueries() {
        // The outer subquery's own FROM is itself a subquery, so
        // `subquery_flatten_safe` rejects flattening `s` directly — but
        // `recurse_into_from_subqueries` still descends and flattens the
        // inner `inner_s` subquery into its base table.
        let select = flatten("SELECT * FROM (SELECT * FROM (SELECT * FROM t) AS inner_s) AS s");
        let from = select.from.unwrap();
        let TableRefKind::Subquery(inner) = &from.first.kind else {
            panic!("expected outer subquery to remain unflattened");
        };
        let inner_from = inner.from.as_ref().unwrap();
        assert!(matches!(&inner_from.first.kind, TableRefKind::Name(n) if n == "t"));
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::flatten_from_subqueries;
    use crate::parser::ast::{Select, TableRefKind};
    use crate::parser::row::{parse_select, ParseOutcome};

    fn sel(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(select) => *select,
            other => panic!("{sql:?} must parse, got {other:?}"),
        }
    }

    // codegen_row_subquery_flatten_subquery_flatten_safe_fa31beb2: the six-way "rows-changing clause" guard in
    // `subquery_flatten_safe`. Observable: the FROM-subquery is replaced by
    // the base table (`TableRefKind::Name`) only when every leaf is false.
    fn flattened(inner: &str) -> bool {
        let mut select = sel(&format!("SELECT x FROM ({inner}) AS s"));
        flatten_from_subqueries(&mut select);
        matches!(
            select.from.as_ref().unwrap().first.kind,
            TableRefKind::Name(_)
        )
    }

    #[test]
    fn mcdc__codegen_row_subquery_flatten_subquery_flatten_safe_fa31beb2__v1_plain_subquery_is_flattened(
    ) {
        assert!(flattened("SELECT a AS x FROM u"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_flatten_subquery_flatten_safe_fa31beb2__v2_distinct_blocks_flattening(
    ) {
        assert!(!flattened("SELECT DISTINCT a AS x FROM u"));
    }

    /// `HAVING` necessarily rides on a `GROUP BY`; the `having` leaf is the
    /// one being exercised true here.
    #[test]
    fn mcdc__codegen_row_subquery_flatten_subquery_flatten_safe_fa31beb2__v3_having_blocks_flattening(
    ) {
        assert!(!flattened("SELECT a AS x FROM u GROUP BY a HAVING a > 1"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_flatten_subquery_flatten_safe_fa31beb2__v4_group_by_blocks_flattening(
    ) {
        assert!(!flattened("SELECT a AS x FROM u GROUP BY a"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_flatten_subquery_flatten_safe_fa31beb2__v5_limit_blocks_flattening(
    ) {
        assert!(!flattened("SELECT a AS x FROM u LIMIT 1"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_flatten_subquery_flatten_safe_fa31beb2__v6_compound_blocks_flattening(
    ) {
        assert!(!flattened(
            "SELECT a AS x FROM u UNION ALL SELECT a AS x FROM u"
        ));
    }

    #[test]
    fn mcdc__codegen_row_subquery_flatten_subquery_flatten_safe_fa31beb2__v7_aggregate_blocks_flattening(
    ) {
        assert!(!flattened("SELECT max(a) AS x FROM u"));
    }
}
