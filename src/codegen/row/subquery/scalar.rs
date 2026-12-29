// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Scalar/`EXISTS`/`IN` subquery-expression compilation — see
//! `super`'s module doc.

use super::from_clause::resolve_subquery_schema;
use super::outer::{bind_outer_references, in_comparisons, with_affinity};
use super::{select_id, Comparison, HoistedSet, HoistedSubquery};
use crate::codegen::row::expr::{compile_cond, compile_value};
use crate::codegen::row::select::join_access::{choose_join_access, conjuncts, emit_seek};
use crate::codegen::row::select::{
    compile_grouped_scan, select_has_aggregate, try_compile_index_only_count,
    try_compile_index_only_sum, CodegenError, ScanCursors,
};
use crate::codegen::row::{
    p4_coll_seq, CondTargets, Emitter, Label, NullTarget, RegAlloc, Scope, Target,
};
use crate::parser::ast::{
    CompoundOp, Distinctness, Expr, ExprKind, Literal, OrderingTerm, ResultColumn, Select,
};
use crate::parser::Span;
use crate::vm::row::{Instruction, Opcode, P4};

/// A subquery's single projected result-column expression — scalar
/// subqueries and single-column `IN (SELECT ...)` both need exactly one
/// (`SELECT *`/`table.*`/more than one column is `Unsupported`); see
/// [`multi_result_exprs`] for the multi-column `IN` counterpart.
fn single_result_expr(subselect: &Select) -> Result<&Expr, CodegenError> {
    match subselect.columns.as_slice() {
        [ResultColumn::Expr { expr, .. }] => Ok(expr),
        _ => Err(CodegenError::Unsupported {
            reason: "a scalar/IN subquery must project exactly one expression column".to_string(),
        }),
    }
}

/// A subquery's N projected result-column expressions for
/// multi-column `IN` (#251) — `SELECT *`/`table.*` isn't supported
/// here (arity must be known statically from the expression list).
fn multi_result_exprs(subselect: &Select) -> Result<Vec<&Expr>, CodegenError> {
    subselect
        .columns
        .iter()
        .map(|c| match c {
            ResultColumn::Expr { expr, .. } => Ok(expr),
            _ => Err(CodegenError::Unsupported {
                reason: "a multi-column IN subquery's result columns must be plain expressions \
                         (no * / table.*)"
                    .to_string(),
            }),
        })
        .collect()
}

/// Compiles each of `exprs` into a value register, requiring the
/// results land in a contiguous range (mirrors `select.rs`'s
/// `MakeRecord` contiguity check) — returns `(first register, count)`.
fn compile_contiguous(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    scope: &Scope,
    exprs: impl IntoIterator<Item = impl std::borrow::Borrow<Expr>>,
    what: &str,
) -> Result<(i32, i32), CodegenError> {
    let mut regs = Vec::new();
    for e in exprs {
        regs.push(compile_value(em, reg, scope, e.borrow())?);
    }
    let Some(&first) = regs.first() else {
        return Err(CodegenError::Unsupported {
            reason: format!("{what} must not be empty"),
        });
    };
    for (i, r) in regs.iter().enumerate() {
        let want = first.saturating_add(i32::try_from(i).unwrap_or(i32::MAX));
        if *r != want {
            return Err(CodegenError::Unsupported {
                reason: format!("{what} must land in contiguous registers"),
            });
        }
    }
    Ok((first, i32::try_from(regs.len()).unwrap_or(0)))
}

/// Whether an expression subquery is more than one table scanned under a
/// `WHERE`, so that its rows are produced by the ordinary `SELECT` pipeline
/// into a table first.
fn needs_materializing(select: &Select) -> bool {
    let star = |column: &ResultColumn| !matches!(column, ResultColumn::Expr { .. });
    !select.compound.is_empty()
        || crate::codegen::row::select::window::select_has_window(select)
        || select.columns.iter().any(star)
        || select.with_clause.is_some()
        || select
            .from
            .as_ref()
            .is_none_or(|from| !from.joins.is_empty())
        || matches!(select.distinct, Some(Distinctness::Distinct))
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select_has_aggregate(select)
}

/// Runs every arm of a compound subquery expression into a fresh ephemeral
/// table and returns its cursor (#1102). `columns`, when the expression
/// form fixes it, is the number of result columns it needs.
///
/// An arm's own tables come first; a name none of them has reads the
/// outer row (db-core#1103).
fn materialize_compound_expression(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    subselect: &Select,
    columns: Option<usize>,
) -> Result<i32, CodegenError> {
    // Bare constant arms are materialized without the compound scan's own
    // arity check.
    for arm in &subselect.compound {
        let is_expr = |column: &ResultColumn| matches!(column, ResultColumn::Expr { .. });
        if subselect.columns.iter().all(is_expr)
            && arm.columns.iter().all(is_expr)
            && arm.columns.len() != subselect.columns.len()
        {
            return Err(CodegenError::CompoundColumnMismatch {
                expected: subselect.columns.len(),
                found: arm.columns.len(),
            });
        }
    }
    let bound = bind_outer_references(em, reg, outer_scope, subselect)?;
    let cursor = reg.alloc_cursor();
    reg.enter_expression_source();
    let materialized =
        super::materialize_from_subquery(em, reg, &bound, &outer_scope.catalog, cursor);
    reg.leave_expression_source();
    let found = materialized?.columns.len();
    match columns {
        Some(expected) if expected != found => Err(CodegenError::Unsupported {
            reason: format!(
                "the subquery must project {expected} column(s), but it projects {found}"
            ),
        }),
        _ => Ok(cursor),
    }
}

/// The compound a scalar subquery reads its one row from, so that it is the
/// row sqlite3 returns. Without `ORDER BY` or `LIMIT` sqlite3 takes the
/// first row in arm order, deduplicating nothing; but where `UNION ALL` arms
/// follow a `UNION` it merges them in sorted order.
fn scalar_compound(subselect: &Select) -> Select {
    let mut select = subselect.clone();
    let set_operation = |arm: &crate::parser::ast::CompoundSelect| {
        matches!(arm.op, CompoundOp::Intersect | CompoundOp::Except)
    };
    if !select.order_by.is_empty()
        || select.limit.is_some()
        || select.compound.iter().any(set_operation)
    {
        return select;
    }
    let ends_in_union = select
        .compound
        .last()
        .is_some_and(|arm| arm.op == CompoundOp::Union);
    let has_union = select
        .compound
        .iter()
        .any(|arm| arm.op == CompoundOp::Union);
    if has_union && !ends_in_union {
        let span = Span::default();
        select.order_by.push(OrderingTerm {
            expr: Expr {
                kind: ExprKind::Literal(Literal::Integer(1)),
                span,
            },
            desc: None,
            nulls_last: None,
        });
    } else {
        for arm in &mut select.compound {
            arm.op = CompoundOp::UnionAll;
        }
    }
    select
}

/// Fills a fresh ephemeral membership index with every row of a compound
/// `IN` subquery of `columns` columns, returning its cursor.
fn materialize_compound_in_set(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    subselect: &Select,
    comparison: Comparison,
    nonempty: i32,
) -> Result<i32, CodegenError> {
    let rows = materialize_compound_expression(em, reg, outer_scope, subselect, Some(1))?;
    let eph_cursor = reg.alloc_cursor();
    em.emit(Instruction::new(Opcode::OpenEphemeral, eph_cursor, 0, 0));
    let scan_end = em.new_label();
    let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, rows, 0, 0));
    em.patch_p2(rewind_addr, scan_end);
    let loop_start = em.new_label();
    em.place(loop_start);
    em.emit(Instruction::new(Opcode::Integer, 1, nonempty, 0));
    let value = reg.alloc();
    em.emit(Instruction::new(Opcode::Column, rows, 0, value));
    emit_set_insert(em, reg, eph_cursor, value, comparison);
    let next_addr = em.emit(Instruction::new(Opcode::Next, rows, 0, 0));
    em.patch_p2(next_addr, loop_start);
    em.place(scan_end);
    Ok(eph_cursor)
}

/// Adds the value in `register` to the `IN` set `eph_cursor`.
fn emit_set_insert(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    eph_cursor: i32,
    register: i32,
    comparison: Comparison,
) {
    let value = with_affinity(em, reg, register, comparison.affinity);
    let key = P4::SeekKey(vec![comparison.collation]);
    em.emit(Instruction::with_p4(
        Opcode::FilterAdd,
        eph_cursor,
        0,
        value,
        key.clone(),
    ));
    em.emit(Instruction::with_p4(
        Opcode::IdxInsert,
        eph_cursor,
        value,
        0,
        key,
    ));
}

/// Compiles a scalar subquery `(SELECT ...)` (#238) into a fresh
/// register: NULL if the subquery yields zero rows, otherwise its
/// first result column's value from the *first* row returned (matching
/// SQLite: more than one row silently takes the first rather than
/// erroring).
pub(crate) fn compile_scalar_subquery(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    subselect: &Select,
) -> Result<i32, CodegenError> {
    let subselect = &*crate::codegen::row::subquery::expand_with_clause(subselect)?;
    // A lone aggregate, and a plain FROM-less value, are compiled in place.
    if needs_materializing(subselect)
        && (!subselect.compound.is_empty()
            || crate::codegen::row::select::window::select_has_window(subselect)
            || subselect.with_clause.is_some()
            || subselect.from.as_ref().is_some_and(|f| !f.joins.is_empty())
            || (subselect.from.is_none() && subselect.where_clause.is_some())
            || !subselect.group_by.is_empty()
            || subselect.having.is_some()
            || !subselect.order_by.is_empty()
            || subselect.limit.is_some())
    {
        let dest = reg.alloc();
        em.emit(Instruction::new(Opcode::Null, 0, dest, 0));
        let select = scalar_compound(subselect);
        let rows = materialize_compound_expression(em, reg, outer_scope, &select, Some(1))?;
        let end_label = em.new_label();
        let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, rows, 0, 0));
        em.patch_p2(rewind_addr, end_label);
        em.emit(Instruction::new(Opcode::Column, rows, 0, dest));
        em.place(end_label);
        return Ok(dest);
    }
    let dest = reg.alloc();
    em.emit(Instruction::new(Opcode::Null, 0, dest, 0));

    let catalog = outer_scope.catalog.clone();
    let resolved = resolve_subquery_schema(subselect, &catalog)?;
    let Some(schema) = resolved else {
        // No FROM: a single computed expression, evaluated exactly
        // once (no rows to iterate).
        let col_expr = single_result_expr(subselect)?;
        let empty_scope = Scope::default()
            .with_catalog(catalog)
            .with_outer(outer_scope.clone());
        let v = compile_value(em, reg, &empty_scope, col_expr)?;
        em.emit(Instruction::new(Opcode::Copy, v, dest, 0));
        return Ok(dest);
    };

    let sub_cursor = reg.alloc_cursor();
    let schema = std::rc::Rc::new(schema);

    // #940: a table, or a FROM-subquery materialized.
    super::open_subquery_source(
        em,
        reg,
        subselect,
        &schema,
        &outer_scope.catalog,
        sub_cursor,
    )?;

    if select_has_aggregate(subselect) {
        // #304: the subquery's projected expression contains an
        // aggregate call (e.g. `(SELECT max(x) FROM t ...)`) — route
        // through the same implicit-whole-table-group machinery #287
        // built for a top-level `GROUP BY`-less aggregate query, via
        // its `sink` callback, instead of `compile_value`'s plain
        // (aggregate-rejecting) expression path. `compile_grouped_scan`
        // always emits exactly one finalized group's registers, so the
        // sink just copies the first of them into `dest` — no loop/
        // `Rewind`/`Next`/`WHERE`-skip bookkeeping needed here, that's
        // all internal to `compile_grouped_scan` now.
        let cursors = ScanCursors {
            table: sub_cursor,
            sort: reg.alloc_cursor(),
            pseudo: reg.alloc_cursor(),
            distinct: reg.alloc_cursor(),
        };
        let mut sink = |em: &mut Emitter, _reg: &mut RegAlloc, first: i32, _count: i32| {
            em.emit(Instruction::new(Opcode::Copy, first, dest, 0));
            Ok(())
        };
        // #634: try the same index-only fast paths top-level aggregate
        // queries get (`entry.rs`'s dispatch order) before falling back
        // to `compile_grouped_scan`'s buffer-then-flush machinery — a
        // subquery's projected aggregate is otherwise never given the
        // chance at an index-only scan.
        if try_compile_index_only_count(em, reg, subselect, &schema, cursors, &catalog, &mut sink)?
        {
            return Ok(dest);
        }
        if try_compile_index_only_sum(em, reg, subselect, &schema, cursors, &mut sink)? {
            return Ok(dest);
        }
        let end_label = em.new_label();
        compile_grouped_scan(
            em,
            reg,
            subselect,
            &schema,
            cursors,
            end_label,
            &catalog,
            true,
            Some(outer_scope),
            // A scalar subquery's own scan carries no stats (#498): it
            // behaves as before the seek-versus-scan gate existed.
            &crate::codegen::row::planner::Stats::default(),
            &mut sink,
        )?;
        em.place(end_label);
        return Ok(dest);
    }

    let col_expr = single_result_expr(subselect)?;
    let sub_scope = Scope::single(&schema, sub_cursor)
        .with_catalog(catalog)
        .with_outer(outer_scope.clone());

    let end_label = em.new_label();

    // #434: a `WHERE` clause that's a single equality between this
    // subquery's own table and a safe outer-query probe (the
    // correlated case) compiles to a `SeekRowid`/`SeekIndexEq` point
    // lookup — the same #243 join-level access strategy
    // (`join_access::choose_join_access`) a `JOIN ... ON` condition
    // gets — instead of an unconditional `Rewind`/`Next` scan. This is
    // the actual technique the sqlite3 oracle uses for this exact
    // query shape (confirmed via `EXPLAIN`: `cat = t.y` compiles to a
    // single `SeekRowid`, never a table scan, and the subquery is
    // simply re-run per outer row — no caching at all), and it makes
    // #314's memoization cache unnecessary for this shape (that cache
    // still helps a correlated subquery whose `WHERE` isn't a seekable
    // equality).
    let seek_access = subselect.where_clause.as_ref().and_then(|where_expr| {
        let sub_binding = sub_scope.tables.first()?;
        choose_join_access(sub_binding, &conjuncts(where_expr), &outer_scope.tables)
    });

    if let Some(access) = seek_access {
        let value_reg = compile_value(em, reg, outer_scope, access.operand())?;
        emit_seek(
            em,
            reg,
            &access,
            schema.database_p3(),
            sub_cursor,
            value_reg,
            end_label,
            &schema,
            false,
            |em, reg, skip| {
                // The seek only narrows the search: `WHERE` decides.
                if let Some(where_expr) = &subselect.where_clause {
                    compile_cond(
                        em,
                        reg,
                        &sub_scope,
                        where_expr,
                        CondTargets::null_is_false(Target::Fallthrough, Target::Jump(skip)),
                    )?;
                }
                let v = compile_value(em, reg, &sub_scope, col_expr)?;
                em.emit(Instruction::new(Opcode::Copy, v, dest, 0));
                em.goto(end_label);
                Ok(())
            },
        )?;
        em.place(end_label);
        return Ok(dest);
    }

    let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, sub_cursor, 0, 0));
    em.patch_p2(rewind_addr, end_label);
    let loop_start = em.new_label();
    em.place(loop_start);

    let skip = em.new_label();
    if let Some(where_expr) = &subselect.where_clause {
        compile_cond(
            em,
            reg,
            &sub_scope,
            where_expr,
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(skip)),
        )?;
    }
    let v = compile_value(em, reg, &sub_scope, col_expr)?;
    em.emit(Instruction::new(Opcode::Copy, v, dest, 0));
    em.goto(end_label);

    em.place(skip);
    let next_addr = em.emit(Instruction::new(Opcode::Next, sub_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    em.place(end_label);
    Ok(dest)
}

/// Compiles `EXISTS (SELECT ...)`/`NOT EXISTS (SELECT ...)` (#238) as a
/// jump: runs the subquery's scan and jumps to the true continuation as
/// soon as one row satisfies its `WHERE` clause (or immediately, if it
/// has none), without materializing anything — cheaper than the
/// scalar/`IN` forms since `EXISTS` never needs a row's actual values.
/// `EXISTS` is always definitely true or false (never SQL's unknown),
/// so `targets.on_null` is not consulted.
///
/// #580: when the `WHERE` clause is a single correlated equality
/// against a rowid or unique index (the same shape #434 detects for
/// scalar subqueries via `choose_join_access`), this compiles to a
/// `SeekRowid`/`SeekIndexEq` point lookup instead of an unconditional
/// `Rewind`/`Next` scan — no scan loop at all, not merely an early exit
/// from one.
pub(crate) fn compile_exists(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    subselect: &Select,
    negated: bool,
    targets: CondTargets,
) -> Result<(), CodegenError> {
    let subselect = &*crate::codegen::row::subquery::expand_with_clause(subselect)?;
    // Anything that can change how many rows there are is run in full.
    if !subselect.compound.is_empty()
        || subselect.from.is_none()
        || subselect.limit.is_some()
        || !subselect.group_by.is_empty()
        || subselect.having.is_some()
    {
        let rows = materialize_compound_expression(em, reg, outer_scope, subselect, None)?;
        let (exists_true, exists_false) = if negated {
            (targets.on_false, targets.on_true)
        } else {
            (targets.on_true, targets.on_false)
        };
        let (t_label, t_is_new) = crate::codegen::row::expr::ensure_label(em, exists_true);
        let not_found = em.new_label();
        let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, rows, 0, 0));
        em.patch_p2(rewind_addr, not_found);
        em.goto(t_label);
        em.place(not_found);
        if let Target::Jump(fl) = exists_false {
            em.goto(fl);
        }
        if t_is_new {
            em.place(t_label);
        }
        return Ok(());
    }
    let catalog = outer_scope.catalog.clone();
    let resolved = resolve_subquery_schema(subselect, &catalog)?;
    let Some(schema) = resolved else {
        return Err(CodegenError::Unsupported {
            reason: "EXISTS (SELECT ...) requires a FROM clause".to_string(),
        });
    };
    let sub_cursor = reg.alloc_cursor();
    let sub_scope = Scope::single(&schema, sub_cursor)
        .with_catalog(catalog)
        .with_outer(outer_scope.clone());

    let (exists_true, exists_false) = if negated {
        (targets.on_false, targets.on_true)
    } else {
        (targets.on_true, targets.on_false)
    };
    let (t_label, t_is_new) = crate::codegen::row::expr::ensure_label(em, exists_true);

    let seek_access = subselect.where_clause.as_ref().and_then(|where_expr| {
        let sub_binding = sub_scope.tables.first()?;
        choose_join_access(sub_binding, &conjuncts(where_expr), &outer_scope.tables)
    });

    if let Some(access) = seek_access {
        let not_found = em.new_label();
        let value_reg = compile_value(em, reg, outer_scope, access.operand())?;
        // #940: a table, or a FROM-subquery materialized.
        super::open_subquery_source(
            em,
            reg,
            subselect,
            &schema,
            &outer_scope.catalog,
            sub_cursor,
        )?;
        emit_seek(
            em,
            reg,
            &access,
            schema.database_p3(),
            sub_cursor,
            value_reg,
            not_found,
            &schema,
            false,
            |em, reg, skip| {
                if let Some(where_expr) = &subselect.where_clause {
                    compile_cond(
                        em,
                        reg,
                        &sub_scope,
                        where_expr,
                        CondTargets::null_is_false(Target::Fallthrough, Target::Jump(skip)),
                    )?;
                }
                em.goto(t_label);
                Ok(())
            },
        )?;
        em.place(not_found);
        if let Target::Jump(fl) = exists_false {
            em.goto(fl);
        }
        if t_is_new {
            em.place(t_label);
        }
        return Ok(());
    }

    // #940: a table, or a FROM-subquery materialized.
    super::open_subquery_source(
        em,
        reg,
        subselect,
        &schema,
        &outer_scope.catalog,
        sub_cursor,
    )?;
    let not_found = em.new_label();
    let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, sub_cursor, 0, 0));
    em.patch_p2(rewind_addr, not_found);
    let loop_start = em.new_label();
    em.place(loop_start);

    let skip = em.new_label();
    if let Some(where_expr) = &subselect.where_clause {
        compile_cond(
            em,
            reg,
            &sub_scope,
            where_expr,
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(skip)),
        )?;
    }
    em.goto(t_label);
    em.place(skip);
    let next_addr = em.emit(Instruction::new(Opcode::Next, sub_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    em.place(not_found);

    if let Target::Jump(fl) = exists_false {
        em.goto(fl);
    }
    if t_is_new {
        em.place(t_label);
    }
    Ok(())
}

/// Compiles `expr IN (SELECT ...)`/`expr NOT IN (SELECT ...)` (#238):
/// materializes the subquery's single result column into a fresh
/// ephemeral index (the same `OpenEphemeral`/`IdxInsert`/`Found`
/// machinery `DISTINCT` uses), then tests `expr`'s value for membership.
/// Three-valued as in sqlite3 (db-core#1104): false for an empty result
/// even when `expr` is NULL, else unknown for a NULL `expr` or for a miss
/// against a result that holds a NULL.
///
/// A strict N=1 case of [`compile_in_subquery_multi`] — this is a thin
/// wrapper over it with a one-element LHS tuple.
///
/// #306: if this subquery was hoisted (materialized once, before the
/// enclosing scan's `Rewind`, because it's uncorrelated — see
/// `correlation::hoist_uncorrelated_where_subqueries`), its ephemeral
/// index is already built; reuse the cached cursor instead of
/// delegating to `compile_in_subquery_multi`'s normal per-occurrence
/// materialization.
pub(crate) fn compile_in_subquery(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    lhs: &Expr,
    subselect: &Select,
    negated: bool,
    targets: CondTargets,
) -> Result<(), CodegenError> {
    let subselect = &*crate::codegen::row::subquery::expand_with_clause(subselect)?;
    let Some(HoistedSubquery::In(set)) = outer_scope.hoisted.get(&select_id(subselect)).copied()
    else {
        return compile_in_subquery_multi(
            em,
            reg,
            outer_scope,
            std::slice::from_ref(lhs),
            subselect,
            negated,
            targets,
        );
    };

    emit_hoisted_in_probe(em, reg, outer_scope, lhs, set, negated, targets)
}

/// Tests `lhs` for membership in the already-materialized ephemeral set
/// `eph_cursor` and routes to `targets`: what a hoisted `IN (SELECT ...)`
/// and a hoisted `IN (<integer literals>)` (#915) both do per row.
pub(crate) fn emit_hoisted_in_probe(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    lhs: &Expr,
    set: HoistedSet,
    negated: bool,
    targets: CondTargets,
) -> Result<(), CodegenError> {
    let HoistedSet {
        eph_cursor,
        nonempty,
        comparison,
    } = set;
    let l = compile_value(em, reg, outer_scope, lhs)?;
    let l = with_affinity(em, reg, l, comparison.affinity);
    let key = P4::SeekKey(vec![comparison.collation]);

    let (true_label, true_is_new) = crate::codegen::row::expr::ensure_label(em, targets.on_true);
    let (false_label, false_is_new) = crate::codegen::row::expr::ensure_label(em, targets.on_false);
    let (found_label, notfound_label) = if negated {
        (false_label, true_label)
    } else {
        (true_label, false_label)
    };
    let null_label = match targets.on_null {
        NullTarget::True => true_label,
        NullTarget::False => false_label,
    };

    let lhs_null = em.new_label();
    let miss = em.new_label();
    let null_addr = em.emit(Instruction::new(Opcode::IsNull, l, 0, 0));
    em.patch_p2(null_addr, lhs_null);
    // db-core#527, mirroring sqlite3's own `Filter`/`FilterAdd` pair
    // ahead of its `NotFound` probe: a bloom-filter miss means `l` is
    // definitely not in the materialized subquery result, so control
    // jumps straight to the miss path, skipping the `Found` lookup.
    let filter_addr = em.emit(Instruction::with_p4(
        Opcode::Filter,
        eph_cursor,
        0,
        l,
        key.clone(),
    ));
    em.patch_p2(filter_addr, miss);
    let found_addr = em.emit(Instruction::with_p4(
        Opcode::Found,
        eph_cursor,
        0,
        l,
        key.clone(),
    ));
    em.patch_p2(found_addr, found_label);
    // db-core#1104: a miss against a set holding a NULL is unknown.
    em.place(miss);
    let null_key = reg.alloc();
    em.emit(Instruction::new(Opcode::Null, 0, null_key, 0));
    let has_null = em.emit(Instruction::with_p4(
        Opcode::Found,
        eph_cursor,
        0,
        null_key,
        key,
    ));
    em.patch_p2(has_null, null_label);
    em.goto(notfound_label);
    // A NULL `lhs` is unknown, except against an empty set.
    em.place(lhs_null);
    if let Some(nonempty) = nonempty {
        let empty = em.emit(Instruction::new(Opcode::IfNot, nonempty, 0, 0));
        em.patch_p2(empty, notfound_label);
    }
    em.goto(null_label);

    if false_is_new {
        em.place(false_label);
    }
    if true_is_new {
        em.place(true_label);
    }
    Ok(())
}

/// Materializes the literal members of `x IN (<literals>)` into a fresh
/// ephemeral membership index, returning the cursor (#915): the set is
/// built once before the scan and probed with `Found` per row, instead of
/// one comparison per member per row.
pub(super) fn materialize_in_literal_set(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    list: &[Expr],
) -> Result<i32, CodegenError> {
    let eph_cursor = reg.alloc_cursor();
    em.emit(Instruction::new(Opcode::OpenEphemeral, eph_cursor, 0, 0));
    for item in list {
        let v = compile_value(em, reg, outer_scope, item)?;
        em.emit(Instruction::with_p4(
            Opcode::FilterAdd,
            eph_cursor,
            0,
            v,
            P4::Int(1),
        ));
        em.emit(Instruction::with_p4(
            Opcode::IdxInsert,
            eph_cursor,
            v,
            0,
            P4::Int(1),
        ));
    }
    Ok(eph_cursor)
}

/// Materializes a single-column `IN`-subquery's result column into a
/// fresh ephemeral membership index, returning the cursor. Used by
/// `correlation::try_hoist_conjunct` to materialize a hoisted,
/// uncorrelated `IN`-subquery exactly once, before the enclosing scan's
/// `Rewind` (#306), instead of [`compile_in_subquery_multi`]'s normal
/// per-occurrence materialization.
pub(super) fn materialize_in_subquery_index(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    lhs: &Expr,
    subselect: &Select,
) -> Result<(i32, i32, Comparison), CodegenError> {
    let subselect = &*crate::codegen::row::subquery::expand_with_clause(subselect)?;
    let comparison = *in_comparisons(outer_scope, std::slice::from_ref(lhs), subselect)?
        .first()
        .ok_or_else(|| CodegenError::Internal {
            reason: "IN (SELECT ...) has no left-hand value".to_string(),
        })?;
    let nonempty = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, nonempty, 0));
    if needs_materializing(subselect) {
        let eph_cursor =
            materialize_compound_in_set(em, reg, outer_scope, subselect, comparison, nonempty)?;
        return Ok((eph_cursor, nonempty, comparison));
    }
    let catalog = outer_scope.catalog.clone();
    let resolved = resolve_subquery_schema(subselect, &catalog)?;
    let Some(schema) = resolved else {
        return Err(CodegenError::Unsupported {
            reason: "IN (SELECT ...) requires a FROM clause".to_string(),
        });
    };
    let col_expr = single_result_expr(subselect)?;
    let sub_cursor = reg.alloc_cursor();
    let sub_scope = Scope::single(&schema, sub_cursor)
        .with_catalog(catalog)
        .with_outer(outer_scope.clone());

    let eph_cursor = reg.alloc_cursor();
    em.emit(Instruction::new(Opcode::OpenEphemeral, eph_cursor, 0, 0));

    // #940: a table, or a FROM-subquery materialized.
    super::open_subquery_source(
        em,
        reg,
        subselect,
        &schema,
        &outer_scope.catalog,
        sub_cursor,
    )?;
    let scan_end = em.new_label();
    let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, sub_cursor, 0, 0));
    em.patch_p2(rewind_addr, scan_end);
    let loop_start = em.new_label();
    em.place(loop_start);

    let skip = em.new_label();
    if let Some(where_expr) = &subselect.where_clause {
        compile_cond(
            em,
            reg,
            &sub_scope,
            where_expr,
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(skip)),
        )?;
    }
    let v = compile_value(em, reg, &sub_scope, col_expr)?;
    em.emit(Instruction::new(Opcode::Integer, 1, nonempty, 0));
    emit_set_insert(em, reg, eph_cursor, v, comparison);
    em.place(skip);
    let next_addr = em.emit(Instruction::new(Opcode::Next, sub_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    em.place(scan_end);
    Ok((eph_cursor, nonempty, comparison))
}

/// Compiles `(a, b, ...) IN (SELECT ...)`/`... NOT IN (SELECT ...)`
/// (#251), and every `IN (SELECT ...)` that was not hoisted: the
/// subquery's rows are compared one by one with the left-hand values,
/// stopping at the first match.
///
/// Three-valued as in sqlite3 (db-core#1104): true if a row is equal in
/// every column, else unknown if some row differs from the left-hand
/// values only where either side is NULL, else false (so an empty result
/// is false even for NULL values). Requires the LHS tuple and the
/// projection to compile into contiguous register ranges
/// (`compile_contiguous`) and to have matching arity.
pub(crate) fn compile_in_subquery_multi(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    lhs_exprs: &[Expr],
    subselect: &Select,
    negated: bool,
    targets: CondTargets,
) -> Result<(), CodegenError> {
    let subselect = &*crate::codegen::row::subquery::expand_with_clause(subselect)?;
    let lhs = |em: &mut Emitter, reg: &mut RegAlloc| {
        compile_contiguous(
            em,
            reg,
            outer_scope,
            lhs_exprs.iter(),
            "multi-column IN's left-hand tuple",
        )
    };

    let (true_label, true_is_new) = crate::codegen::row::expr::ensure_label(em, targets.on_true);
    let (false_label, false_is_new) = crate::codegen::row::expr::ensure_label(em, targets.on_false);
    let (found_label, notfound_label) = if negated {
        (false_label, true_label)
    } else {
        (true_label, false_label)
    };
    let null_label = match targets.on_null {
        NullTarget::True => true_label,
        NullTarget::False => false_label,
    };
    let comparisons = in_comparisons(outer_scope, lhs_exprs, subselect)?;
    let unknown = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, unknown, 0));
    let scan_end = em.new_label();
    let loop_start = em.new_label();
    let next_row = em.new_label();
    let exits = RowExits {
        unknown,
        found_label,
        next_row,
    };

    let sub_cursor = if !needs_materializing(subselect) {
        let catalog = outer_scope.catalog.clone();
        let resolved = resolve_subquery_schema(subselect, &catalog)?;
        let Some(schema) = resolved else {
            return Err(CodegenError::Unsupported {
                reason: "IN (SELECT ...) requires a FROM clause".to_string(),
            });
        };
        let col_exprs = multi_result_exprs(subselect)?;
        if col_exprs.len() != lhs_exprs.len() {
            return Err(CodegenError::Unsupported {
                reason: format!(
                "multi-column IN: left-hand tuple has {} column(s) but the subquery projects {}",
                lhs_exprs.len(),
                col_exprs.len()
            ),
            });
        }
        let sub_cursor = reg.alloc_cursor();
        let sub_scope = Scope::single(&schema, sub_cursor)
            .with_catalog(catalog)
            .with_outer(outer_scope.clone());
        let (l_first, _) = lhs(em, reg)?;

        // #940: a table, or a FROM-subquery materialized.
        super::open_subquery_source(
            em,
            reg,
            subselect,
            &schema,
            &outer_scope.catalog,
            sub_cursor,
        )?;
        let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, sub_cursor, 0, 0));
        em.patch_p2(rewind_addr, scan_end);
        em.place(loop_start);
        if let Some(where_expr) = &subselect.where_clause {
            compile_cond(
                em,
                reg,
                &sub_scope,
                where_expr,
                CondTargets::null_is_false(Target::Fallthrough, Target::Jump(next_row)),
            )?;
        }
        let (v_first, _) = compile_contiguous(
            em,
            reg,
            &sub_scope,
            col_exprs.iter().copied(),
            "multi-column IN's subquery projection",
        )?;
        emit_row_match(em, reg, l_first, v_first, &comparisons, exits);
        sub_cursor
    } else {
        let (l_first, l_count) = lhs(em, reg)?;
        let rows = materialize_compound_expression(
            em,
            reg,
            outer_scope,
            subselect,
            Some(lhs_exprs.len()),
        )?;
        let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, rows, 0, 0));
        em.patch_p2(rewind_addr, scan_end);
        em.place(loop_start);
        let v_first = reg.peek();
        for column in 0..l_count {
            let value = reg.alloc();
            em.emit(Instruction::new(Opcode::Column, rows, column, value));
        }
        emit_row_match(em, reg, l_first, v_first, &comparisons, exits);
        rows
    };

    em.place(next_row);
    let next_addr = em.emit(Instruction::new(Opcode::Next, sub_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    em.place(scan_end);
    let definite = em.emit(Instruction::new(Opcode::IfNot, unknown, 0, 0));
    em.patch_p2(definite, notfound_label);
    em.goto(null_label);

    if false_is_new {
        em.place(false_label);
    }
    if true_is_new {
        em.place(true_label);
    }
    Ok(())
}

/// Where [`emit_row_match`] reports a row's outcome.
#[derive(Clone, Copy)]
struct RowExits {
    unknown: i32,
    found_label: Label,
    next_row: Label,
}

/// Compares one subquery row (`count` registers from `v_first`) with the
/// left-hand values from `l_first`: jumps to `exits.found_label` if every column
/// is equal, sets `unknown` and falls through if only NULLs keep it from
/// being decided, and jumps to `next_row` on a definite difference.
fn emit_row_match(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    l_first: i32,
    v_first: i32,
    comparisons: &[Comparison],
    exits: RowExits,
) {
    let row_null = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, row_null, 0));
    for (i, comparison) in (0..).zip(comparisons) {
        let l = l_first.saturating_add(i);
        let v = v_first.saturating_add(i);
        let null = em.new_label();
        let next_column = em.new_label();
        for r in [l, v] {
            let addr = em.emit(Instruction::new(Opcode::IsNull, r, 0, 0));
            em.patch_p2(addr, null);
        }
        let p4 = p4_coll_seq(comparison.collation, comparison.affinity);
        let equal = em.emit(Instruction::with_p4(Opcode::Eq, l, 0, v, p4));
        em.patch_p2(equal, next_column);
        em.goto(exits.next_row);
        em.place(null);
        em.emit(Instruction::new(Opcode::Integer, 1, row_null, 0));
        em.place(next_column);
    }
    let matched = em.emit(Instruction::new(Opcode::IfNot, row_null, 0, 0));
    em.patch_p2(matched, exits.found_label);
    em.emit(Instruction::new(Opcode::Integer, 1, exits.unknown, 0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::row::select::compile_select_with_catalog;
    use crate::codegen::row::{IndexSchema, IndexedColumn, TableSchema};
    use crate::parser::row::{parse_select, ParseOutcome};
    use crate::value::Collation;

    fn table(name: &str, root_page: u32, columns: &[&str], sql: &str) -> TableSchema {
        TableSchema {
            name: name.to_string(),
            database: 0,
            root_page,
            columns: columns.iter().map(|c| c.to_string()).collect(),
            without_rowid: false,
            strict: false,
            column_types: vec![String::new(); columns.len()],
            column_collations: vec![],
            is_virtual: false,
            sql: sql.to_string(),
            indexes: vec![],
            partial_indexes: Vec::new(),
            rowid_alias: None,
        }
        .with_computed_rowid_alias()
    }

    fn select(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(s) => *s,
            other => panic!("failed to parse {sql:?}: {other:?}"),
        }
    }

    fn t() -> TableSchema {
        table("t", 2, &["x"], "CREATE TABLE t(x)")
    }

    fn s_rowid() -> TableSchema {
        table(
            "s",
            3,
            &["id", "v"],
            "CREATE TABLE s(id INTEGER PRIMARY KEY, v)",
        )
    }

    fn s2_unique() -> TableSchema {
        let mut s2 = table("s2", 4, &["k", "v"], "CREATE TABLE s2(k, v)");
        s2.indexes.push(IndexSchema {
            name: "idx_k".to_string(),
            unique: true,
            columns: vec![IndexedColumn {
                name: "k".to_string(),
                desc: false,
                collation: Collation::Binary,
            }],
            root_page: 5,
        });
        s2
    }

    fn compile(
        sql: &str,
        catalog: &[TableSchema],
    ) -> Result<crate::vm::row::Program, CodegenError> {
        let sel = select(sql);
        compile_select_with_catalog(&sel, &t(), catalog)
    }

    fn opcodes(program: &crate::vm::row::Program) -> Vec<Opcode> {
        program.instructions.iter().map(|i| i.opcode).collect()
    }

    #[test]
    fn scalar_subquery_plain_scan_with_where() {
        let catalog = [t(), s_rowid()];
        let program = compile("SELECT (SELECT v FROM s WHERE v > 0) FROM t", &catalog).unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::Rewind));
        assert!(ops.contains(&Opcode::Next));
    }

    #[test]
    fn scalar_subquery_correlated_rowid_seek() {
        let catalog = [t(), s_rowid()];
        let program =
            compile("SELECT (SELECT v FROM s WHERE s.id = t.x) FROM t", &catalog).unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::SeekRowid));
    }

    #[test]
    fn scalar_subquery_correlated_unique_index_seek() {
        let catalog = [t(), s2_unique()];
        let program = compile(
            "SELECT (SELECT v FROM s2 WHERE s2.k = t.x) FROM t",
            &catalog,
        )
        .unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::SeekIndexGE));
        assert!(ops.contains(&Opcode::IdxRowid));
        assert!(ops.contains(&Opcode::SeekRowid));
    }

    #[test]
    fn scalar_subquery_with_aggregate() {
        let catalog = [t(), s_rowid()];
        let program = compile("SELECT (SELECT max(v) FROM s) FROM t", &catalog).unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::AggStep));
        assert!(ops.contains(&Opcode::AggFinal));
    }

    fn s_indexed_v() -> TableSchema {
        let mut s = s_rowid();
        s.indexes.push(IndexSchema {
            name: "idx_v".to_string(),
            unique: false,
            columns: vec![IndexedColumn {
                name: "v".to_string(),
                desc: false,
                collation: Collation::Binary,
            }],
            root_page: 6,
        });
        s
    }

    #[test]
    fn scalar_subquery_with_aggregate_index_only_sum() {
        let catalog = [t(), s_indexed_v()];
        let program = compile("SELECT (SELECT sum(v) FROM s) FROM t", &catalog).unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::IdxRewind));
        assert!(ops.contains(&Opcode::IdxNext));
    }

    #[test]
    fn scalar_subquery_with_aggregate_index_only_avg() {
        let catalog = [t(), s_indexed_v()];
        let program = compile("SELECT (SELECT avg(v) FROM s) FROM t", &catalog).unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::IdxRewind));
        assert!(ops.contains(&Opcode::IdxNext));
    }

    #[test]
    fn scalar_subquery_with_aggregate_index_only_count_star() {
        let catalog = [t(), s_rowid()];
        let program = compile("SELECT (SELECT count(*) FROM s) FROM t", &catalog).unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::Count));
    }

    #[test]
    fn scalar_subquery_from_less_computed_expression() {
        let catalog = [t()];
        let program = compile("SELECT (SELECT 1 + 1)", &catalog).unwrap();
        assert!(opcodes(&program).contains(&Opcode::Copy));
    }

    #[test]
    fn scalar_subquery_star_projection_is_unsupported() {
        let catalog = [t(), s_rowid()];
        let err = compile("SELECT (SELECT * FROM s) FROM t", &catalog).unwrap_err();
        match err {
            CodegenError::Unsupported { reason } => {
                assert!(reason.contains("exactly one expression column"));
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[test]
    fn exists_plain_scan() {
        let catalog = [t(), s_rowid()];
        let program = compile("SELECT x FROM t WHERE EXISTS (SELECT 1 FROM s)", &catalog).unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::Rewind));
    }

    #[test]
    fn not_exists_plain_scan_with_where() {
        let catalog = [t(), s_rowid()];
        let program = compile(
            "SELECT x FROM t WHERE NOT EXISTS (SELECT 1 FROM s WHERE v > 0)",
            &catalog,
        )
        .unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::Rewind));
        assert!(ops.contains(&Opcode::Next));
    }

    #[test]
    fn exists_correlated_rowid_seek() {
        let catalog = [t(), s_rowid()];
        let program = compile(
            "SELECT x FROM t WHERE EXISTS (SELECT 1 FROM s WHERE s.id = t.x)",
            &catalog,
        )
        .unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::SeekRowid));
    }

    #[test]
    fn not_exists_correlated_unique_index_seek() {
        let catalog = [t(), s2_unique()];
        let program = compile(
            "SELECT x FROM t WHERE NOT EXISTS (SELECT 1 FROM s2 WHERE s2.k = t.x)",
            &catalog,
        )
        .unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::SeekIndexGE));
    }

    #[test]
    fn exists_from_less_compiles() {
        let catalog = [t()];
        compile("SELECT x FROM t WHERE EXISTS (SELECT 1)", &catalog).unwrap();
    }

    #[test]
    fn in_subquery_hoisted_uncorrelated() {
        let catalog = [t(), s_rowid()];
        let program = compile("SELECT x FROM t WHERE x IN (SELECT v FROM s)", &catalog).unwrap();
        let ops = opcodes(&program);
        assert!(ops.contains(&Opcode::Found));
        assert!(ops.contains(&Opcode::OpenEphemeral));
    }

    #[test]
    fn in_subquery_not_hoisted_when_not_a_bare_conjunct() {
        let catalog = [t(), s_rowid()];
        let program = compile(
            "SELECT x FROM t WHERE (x IN (SELECT v FROM s)) OR (x IS NULL)",
            &catalog,
        )
        .unwrap();
        let ops = opcodes(&program);
        // db-core#1104: compared row by row, no set is built.
        assert!(ops.contains(&Opcode::Eq));
        assert!(ops.contains(&Opcode::Rewind));
        assert!(!ops.contains(&Opcode::IdxInsert));
    }

    #[test]
    fn multi_column_in_subquery() {
        let catalog = [t(), s_rowid()];
        let program = compile(
            "SELECT x FROM t WHERE (x, x) IN (SELECT id, v FROM s)",
            &catalog,
        )
        .unwrap();
        let ops = opcodes(&program);
        assert_eq!(ops.iter().filter(|op| **op == Opcode::Eq).count(), 2);
        assert!(!ops.contains(&Opcode::IdxInsert));
    }

    #[test]
    fn multi_column_in_subquery_arity_mismatch_is_unsupported() {
        let catalog = [t(), s_rowid()];
        let err = compile(
            "SELECT x FROM t WHERE (x, x) IN (SELECT id FROM s)",
            &catalog,
        )
        .unwrap_err();
        match err {
            CodegenError::Unsupported { reason } => {
                assert!(reason.contains("left-hand tuple has 2 column(s)"));
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[test]
    fn multi_column_in_subquery_star() {
        let catalog = [t(), s_rowid()];
        compile(
            "SELECT x FROM t WHERE (x, x) IN (SELECT * FROM s)",
            &catalog,
        )
        .unwrap();
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::{compile_select_with_catalog, CodegenError, TableSchema};
    use crate::parser::ast::Select;
    use crate::parser::row::{parse_select, ParseOutcome};
    use crate::vm::row::Program;

    fn table(name: &str, root_page: u32, columns: &[&str]) -> TableSchema {
        TableSchema {
            name: name.to_string(),
            root_page,
            columns: columns.iter().map(|c| (*c).to_string()).collect(),
            column_types: columns.iter().map(|_| "INTEGER".to_string()).collect(),
            sql: format!("CREATE TABLE {name} ({})", columns.join(", ")),
            ..Default::default()
        }
    }

    fn sel(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(select) => *select,
            other => panic!("{sql:?} must parse, got {other:?}"),
        }
    }

    /// `t(a, b)` at root 2, `u(b)` at root 3.
    fn t_and_u() -> Vec<TableSchema> {
        vec![table("t", 2, &["a", "b"]), table("u", 3, &["b"])]
    }

    fn compile_tu(sql: &str) -> Result<Program, CodegenError> {
        let catalog = t_and_u();
        compile_select_with_catalog(&sel(sql), &catalog[0], &catalog)
    }

    // scalar_91: `!subselect.order_by.is_empty() || subselect.limit.is_some()`
    #[test]
    fn mcdc__codegen_row_subquery_scalar_compile_scalar_subquery_51d6274a__v1_plain_scalar_subquery_compiles(
    ) {
        let result = compile_tu("SELECT a FROM t WHERE a = (SELECT b FROM u)");
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn mcdc__codegen_row_subquery_scalar_compile_scalar_subquery_51d6274a__v2_order_by_in_scalar_subquery_is_materialized(
    ) {
        let result = compile_tu("SELECT a FROM t WHERE a = (SELECT b FROM u ORDER BY b)");
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn mcdc__codegen_row_subquery_scalar_compile_scalar_subquery_51d6274a__v3_limit_in_scalar_subquery_is_materialized(
    ) {
        let result = compile_tu("SELECT a FROM t WHERE a = (SELECT b FROM u LIMIT 1)");
        assert!(result.is_ok(), "{result:?}");
    }
}
