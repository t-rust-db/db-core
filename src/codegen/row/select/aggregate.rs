// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
mod accum;
mod join;

use super::limit_scan::{compile_limit_setup, LimitState};
use super::order_by::{order_by_target_for_expr, OrderByPlan, OrderByTarget};
use super::range_scan::try_compile_range_row_seek;
use super::*;
use crate::codegen::row::index_maintenance::{valid_index_root_page, valid_table_root_page};
use crate::codegen::row::planner::Stats;
use crate::codegen::row::{emit_group_boundary_check, key_index, record_width};
use std::rc::Rc;

pub(super) use accum::{
    collect_aggregates, emit_agg_step, find_aggregates, flush_group, map_subexprs,
    read_pseudo_column, read_row_columns_into, AggSlot, BareRow,
};
pub(crate) use accum::{columns_have_aggregate, select_has_aggregate};
pub(crate) use join::compile_joined_grouped_scan;

/// The index-only `count(*)` plan [`try_compile_index_only_count`]
/// takes for `select`, if any: the eligibility half of that fast path,
/// factored out (like [`group_by_index_ordering`]) so
/// [`super::eqp::explain_query_plan`] reports exactly the access path
/// that gets compiled (#282) instead of re-deriving it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexOnlyCount {
    /// `SELECT count(*) FROM t`: `Opcode::Count` over the table b-tree.
    TableCount,
    /// `SELECT count(*) FROM t WHERE indexed_col = <literal/param>`:
    /// `SeekIndexEq` on `schema.indexes[index_position]`.
    IndexProbe { index_position: usize },
}

/// Whether [`try_compile_index_only_count`] fires for `select`, and
/// which shape it emits — see [`IndexOnlyCount`].
pub(super) fn find_index_only_count(
    select: &Select,
    schema: &TableSchema,
) -> Option<IndexOnlyCount> {
    if select.having.is_some() || select.limit.is_some() || !select.order_by.is_empty() {
        return None;
    }
    // Only a catalog table has a b-tree for `Count`/an index to probe: a
    // FROM-subquery is materialized into an ephemeral table (#257), and
    // counting its synthetic root page 0 failed `SELECT count(*) FROM
    // (SELECT ...)` with "invalid root page (0)" (#887).
    let from_table = select.from.as_ref().map(|from| &from.first.kind);
    if !matches!(from_table, Some(crate::parser::ast::TableRefKind::Name(_))) {
        return None;
    }
    let [ResultColumn::Expr { expr, .. }] = select.columns.as_slice() else {
        return None;
    };
    let ExprKind::FunctionCall {
        name,
        args,
        distinct,
        tail: None,
    } = &expr.kind
    else {
        return None;
    };
    if *distinct || !name.eq_ignore_ascii_case("count") || !matches!(args, FunctionArgs::Star) {
        return None;
    }
    let Some(where_expr) = &select.where_clause else {
        return Some(IndexOnlyCount::TableCount);
    };
    let (where_col_name, operand) = index_only_count_probe(where_expr)?;
    // Uniqueness is no longer required (#450): a non-`UNIQUE`
    // index's leading-column match may have duplicate-key
    // siblings, walked via `IdxNext` + a leading-column
    // recheck instead of assuming a single hit means count 1.
    let index_position = schema.indexes.iter().position(|idx| {
        super::range_scan::equality_seeks(schema, idx, 0, operand)
            && idx
                .columns
                .first()
                .is_some_and(|c| c.name.eq_ignore_ascii_case(where_col_name))
    })?;
    Some(IndexOnlyCount::IndexProbe { index_position })
}

/// `(column, operand)` of a `count(*)` fast-path `WHERE` clause: a single
/// top-level equality between a bare column and an integer literal or
/// bind parameter, either way round.
fn index_only_count_probe(where_expr: &Expr) -> Option<(&str, &Expr)> {
    let (lhs, rhs) = super::limit_scan::top_level_equality_operands(where_expr)?;
    fn where_col(expr: &Expr) -> Option<&str> {
        match &expr.kind {
            ExprKind::Column { name, .. } => Some(name.as_str()),
            _ => None,
        }
    }
    let (where_col_name, operand) = match (where_col(lhs), where_col(rhs)) {
        (Some(name), _) => (name, rhs),
        (_, Some(name)) => (name, lhs),
        _ => return None,
    };
    let is_supported_operand = matches!(
        &operand.kind,
        ExprKind::Literal(Literal::Integer(_))
            | ExprKind::Param(ParamKind::Anonymous | ParamKind::Numbered(_))
    );
    is_supported_operand.then_some((where_col_name, operand))
}

/// Emits a fast `COUNT(*)` (#444, #543): either a bare `SELECT
/// count(*) FROM t` (no `WHERE`), counted by `Opcode::Count` — summing
/// leaf-page cell counts of the table's own b-tree without opening a
/// cursor or decoding any row (#543; works even without an index) — or
/// `SELECT count(*) FROM t WHERE indexed_col = <literal/param>` against
/// a `UNIQUE` index's leading column (`SeekIndexEq`, a single-entry
/// probe — the count is trivially 0 or 1). Either way, the table cursor
/// is never opened at all.
///
/// Returns `Ok(true)` when this fast path was taken (result row already
/// emitted via `sink`); `Ok(false)` leaves `em`/`reg` untouched.
/// Deliberately narrow: `GROUP BY`/`HAVING`/`DISTINCT`/`ORDER BY`/
/// `LIMIT` all fall back to [`compile_grouped_scan`], as does any
/// non-equality or multi-column `WHERE`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_compile_index_only_count<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    catalog: &[TableSchema],
    sink: &mut F,
) -> Result<bool, CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let Some(plan) = find_index_only_count(select, schema) else {
        return Ok(false);
    };
    let index_cursor = cursors.sort;
    let count_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, count_reg, 0));

    match (plan, &select.where_clause) {
        (IndexOnlyCount::TableCount, _) => {
            let root_page = valid_table_root_page(schema)?;
            em.emit(Instruction::new(
                Opcode::Count,
                root_page,
                count_reg,
                schema.database_p3(),
            ));
        }
        (IndexOnlyCount::IndexProbe { index_position }, Some(where_expr)) => {
            let (Some(index), Some((_, operand))) = (
                schema.indexes.get(index_position),
                index_only_count_probe(where_expr),
            ) else {
                return Err(CodegenError::Internal {
                    reason: "find_index_only_count matched a probe its WHERE clause lacks"
                        .to_string(),
                });
            };
            let root_page = valid_index_root_page(index)?;
            let mut open_instr = Instruction::new(
                Opcode::OpenRead,
                index_cursor,
                root_page,
                schema.database_p3(),
            );
            open_instr.p5 = 1;
            if let Some(key) = crate::codegen::row::index_maintenance::index_sort_key(index) {
                open_instr.p4 = P4::SortKey(key);
            }
            em.emit(open_instr);

            let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
            let value_reg = compile_value(em, reg, &scope, operand)?;
            let leading_collation = index
                .columns
                .first()
                .map_or(Collation::Binary, |c| c.collation);
            let miss_label = em.new_label();
            let seek_addr = em.emit(Instruction::with_p4(
                Opcode::SeekIndexEq,
                index_cursor,
                0,
                value_reg,
                P4::SeekKey(vec![leading_collation]),
            ));
            em.patch_p2(seek_addr, miss_label);

            let loop_start = em.new_label();
            em.place(loop_start);
            let one_reg = reg.alloc();
            em.emit(Instruction::new(Opcode::Integer, 1, one_reg, 0));
            em.emit(Instruction::new(Opcode::Add, one_reg, count_reg, count_reg));

            // A `UNIQUE` index's single match falls straight through
            // here on the very first `IdxNext` (nothing shares its
            // key); a non-`UNIQUE` index's duplicate-key siblings loop
            // back to `loop_start`, incrementing once per match.
            let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
            let recheck = em.new_label();
            em.patch_p2(next_addr, recheck);
            let exhausted = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
            em.patch_p2(exhausted, miss_label);

            em.place(recheck);
            let leading = reg.alloc();
            em.emit(Instruction::new(Opcode::Column, index_cursor, 0, leading));
            // The leading index column's declared `COLLATE` (#500),
            // matching `SeekIndexEq`'s own probe comparison just above.
            let eq_addr = em.emit(Instruction::with_p4(
                Opcode::Eq,
                leading,
                0,
                value_reg,
                p4_coll_seq(leading_collation, Affinity::Blob),
            ));
            em.patch_p2(eq_addr, loop_start);

            em.place(miss_label);
        }
        (IndexOnlyCount::IndexProbe { .. }, None) => {
            return Err(CodegenError::Internal {
                reason: "find_index_only_count probed an index without a WHERE clause".to_string(),
            });
        }
    }

    sink(em, reg, count_reg, 1)?;
    Ok(true)
}

/// Emits an index-only `SUM(col)`/`AVG(col)` (#544): when `col` is the
/// leading column of some index on `schema` and there's no `WHERE`
/// clause restricting which rows are summed, walks that index's
/// b-tree end to end (`IdxRewind`/`IdxNext`), reading each entry's
/// leading column straight off the index cursor and folding it into
/// the ordinary `AggStep` accumulator (`crate::vm::row::aggregate`) —
/// the table cursor is never opened at all.
///
/// Returns `Ok(true)` when this fast path was taken (result row
/// already emitted via `sink`); `Ok(false)` leaves `em`/`reg`
/// untouched. Deliberately narrow: any `WHERE`/`GROUP BY`/`HAVING`/
/// `DISTINCT`/`ORDER BY`/`LIMIT`, a non-bare-column argument, or a
/// table with no matching index all fall back to
/// [`compile_grouped_scan`].
/// The index [`try_compile_index_only_sum`] walks for `select`
/// (position in `schema.indexes`), if that fast path applies -- the
/// eligibility half, shared with [`super::eqp::explain_query_plan`]
/// (#282) so the report can never drift from the compiled program.
pub(super) fn find_index_only_sum(select: &Select, schema: &TableSchema) -> Option<usize> {
    // Any WHERE/GROUP BY/ORDER BY rules the covering-index fast path out.
    if select.where_clause.is_some()
        || select.having.is_some()
        || select.limit.is_some()
        || !select.order_by.is_empty()
        || !select.group_by.is_empty()
    {
        return None;
    }
    let (name, col_name) = index_only_sum_call(select)?;
    // Only SUM/AVG (non-DISTINCT) have a covering-index shortcut here.
    if !(name.eq_ignore_ascii_case("sum") || name.eq_ignore_ascii_case("avg")) {
        return None;
    }
    schema.indexes.iter().position(|idx| {
        !idx.is_reordered()
            && idx
                .columns
                .first()
                .is_some_and(|c| c.name.eq_ignore_ascii_case(col_name))
    })
}

/// `(function name, bare column argument)` when `select`'s single result
/// column is a non-`DISTINCT` one-argument aggregate call over a column.
fn index_only_sum_call(select: &Select) -> Option<(&str, &str)> {
    let [ResultColumn::Expr { expr, .. }] = select.columns.as_slice() else {
        return None;
    };
    let ExprKind::FunctionCall {
        name,
        args,
        distinct: false,
        tail: None,
    } = &expr.kind
    else {
        return None;
    };
    let FunctionArgs::List(list) = args else {
        return None;
    };
    let [arg] = list.as_slice() else {
        return None;
    };
    let ExprKind::Column { name: col_name, .. } = &arg.kind else {
        return None;
    };
    Some((name.as_str(), col_name.as_str()))
}

pub(crate) fn try_compile_index_only_sum<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &TableSchema,
    cursors: ScanCursors,
    sink: &mut F,
) -> Result<bool, CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let Some(index_position) = find_index_only_sum(select, schema) else {
        return Ok(false);
    };
    let (Some(index), Some((name, _))) = (
        schema.indexes.get(index_position),
        index_only_sum_call(select),
    ) else {
        return Err(CodegenError::Internal {
            reason: "find_index_only_sum matched an index the schema lacks".to_string(),
        });
    };

    let index_cursor = cursors.sort;
    let root_page = valid_index_root_page(index)?;
    let mut open_instr = Instruction::new(
        Opcode::OpenRead,
        index_cursor,
        root_page,
        schema.database_p3(),
    );
    open_instr.p5 = 1;
    em.emit(open_instr);

    let agg_name = name.to_ascii_lowercase();
    let leading_collation = index
        .columns
        .first()
        .map_or(Collation::Binary, |c| c.collation);

    let done_label = em.new_label();
    let rewind_addr = em.emit(Instruction::new(Opcode::IdxRewind, index_cursor, 0, 0));
    em.patch_p2(rewind_addr, done_label);
    let loop_start = em.new_label();
    em.place(loop_start);

    let value_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Column, index_cursor, 0, value_reg));
    em.emit(Instruction::with_p4(
        Opcode::AggStep,
        0,
        value_reg,
        0,
        P4::AggFunc {
            name: agg_name.clone(),
            arity: 1,
            collation: leading_collation,
        },
    ));

    let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    em.place(done_label);

    let final_reg = reg.alloc();
    em.emit(Instruction::with_p4(
        Opcode::AggFinal,
        0,
        0,
        final_reg,
        P4::Str(format!("{agg_name}(1)")),
    ));

    sink(em, reg, final_reg, 1)?;
    Ok(true)
}

/// Emits a `Sorter`-free implicit-whole-table-group aggregate (#633):
/// when there's no `GROUP BY` key at all (#287's implicit whole-table
/// group) and no aggregate call uses `DISTINCT`, every WHERE-matching
/// row belongs to the same single group, so there is nothing to sort
/// by — a single linear `Rewind`/`Next` scan calling `AggStep` inline
/// produces the identical result [`compile_grouped_scan`]'s
/// buffer-then-flush machinery does, without ever opening a `Sorter`
/// (no `MakeRecord`/`SorterInsert`/`SorterSort`/`SorterData` round
/// trip per row).
///
/// Reuses [`flush_group`]/[`AggSlot`]/`compile_limit_setup` so
/// `HAVING`, `LIMIT`/`OFFSET`, and #287's "a zero-row table still
/// flushes one row" behavior (`count(*) = 0`, other aggregates `NULL`)
/// all come from the same code the `Sorter`-backed path uses.
///
/// Returns `Ok(true)` when this fast path was taken (result row
/// already emitted via `sink`); `Ok(false)` leaves `em`/`reg`
/// untouched — a `DISTINCT` aggregate falls back to
/// [`compile_grouped_scan`]. Only called from the implicit-group
/// (`select.group_by.is_empty()`) branch; an explicit `GROUP BY`
/// always has `compile_grouped_scan`'s sort-then-group semantics.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_direct_agg_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    stats: &Stats,
    sink: &mut F,
) -> Result<bool, CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let aggs = collect_aggregates(select)?;
    if aggs.iter().any(|(_, _, _, distinct)| *distinct) {
        return Ok(false);
    }
    // #1117: taken before anything below can compile a nested aggregate.
    let union = reg.streamed_union.take();

    let table_scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    // #915: `rowid IN (...)` seeks each member below, so its list is
    // never built as a set.
    let rowid_seeks = select
        .where_clause
        .as_ref()
        .filter(|_| union.is_none())
        .and_then(|where_expr| super::limit_scan::rowid_in_list_operands(schema, where_expr));
    // #322: hoist any uncorrelated WHERE-clause subquery once, up
    // front — see `compile_grouped_scan`'s identical comment.
    let hoisted = match &select.where_clause {
        Some(where_expr) if rowid_seeks.is_none() => {
            crate::codegen::row::subquery::hoist_uncorrelated_where_subqueries(
                em,
                reg,
                &table_scope,
                where_expr,
            )?
        }
        _ => std::collections::HashMap::new(),
    };
    let table_scope = table_scope.with_hoisted(std::rc::Rc::new(hoisted));

    let limit = compile_limit_setup(em, reg, &table_scope, select)?;

    let zero_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, zero_reg, 0));
    let have_group_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, have_group_reg, 0));

    let snapshot_regs: Vec<i32> = schema.columns.iter().map(|_| reg.alloc()).collect();
    // NULL-initialized up front so a zero-row (or zero-match) table's
    // tail flush reads NULL for any plain column — see
    // `compile_grouped_scan`'s identical comment.
    for &r in &snapshot_regs {
        em.emit(Instruction::new(Opcode::Null, 0, r, 0));
    }
    // #484: only the columns the select list/`HAVING` actually reads
    // get snapshotted off the first matching row (#506's analysis,
    // shared with `compile_grouped_scan`) — `count(*)` reads none, so
    // its loop body is a bare `AggStep`. The registers stay full-width
    // (NULL for a pruned column) so `flush_group`'s original-index
    // addressing is untouched.
    let needed = columns_needed_for_projection(select, schema);
    // #484: when the range seek below fires and every needed column is
    // a key column of the index it walks, the index entry alone answers
    // the query — the per-row body reads off the index cursor and the
    // `IdxRowid` + `SeekRowid` table lookup is dropped entirely
    // (sqlite3's `SEARCH ... USING COVERING INDEX` shape).
    let covering = select
        .where_clause
        .as_ref()
        .and_then(|where_expr| covering_range_index(where_expr, schema, &needed, catalog, stats));
    let identity_positions: Vec<Option<usize>> = (0..schema.columns.len()).map(Some).collect();

    let agg_slots: Vec<AggSlot> = aggs
        .into_iter()
        .map(|(call, name, arg, _distinct)| AggSlot {
            call,
            name,
            arg,
            slot: reg.alloc_agg_slot(),
            eph_cursor: None,
        })
        .collect();

    let tail_label = em.new_label();
    let bare_row = BareRow::new(reg, &agg_slots);

    // #279: accumulating a matched row is identical whether it was
    // reached via a full `Rewind`/`Next` scan or an index range seek —
    // only how a matching row is *found* differs, so both paths below
    // share this per-row body.
    //
    // `(row_scope, row_schema, row_cursor, positions)` describe where a
    // matched row's columns are read from: the live table cursor and
    // `schema` itself (identity positions), or — on the #484 covering
    // path — the index cursor and a `compact_schema` over its key
    // columns, with `positions[orig]` the key position of each table
    // column (`None` if the index lacks it, which `covering_range_index`
    // already ruled out for every needed column).
    let accumulate_row =
        |em: &mut Emitter,
         reg: &mut RegAlloc,
         row_scope: &Scope,
         row_schema: &TableSchema,
         row_cursor: i32,
         positions: &[Option<usize>]|
         -> Result<(), CodegenError> {
            // #525: this scan is the *only* pass over this table's single
            // implicit group — each `agg_slots` slot number is never
            // reused for a second group within this program, so its agg
            // context starts (and, absent a fold, stays) `None` for the
            // very first matching row. `AggStep`'s fold path
            // (`Vm::take_agg_context` returning `None`) already routes
            // through `AggState::initial`, identical to what a forced
            // `reset: true` would produce — so every row, including the
            // first, can simply fold. That removes the need for a
            // per-row "have we seen a row yet" branch just to steer
            // `AggStep`; `have_group_reg` now only gates the one-time
            // snapshot of plain (non-aggregate) columns below.
            for agg in &agg_slots {
                emit_agg_step(em, reg, row_scope, agg, false, bare_row)?;
            }

            // `count(*)`-only projections read no plain columns
            // (`needed` is empty) — skip the boundary check entirely.
            if needed.is_empty() {
                return Ok(());
            }

            let boundary_label = em.new_label();
            let after_label = em.new_label();
            if let Some(hit) = bare_row {
                let skip = em.emit(Instruction::new(Opcode::IfNot, hit.reg, 0, 0));
                em.patch_p2(skip, after_label);
            } else {
                let first_row_check =
                    em.emit(Instruction::new(Opcode::Eq, have_group_reg, 0, zero_reg));
                em.patch_p2(first_row_check, boundary_label);
                let goto_after = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
                em.patch_p2(goto_after, after_label);
            }

            em.place(boundary_label);
            em.emit(Instruction::new(Opcode::Integer, 1, have_group_reg, 0));
            // The single implicit group's "arbitrary row" for any plain
            // (non-aggregate) result/`HAVING` column is its first matching
            // row, matching `compile_grouped_scan`'s choice — snapshotted
            // straight off the live cursor (not `read_row_columns_into`,
            // which is only safe against the pass-2 pseudo cursor's
            // already-materialized record; a rowid-alias column here still
            // needs `Opcode::Rowid` against the live table cursor).
            for (idx, &r) in snapshot_regs.iter().enumerate() {
                if !needed.contains(&idx) {
                    continue;
                }
                let pos = positions.get(idx).copied().flatten().ok_or_else(|| {
                    CodegenError::Internal {
                        reason: format!(
                            "covering index walk lacks needed column {idx} of {}",
                            schema.name
                        ),
                    }
                })?;
                emit_column_read(em, row_schema, row_cursor, pos, r)?;
            }

            em.place(after_label);
            Ok(())
        };

    // #279: no `Sorter` runs on this branch, so — matching
    // `try_compile_index_ordered_group_by`'s own convention — reuse the
    // sort cursor number for the range seek's index cursor.
    let range_index_cursor = cursors.sort;
    let used_range_seek = match (
        select.where_clause.as_ref().filter(|_| union.is_none()),
        covering,
    ) {
        // #915: one `SeekRowid` per member, as the non-aggregate scan does.
        _ if rowid_seeks.is_some() => {
            for operand in rowid_seeks.iter().flatten() {
                let value_reg = compile_value(em, reg, &table_scope, operand)?;
                let not_found = em.new_label();
                let seek_addr = em.emit(Instruction::new(
                    Opcode::SeekRowid,
                    cursors.table,
                    0,
                    value_reg,
                ));
                em.patch_p2(seek_addr, not_found);
                accumulate_row(
                    em,
                    reg,
                    &table_scope,
                    schema,
                    cursors.table,
                    &identity_positions,
                )?;
                em.place(not_found);
            }
            em.goto(tail_label);
            true
        }
        (Some(where_expr), Some(key_order)) => {
            let index_schema = Rc::new(compact_schema(schema, &key_order)?);
            let index_scope = Scope::single_shared(&index_schema, range_index_cursor)
                .with_catalog(catalog)
                .with_hoisted(Rc::clone(&table_scope.hoisted));
            let positions = compact_index_map(&key_order, schema.columns.len());
            try_compile_range_row_seek(
                em,
                reg,
                where_expr,
                schema,
                &table_scope,
                range_index_cursor,
                tail_label,
                stats,
                true,
                &mut |em, reg, index_cursor, _row_skip| {
                    accumulate_row(
                        em,
                        reg,
                        &index_scope,
                        &index_schema,
                        index_cursor,
                        &positions,
                    )
                },
            )?
        }
        (Some(where_expr), None) => try_compile_range_row_seek(
            em,
            reg,
            where_expr,
            schema,
            &table_scope,
            range_index_cursor,
            tail_label,
            stats,
            false,
            &mut |em, reg, index_cursor, row_skip| {
                let rowid_reg = reg.alloc();
                em.emit(Instruction::new(
                    Opcode::IdxRowid,
                    index_cursor,
                    rowid_reg,
                    0,
                ));
                let seek_addr = em.emit(Instruction::new(
                    Opcode::SeekRowid,
                    cursors.table,
                    0,
                    rowid_reg,
                ));
                em.patch_p2(seek_addr, row_skip);
                accumulate_row(
                    em,
                    reg,
                    &table_scope,
                    schema,
                    cursors.table,
                    &identity_positions,
                )
            },
        )?,
        (None, _) => false,
    };

    if let Some(union) = &union {
        compile_union_rows(em, reg, union, catalog, cursors.table, &mut |em, reg| {
            let skip = em.new_label();
            if let Some(where_expr) = &select.where_clause {
                compile_cond(
                    em,
                    reg,
                    &table_scope,
                    where_expr,
                    CondTargets::null_is_false(Target::Fallthrough, Target::Jump(skip)),
                )?;
            }
            accumulate_row(
                em,
                reg,
                &table_scope,
                schema,
                cursors.table,
                &identity_positions,
            )?;
            em.place(skip);
            Ok(())
        })?;
    } else if !used_range_seek {
        let scan_rewind = em.emit(Instruction::new(Opcode::Rewind, cursors.table, 0, 0));
        em.patch_p2(scan_rewind, tail_label);
        let scan_loop = em.new_label();
        em.place(scan_loop);

        let scan_skip = em.new_label();
        if let Some(where_expr) = &select.where_clause {
            compile_cond(
                em,
                reg,
                &table_scope,
                where_expr,
                CondTargets::null_is_false(Target::Fallthrough, Target::Jump(scan_skip)),
            )?;
        }
        accumulate_row(
            em,
            reg,
            &table_scope,
            schema,
            cursors.table,
            &identity_positions,
        )?;

        em.place(scan_skip);
        let scan_next = em.emit(Instruction::new(Opcode::Next, cursors.table, 0, 0));
        em.patch_p2(scan_next, scan_loop);
    }

    // Tail flush: always exactly one row (#287), whether or not any
    // row ever matched — `have_group_reg`/`snapshot_regs`' NULL
    // initialization and `AggFinal`'s never-stepped-slot handling
    // produce `count(*) = 0`/other aggregates `NULL` when it didn't.
    em.place(tail_label);
    flush_group(
        em,
        reg,
        select,
        schema,
        catalog,
        &snapshot_regs,
        &agg_slots,
        limit.as_ref(),
        end_label,
        sink,
    )?;
    Ok(true)
}

/// #484: the index [`try_compile_direct_agg_scan`]'s range seek walks
/// for `where_expr`, as the ordered list of `schema` column indices
/// making up its key, when that walk is *covering* — every column in
/// `needed` (the select list/`HAVING`'s reads, per
/// [`columns_needed_for_projection`]) is one of the index's key columns.
/// The `WHERE` itself is fully consumed by the seek, so nothing else
/// ever reads the table row, and the per-entry `IdxRowid` +
/// `SeekRowid` can go. `None` when the seek doesn't fire at all
/// (`range_row_seek_index_position`), when a needed column is outside
/// the key, when the table's rowid alias is needed (an index key
/// column is never itself the rowid alias, and the rowid lives in the
/// entry's trailing position, which this path doesn't read), or when
/// a key column is an expression rather than a table column.
fn covering_range_index(
    where_expr: &Expr,
    schema: &TableSchema,
    needed: &std::collections::HashSet<usize>,
    catalog: &[TableSchema],
    stats: &Stats,
) -> Option<Vec<usize>> {
    let index_position = super::range_scan::range_row_seek_candidate(where_expr, schema, catalog)?;
    let index = schema.indexes.get(index_position)?;
    let key_order: Vec<usize> = index
        .columns
        .iter()
        .map(|key| {
            schema
                .columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(&key.name))
        })
        .collect::<Option<Vec<_>>>()?;
    let covered = needed
        .iter()
        .all(|idx| schema.rowid_alias != Some(*idx) && key_order.contains(idx));
    if !covered {
        return None;
    }
    // #498: a covering walk still has to beat the table scan under the
    // planner's cost model (it always does with stat1 alone; kept for
    // lockstep with `range_row_seek_index_position`'s gate).
    super::range_scan::range_row_seek_index_position(where_expr, schema, catalog, stats, true)?;
    Some(key_order)
}

/// #484: whether [`try_compile_direct_agg_scan`] walks `select`'s range
/// seek as a covering index (no table lookup) — the eligibility half of
/// that path, for `eqp.rs`'s `USING COVERING INDEX` wording (#282).
pub(super) fn direct_agg_range_seek_is_covering(
    select: &Select,
    schema: &TableSchema,
    catalog: &[TableSchema],
    stats: &Stats,
) -> bool {
    let Some(where_expr) = &select.where_clause else {
        return false;
    };
    // A `DISTINCT` aggregate sends the query to `compile_grouped_scan`
    // instead (see `try_compile_direct_agg_scan`'s first bail), whose
    // range seek always fetches the table row.
    let has_distinct_agg = collect_aggregates(select)
        .is_ok_and(|aggs| aggs.iter().any(|(_, _, _, distinct)| *distinct));
    if has_distinct_agg {
        return false;
    }
    let needed = columns_needed_for_projection(select, schema);
    covering_range_index(where_expr, schema, &needed, catalog, stats).is_some()
}

/// #506: which of `schema`'s columns [`compile_grouped_scan`]'s pass 1
/// actually needs to serialize into the sort record — the `GROUP BY`
/// key, every aggregate argument, and every plain column `select.columns`/
/// `select.having` reads (via the pass-2 pseudo cursor's "arbitrary row"
/// snapshot, see `read_row_columns_into`). A schema column that's part
/// of neither is dead weight through the sort pipeline: read off the
/// real cursor, `MakeRecord`-encoded, `SorterInsert`-decoded, and
/// `read_row_columns_into`-decoded again, without ever being asked for.
///
/// Conservative by construction: any `*`/`table.*` result column, or a
/// column reference this walk can't fully account for (namely, a
/// subquery-bearing expression — mirroring
/// `correlation::subquery_is_correlated`'s same "correlated=true is
/// always the safe default" stance), returns every column rather than
/// guessing wrong. Returning "every column" here is exactly
/// [`compile_grouped_scan`]'s pre-#506 behavior, so this never makes a
/// query behave differently from before — only cheaper.
fn columns_needed_for_projection(
    select: &Select,
    schema: &TableSchema,
) -> std::collections::HashSet<usize> {
    let all_columns = || (0..schema.columns.len()).collect();

    let mut names = std::collections::HashSet::new();
    let mut bail = false;
    for expr in &select.group_by {
        walk_expr_for_column_refs(expr, &mut names, &mut bail);
    }
    for col in &select.columns {
        match col {
            ResultColumn::Expr { expr, .. } => {
                walk_expr_for_column_refs(expr, &mut names, &mut bail)
            }
            ResultColumn::Star | ResultColumn::TableStar { .. } => bail = true,
        }
    }
    if let Some(having) = &select.having {
        walk_expr_for_column_refs(having, &mut names, &mut bail);
    }
    if bail {
        return all_columns();
    }

    let mut indices = std::collections::HashSet::with_capacity(names.len());
    for name in &names {
        // `column_index`, not a plain name match: `rowid` resolves to the
        // table's virtual rowid column (#605), which the compacted record
        // then carries.
        match column_index(schema, name) {
            Some(idx) => {
                indices.insert(idx);
            }
            // Should always resolve at this point in codegen — an
            // unknown column would already have failed earlier
            // validation. Fall back to "every column" rather than
            // silently dropping one we can't place, on the off chance
            // this is reached some other way.
            None => return all_columns(),
        }
    }
    indices
}

/// #506's `needed` set, ordered ascending by original `schema` column
/// index — this order becomes the sort record's own column layout, so
/// every pass-2 index-based pseudo-cursor read needs translating
/// through the position each original index lands at here.
fn ordered_needed_columns(
    needed: &std::collections::HashSet<usize>,
    schema: &TableSchema,
) -> Vec<usize> {
    // `..=`: the virtual rowid column (#605) sits one past the last.
    (0..=schema.columns.len())
        .filter(|i| needed.contains(i))
        .collect()
}

/// The reverse of [`ordered_needed_columns`]: `result[orig_idx]` is the
/// compacted record's position for that original `schema` column index,
/// or `None` if it was pruned away entirely. Sized to `schema.columns.len()`
/// so every lookup is a plain (safe, bounds-checked) `.get()`.
fn compact_index_map(needed_order: &[usize], schema_len: usize) -> Vec<Option<usize>> {
    // One past the columns: the virtual rowid column (#605).
    let mut map = vec![None; schema_len.saturating_add(1)];
    for (pos, &orig) in needed_order.iter().enumerate() {
        if let Some(slot) = map.get_mut(orig) {
            *slot = Some(pos);
        }
    }
    map
}

/// #665: a synthetic `TableSchema` covering only `needed_order`'s
/// columns, in that order — so [`Scope::single`]'s ordinary name-based
/// column resolution (`crate::codegen::row::expr::column_index`) automatically
/// maps a column name to its *compacted* position, with no per-call-site
/// index translation needed for any expression compiled through it
/// (`compile_value`/`compile_cond` against the pass-2 pseudo cursor).
/// Only the handful of call sites that address a column by raw original
/// `schema` index (not by name) still need [`compact_index_map`]
/// directly — see [`compile_grouped_scan`]'s pass 2.
fn compact_schema(
    schema: &TableSchema,
    needed_order: &[usize],
) -> Result<TableSchema, CodegenError> {
    // `needed_order` is built from `schema` a few lines up; an index past
    // its width is a planner bug, not an unnamed/untyped column (#232).
    // The virtual rowid column (#605) is stored as a field named `rowid`.
    let virtual_rowid = |i: usize| i == virtual_rowid_index(schema) && has_rowid(schema);
    let column = |i: usize| {
        if virtual_rowid(i) {
            return Ok("rowid".to_string());
        }
        schema
            .columns
            .get(i)
            .cloned()
            .ok_or_else(|| CodegenError::Internal {
                reason: format!("compacted column {i} is outside {}'s schema", schema.name),
            })
    };
    // A column with no entry in `column_types` has no declared type --
    // SQLite's "no affinity" case, spelled as an empty decltype -- so the
    // empty string is the semantics here, not a fallback.
    let column_type = |i: usize| {
        if virtual_rowid(i) {
            return "INTEGER".to_string();
        }
        schema.column_types.get(i).cloned().unwrap_or_default()
    };
    Ok(TableSchema {
        name: schema.name.clone(),
        database: 0,
        root_page: 0,
        columns: needed_order
            .iter()
            .map(|&i| column(i))
            .collect::<Result<Vec<_>, _>>()?,
        without_rowid: schema.without_rowid,
        strict: false,
        column_types: needed_order.iter().map(|&i| column_type(i)).collect(),
        column_collations: needed_order
            .iter()
            .map(|&i| {
                schema
                    .column_collations
                    .get(i)
                    .copied()
                    .unwrap_or(Collation::Binary)
            })
            .collect(),
        is_virtual: false,
        sql: String::new(),
        indexes: Vec::new(),
        partial_indexes: Vec::new(),
        // Where the record keeps the rowid: the INTEGER PRIMARY KEY's
        // position, or the virtual rowid column's (#605).
        rowid_alias: schema
            .rowid_alias
            .or_else(|| has_rowid(schema).then(|| virtual_rowid_index(schema)))
            .and_then(|orig| needed_order.iter().position(|&i| i == orig)),
    })
}

/// #665: pass 1's `MakeRecord` source registers — a real `Column`/
/// `Rowid` read for exactly `needed_order`'s columns, in that order, and
/// nothing at all for any other column (no register, no placeholder).
/// This is the actual sort-record width reduction #506 stopped short of
/// (see that ticket's doc on [`compact_schema`]/[`compact_index_map`]
/// for why it's safe now): pass 2 resolves every column reference
/// against a [`compact_schema`]-backed scope/index map instead of
/// assuming the record still mirrors `schema`'s full column layout.
/// Returns the first allocated register (mirrors `compile_row_values`'s
/// return), or a fresh unused register if `needed_order` is empty.
fn compile_row_values_compact(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    needed_order: &[usize],
    cursor: i32,
) -> Result<i32, CodegenError> {
    let mut first = None;
    for &idx in needed_order {
        let r = reg.alloc();
        first.get_or_insert(r);
        emit_column_read(em, schema, cursor, idx, r)?;
    }
    Ok(first.unwrap_or_else(|| reg.alloc()))
}

/// Same exhaustive `ExprKind` traversal shape as
/// `subquery::correlation::walk_expr_for_correlation` — see that
/// function's doc for why a subquery-bearing expression bails
/// conservatively rather than being reasoned through.
pub(super) fn walk_expr_for_column_refs(
    expr: &Expr,
    names: &mut std::collections::HashSet<String>,
    bail: &mut bool,
) {
    if *bail {
        return;
    }
    match &expr.kind {
        ExprKind::Column { name, .. } => {
            names.insert(name.to_ascii_lowercase());
        }
        ExprKind::Literal(_) | ExprKind::Param(_) => {}
        ExprKind::FunctionCall { args, tail, .. } => {
            if let FunctionArgs::List(list) = args {
                for a in list {
                    walk_expr_for_column_refs(a, names, bail);
                }
            }
            if let Some(filter) = tail.as_deref().and_then(|tail| tail.filter.as_ref()) {
                walk_expr_for_column_refs(filter, names, bail);
            }
        }
        ExprKind::Unary { expr: e, .. }
        | ExprKind::IsNull { expr: e, .. }
        | ExprKind::Cast { expr: e, .. }
        | ExprKind::Collate { expr: e, .. }
        | ExprKind::Paren(e) => walk_expr_for_column_refs(e, names, bail),
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            walk_expr_for_column_refs(lhs, names, bail);
            walk_expr_for_column_refs(rhs, names, bail);
        }
        ExprKind::Between {
            expr: e, lo, hi, ..
        } => {
            walk_expr_for_column_refs(e, names, bail);
            walk_expr_for_column_refs(lo, names, bail);
            walk_expr_for_column_refs(hi, names, bail);
        }
        ExprKind::In { expr: e, list, .. } => {
            walk_expr_for_column_refs(e, names, bail);
            for item in list {
                walk_expr_for_column_refs(item, names, bail);
            }
        }
        ExprKind::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            walk_expr_for_column_refs(e, names, bail);
            walk_expr_for_column_refs(pattern, names, bail);
            if let Some(esc) = escape {
                walk_expr_for_column_refs(esc, names, bail);
            }
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            if let Some(o) = operand {
                walk_expr_for_column_refs(o, names, bail);
            }
            for (w, t) in whens {
                walk_expr_for_column_refs(w, names, bail);
                walk_expr_for_column_refs(t, names, bail);
            }
            if let Some(e) = else_ {
                walk_expr_for_column_refs(e, names, bail);
            }
        }
        ExprKind::Subquery(_)
        | ExprKind::Exists { .. }
        | ExprKind::InSubquery { .. }
        | ExprKind::InSubqueryMulti { .. } => {
            *bail = true;
        }
    }
}

/// #239: `GROUP BY` / `HAVING`. Strategy mirrors real SQLite's
/// sort-then-group `select.c` shape rather than a hash table, since the
/// `Sorter*` opcode family this compiler already has for `ORDER BY`
/// (see [`compile_sorted_scan`]) does the heavy lifting for free: pass 1
/// sorts every WHERE-matching row by its GROUP BY key, pass 2 walks the
/// sorted stream detecting key changes as group boundaries, accumulating
/// one register (or two, for `avg`) per aggregate call, and flushing a
/// finalized output row through `sink` at each boundary (and once more
/// after the loop, for the final group).
///
/// Known simplifications (documented rather than silently wrong):
/// - `GROUP BY`/`HAVING` combined with `ORDER BY` or `DISTINCT` on the
///   same `SELECT` are rejected outright (see the caller) rather than
///   composed.
/// - Aggregate-call detection only descends through `Paren`/`Collate`/
///   `Unary`/`Binary` wrappers — an aggregate nested inside `CASE`/
///   `BETWEEN`/`IN`/`LIKE` is not found, and compiling it falls through
///   to `compile_value`'s ordinary aggregate-rejection error.
/// - A `GROUP BY`/aggregate-argument expression that itself reads the
///   table's `INTEGER PRIMARY KEY` rowid-alias column mid-expression
///   (not as a bare column) reads the wrong value against the pass-2
///   pseudo cursor — narrow enough (grouping/aggregating by a *bare*
///   rowid-alias column is handled correctly; only a compound
///   expression referencing it is affected) not to block this ticket.
///
/// `select.group_by.is_empty()` is also the entry point for #287's
/// implicit whole-table group: with no `GROUP BY` key at all, every
/// WHERE-matching row belongs to one synthetic group (`group_targets`
/// is empty, so the boundary check below only ever fires on the very
/// first row). The one place that still needs to differ from an
/// explicit `GROUP BY ()`-shaped zero-row result is the *tail* flush:
/// an explicit `GROUP BY` over zero matching rows correctly produces
/// zero groups, but a whole-table aggregate with zero matching rows
/// still produces exactly one row (`count(*) = 0`, other aggregates
/// `NULL`) — `implicit_group` selects that behavior.
/// Emits a `Gosub` call (#396) to the shared group-output subroutine
/// placed at `subrtn_label` by [`emit_flush_subroutine`], storing the
/// resume address in `return_reg`.
fn emit_flush_gosub(em: &mut Emitter, return_reg: i32, subrtn_label: Label) {
    let gosub = em.emit(Instruction::new(Opcode::Gosub, return_reg, 0, 0));
    em.patch_p2(gosub, subrtn_label);
}

/// Emits [`flush_group`]'s body exactly once, as a subroutine reached
/// only via [`emit_flush_gosub`] (#396) — SQLite's own `select.c`
/// factors its group-output epilogue the same way, via
/// `OP_Gosub`/`OP_Return`. Placed out of the mainline fallthrough behind
/// an unconditional `Goto` around it, so normal control flow never
/// executes it directly.
#[allow(clippy::too_many_arguments)]
fn emit_flush_subroutine<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &TableSchema,
    catalog: &[TableSchema],
    snapshot_regs: &[i32],
    agg_slots: &[AggSlot],
    limit: Option<&LimitState>,
    end_label: Label,
    sink: &mut F,
    return_reg: i32,
    subrtn_label: Label,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let after_subrtn = em.new_label();
    let skip_subrtn = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(skip_subrtn, after_subrtn);
    em.place(subrtn_label);
    em.emit(Instruction::new(Opcode::BeginSubrtn, 0, 0, 0));
    flush_group(
        em,
        reg,
        select,
        schema,
        catalog,
        snapshot_regs,
        agg_slots,
        limit,
        end_label,
        sink,
    )?;
    em.emit(Instruction::new(Opcode::Return, return_reg, 0, 0));
    em.place(after_subrtn);
    Ok(())
}

/// Emits a `Gosub` call (#409) to the shared accumulator-reset
/// subroutine placed at `subrtn_label` by [`emit_reset_subroutine`],
/// storing the resume address in `return_reg` -- called once before the
/// sorted loop and once per group boundary, mirroring SQLite's own
/// `select.c` (`Gosub` to its reset subroutine at both sites, confirmed
/// against a real `sqlite3` oracle in #409's issue).
fn emit_reset_gosub(em: &mut Emitter, return_reg: i32, subrtn_label: Label) {
    let gosub = em.emit(Instruction::new(Opcode::Gosub, return_reg, 0, 0));
    em.patch_p2(gosub, subrtn_label);
}

/// Emits the accumulator-reset body exactly once, as a subroutine
/// reached only via [`emit_reset_gosub`] (#409): clears every aggregate
/// slot's context (`AggReset`) and reopens each `DISTINCT`-guarded
/// slot's dedup cursor -- the reset half of what [`emit_agg_step`]'s
/// `reset: true` used to fuse into a single `AggStep`, split out so a
/// group's first row can be reset via `Gosub` and folded via a plain
/// (non-reset) `AggStep` immediately after, matching SQLite's two
/// separate instructions rather than our previous one fused opcode.
/// Placed out of the mainline fallthrough behind an unconditional
/// `Goto` around it, same shape as [`emit_flush_subroutine`].
fn emit_reset_subroutine(
    em: &mut Emitter,
    agg_slots: &[AggSlot],
    return_reg: i32,
    subrtn_label: Label,
) {
    let after_subrtn = em.new_label();
    let skip_subrtn = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(skip_subrtn, after_subrtn);
    em.place(subrtn_label);
    em.emit(Instruction::new(Opcode::BeginSubrtn, 0, 0, 0));
    for agg in agg_slots {
        em.emit(Instruction::new(Opcode::AggReset, agg.slot, 0, 0));
        if let Some(eph_cursor) = agg.eph_cursor {
            em.emit(Instruction::new(Opcode::OpenEphemeral, eph_cursor, 0, 0));
        }
    }
    em.emit(Instruction::new(Opcode::Return, return_reg, 0, 0));
    em.place(after_subrtn);
}

/// The sink of [`compile_union_rows`]: opens `cursor` over the arm's row and
/// calls the subroutine. Not generic, so an arm that aggregates a union of
/// its own does not instantiate the compiler without end.
fn call_per_row(
    cursor: i32,
    return_reg: i32,
    subrtn: Label,
) -> impl FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError> {
    move |em, reg, first, count| {
        let record = reg.alloc();
        em.emit(Instruction::new(Opcode::MakeRecord, first, count, record));
        em.emit(Instruction::new(Opcode::OpenPseudo, cursor, record, 0));
        let gosub = em.emit(Instruction::new(Opcode::Gosub, return_reg, 0, 0));
        em.patch_p2(gosub, subrtn);
        Ok(())
    }
}

/// Runs `body` over every row of `union`, a `UNION ALL`, each one readable
/// on `cursor` while `body` runs.
fn compile_union_rows<B>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    union: &Select,
    catalog: &[TableSchema],
    cursor: i32,
    body: &mut B,
) -> Result<(), CodegenError>
where
    B: FnMut(&mut Emitter, &mut RegAlloc) -> Result<(), CodegenError>,
{
    let schema_of = |from: &Option<FromClause>| {
        let from = from.as_ref().ok_or_else(|| CodegenError::Unsupported {
            reason: "no tables specified".to_string(),
        })?;
        crate::codegen::row::resolve_from_table_schema(&from.first, catalog)
    };
    let first_schema = schema_of(&union.from)?;
    let arm_schemas = union
        .compound
        .iter()
        .map(|arm| schema_of(&arm.from))
        .collect::<Result<Vec<_>, _>>()?;
    // Numbered by arithmetic from the base: 4 per arm, then 3 more.
    let cursor_base = reg.alloc_cursor();
    for _ in 0..union
        .compound
        .len()
        .saturating_add(1)
        .saturating_mul(4)
        .saturating_add(3)
    {
        reg.alloc_cursor();
    }
    // `body` is emitted once, as a subroutine every arm calls: emitted per
    // arm, a hoisted constant would give each copy its own register layout.
    let return_reg = reg.alloc();
    let subrtn = em.new_label();
    let arms = em.new_label();
    let skip_subrtn = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(skip_subrtn, arms);
    em.place(subrtn);
    em.emit(Instruction::new(Opcode::BeginSubrtn, 0, 0, 0));
    body(em, reg)?;
    em.emit(Instruction::new(Opcode::Return, return_reg, 0, 0));
    em.place(arms);
    let end = em.new_label();
    super::entry::compile_select_compound_scan(
        em,
        reg,
        union,
        &first_schema,
        &arm_schemas,
        catalog,
        cursor_base,
        end,
        &mut call_per_row(cursor, return_reg, subrtn),
    )?;
    em.place(end);
    Ok(())
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(crate) fn compile_grouped_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    implicit_group: bool,
    outer_scope: Option<&Scope>,
    stats: &Stats,
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    // #1117: taken before anything below can compile a nested grouping.
    let union = reg.streamed_union.take();
    let mut table_scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    if let Some(outer) = outer_scope {
        table_scope = table_scope.with_outer(outer.clone());
    }
    // #322: hoist any uncorrelated WHERE-clause IN/scalar (including
    // aggregate, #304) subquery out of pass 1's scan loop below,
    // materializing it exactly once here rather than once per
    // WHERE-matching row — #306 already did this for
    // `compile_direct_scan`/`compile_sorted_scan`, but never for this
    // aggregate/GROUP BY scan, so a WHERE-clause aggregate subquery over
    // the same table (e.g. `WHERE x > (SELECT avg(x) FROM t)`) was
    // re-scanning the whole table once per row here — O(n^2), severe
    // enough to hit the VDBE step guard rail on a real-sized table.
    let hoisted = match &select.where_clause {
        Some(where_expr) => crate::codegen::row::subquery::hoist_uncorrelated_where_subqueries(
            em,
            reg,
            &table_scope,
            where_expr,
        )?,
        None => std::collections::HashMap::new(),
    };
    let table_scope = table_scope.with_hoisted(std::rc::Rc::new(hoisted));
    let group_targets: Vec<OrderByTarget> = select
        .group_by
        .iter()
        .map(|expr| order_by_target_for_expr(expr, schema))
        .collect::<Result<_, _>>()?;
    let needed_columns = columns_needed_for_projection(select, schema);
    // #665: `needed_order`/`compact_of` are the sort record's actual
    // (narrowed) column layout and the original-index -> that-layout
    // translation table; `pseudo_scope` resolves by name against
    // `compact_schema` (so `compile_value`/`emit_agg_step`'s GROUP BY
    // and aggregate-argument expressions need no translation at all —
    // only the couple of by-index reads below do.
    let needed_order = ordered_needed_columns(&needed_columns, schema);
    let compact_of = compact_index_map(&needed_order, schema.columns.len());
    let pseudo_schema = compact_schema(schema, &needed_order)?;
    // A record cursor (#605): the rowid is a stored field here, and
    // reading it as `Opcode::Rowid` answered 0 (`MAX(id)` over an
    // INTEGER PRIMARY KEY in a GROUP BY).
    let mut pseudo_scope = Scope::single(&pseudo_schema, cursors.pseudo)
        .with_catalog(catalog)
        .with_record_cursors();
    if let Some(outer) = outer_scope {
        pseudo_scope = pseudo_scope.with_outer(outer.clone());
    }

    // Pass 1: buffer every WHERE-matching row's needed column values
    // (#665: only the columns `needed_order` names, not the full row),
    // plus a trailing register per computed (non-bare-column) GROUP BY
    // expression, sorted by the GROUP BY key — identical in shape to
    // `compile_sorted_scan`'s ORDER BY pass 1.
    let sorter_open_addr = em.emit(Instruction::with_p4(
        Opcode::SorterOpen,
        cursors.sort,
        0,
        0,
        P4::None,
    ));

    let sort_step = em.new_label();

    // #279: buffering a row is identical whether it was reached via a
    // full `Rewind`/`Next` scan or an index range seek — only how a
    // matching row is *found* differs. `sort_keys` is rebuilt by this
    // closure on whichever path actually runs (exactly one of the two
    // branches below), so it's still correct for the single
    // `sorter_open_addr` patch after either one.
    // #607: groups formed in ORDER BY's order, when it lists the keys.
    let directions = super::post_group::group_order(select, schema).unwrap_or_default();
    let mut sort_keys = Vec::with_capacity(group_targets.len());
    let mut emit_pass1_row = |em: &mut Emitter, reg: &mut RegAlloc| -> Result<(), CodegenError> {
        let first = compile_row_values_compact(em, reg, schema, &needed_order, cursors.table)?;

        sort_keys.clear();
        for (expr, target) in select.group_by.iter().zip(&group_targets) {
            let index = match target {
                // Always resolves: `needed_columns` includes every column
                // `select.group_by` references (`columns_needed_for_projection`),
                // so `idx` always has a compacted position.
                OrderByTarget::Column(idx) => {
                    compact_of.get(*idx).copied().flatten().ok_or_else(|| {
                        CodegenError::Internal {
                            reason: format!("GROUP BY column {idx} has no compacted position"),
                        }
                    })?
                }
                OrderByTarget::Expr(e) => {
                    let r = compile_value(em, reg, &table_scope, e)?;
                    key_index(r, first)?
                }
            };
            let descending = directions.get(sort_keys.len()).copied().unwrap_or(false);
            sort_keys.push(SortKeyColumn {
                index,
                descending,
                collation: collation_of(expr)
                    .or_else(|| expr_collation(&table_scope, expr))
                    .unwrap_or(Collation::Binary),
                nulls_first: !descending,
            });
        }

        let count = record_width(reg.peek(), first)?;
        let record_reg = reg.alloc();
        em.emit(Instruction::new(
            Opcode::MakeRecord,
            first,
            i32::try_from(count).unwrap_or(0),
            record_reg,
        ));
        // `first..first+count` (this row's `MakeRecord` source run) is
        // still live here — `record_reg` was allocated after it — so
        // `SorterInsert` can read its own sort key's values straight out
        // of those registers instead of decoding them back out of the
        // blob it's also handed; see `crate::vm::row::sorter`'s module
        // doc for the `p3`/`p5` contract.
        let mut sorter_insert =
            Instruction::new(Opcode::SorterInsert, cursors.sort, record_reg, first);
        sorter_insert.p5 = 1;
        em.emit(sorter_insert);
        Ok(())
    };

    // #279: `cursors.sort` is the real `Sorter` here (opened just above),
    // so — unlike `try_compile_direct_agg_scan`'s reuse of it — pick a
    // cursor slot this function never otherwise touches for the range
    // seek's own index cursor.
    let range_index_cursor = cursors.distinct;
    let used_range_seek = match select.where_clause.as_ref().filter(|_| union.is_none()) {
        Some(where_expr) => try_compile_range_row_seek(
            em,
            reg,
            where_expr,
            schema,
            &table_scope,
            range_index_cursor,
            sort_step,
            stats,
            false,
            &mut |em, reg, index_cursor, row_skip| {
                let rowid_reg = reg.alloc();
                em.emit(Instruction::new(
                    Opcode::IdxRowid,
                    index_cursor,
                    rowid_reg,
                    0,
                ));
                let seek_addr = em.emit(Instruction::new(
                    Opcode::SeekRowid,
                    cursors.table,
                    0,
                    rowid_reg,
                ));
                em.patch_p2(seek_addr, row_skip);
                emit_pass1_row(em, reg)
            },
        )?,
        None => false,
    };

    if let Some(union) = &union {
        compile_union_rows(em, reg, union, catalog, cursors.table, &mut |em, reg| {
            let skip = em.new_label();
            if let Some(where_expr) = &select.where_clause {
                compile_cond(
                    em,
                    reg,
                    &table_scope,
                    where_expr,
                    CondTargets::null_is_false(Target::Fallthrough, Target::Jump(skip)),
                )?;
            }
            emit_pass1_row(em, reg)?;
            em.place(skip);
            Ok(())
        })?;
    } else if !used_range_seek {
        let scan_rewind = em.emit(Instruction::new(Opcode::Rewind, cursors.table, 0, 0));
        em.patch_p2(scan_rewind, sort_step);
        let scan_loop = em.new_label();
        em.place(scan_loop);

        let scan_skip = em.new_label();
        if let Some(where_expr) = &select.where_clause {
            compile_cond(
                em,
                reg,
                &table_scope,
                where_expr,
                CondTargets::null_is_false(Target::Fallthrough, Target::Jump(scan_skip)),
            )?;
        }
        emit_pass1_row(em, reg)?;

        em.place(scan_skip);
        let scan_next = em.emit(Instruction::new(Opcode::Next, cursors.table, 0, 0));
        em.patch_p2(scan_next, scan_loop);
    }
    em.patch_p4(sorter_open_addr, P4::SortKey(sort_keys));

    // Pass 2: walk the sorted buffer, grouping and aggregating.
    em.place(sort_step);
    let sort_addr = em.emit(Instruction::new(Opcode::SorterSort, cursors.sort, 0, 0));
    // `SorterSort` jumps straight past pass 2 when the sorter is empty
    // (a WHERE-matching-zero-rows table). An explicit `GROUP BY` in
    // that case has zero groups, so `end_label` is correct as-is; the
    // implicit whole-table group (#287) still needs its one all-NULL
    // (count(*) = 0) row, so it jumps to `tail_flush_label` below
    // instead — the same unconditional flush the normal end-of-loop
    // path falls through to.
    let empty_sorter_target = if implicit_group {
        em.new_label()
    } else {
        end_label
    };
    em.patch_p2(sort_addr, empty_sorter_target);

    let limit = compile_limit_setup(em, reg, &table_scope, select)?;

    let aggs = collect_aggregates(select)?;
    let zero_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, zero_reg, 0));
    let have_group_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, have_group_reg, 0));

    let prev_key_regs: Vec<i32> = group_targets.iter().map(|_| reg.alloc()).collect();
    let snapshot_regs: Vec<i32> = schema.columns.iter().map(|_| reg.alloc()).collect();
    // Initialized to NULL up front so the implicit whole-table group's
    // tail flush over a zero-row table (no row ever reaches
    // `read_row_columns_into` to overwrite these) reads NULL for any
    // plain (non-aggregate) column reference, matching SQLite's
    // "arbitrary row" semantics degrading to NULL when there is none.
    // Harmless for the explicit-`GROUP BY` case too: every real group
    // always has at least one row, which unconditionally overwrites
    // these before its flush.
    for &r in &snapshot_regs {
        em.emit(Instruction::new(Opcode::Null, 0, r, 0));
    }
    // Aggregate-context slots (`Vm::agg_contexts`) are a disjoint table
    // from the register file, addressed by their own integer space.
    let agg_slots: Vec<AggSlot> = aggs
        .into_iter()
        .map(|(call, name, arg, distinct)| {
            let slot = reg.alloc_agg_slot();
            let eph_cursor = distinct.then(|| reg.alloc_cursor());
            AggSlot {
                call,
                name,
                arg,
                slot,
                eph_cursor,
            }
        })
        .collect();

    let bare_row = BareRow::new(reg, &agg_slots);

    // Reset the accumulators before the sorted loop starts (#409),
    // matching SQLite's own `select.c` `Gosub` at this point in its
    // `GROUP BY` codegen -- harmless for the implicit whole-table group
    // over a zero-row table (the slots are already unset) but needed
    // for the boundary-site `Gosub` below to share one subroutine body.
    let reset_return_reg = reg.alloc();
    let reset_subrtn_label = em.new_label();
    emit_reset_gosub(em, reset_return_reg, reset_subrtn_label);

    // `OpenPseudo` only records `cursors.pseudo -> sorter_data_reg` (the
    // register index, not a snapshot of its value, per
    // `CursorSlot::Pseudo`) — so it only needs to run once, before the
    // loop, not on every row. `SorterData` still runs per-row to refresh
    // the register's contents.
    let sorter_data_reg = reg.alloc();
    em.emit(Instruction::new(
        Opcode::OpenPseudo,
        cursors.pseudo,
        sorter_data_reg,
        0,
    ));
    let sorted_loop = em.new_label();
    em.place(sorted_loop);
    em.emit(Instruction::new(
        Opcode::SorterData,
        cursors.sort,
        sorter_data_reg,
        0,
    ));

    // Compute this row's GROUP BY key into fresh registers.
    let cur_key_regs: Vec<i32> = group_targets
        .iter()
        .zip(&select.group_by)
        .map(|(target, expr)| match target {
            OrderByTarget::Column(idx) => {
                let r = reg.alloc();
                // Always resolves — see the identical comment on
                // pass 1's `sort_keys` loop above.
                let compact_idx = compact_of.get(*idx).copied().flatten().ok_or_else(|| {
                    CodegenError::Internal {
                        reason: format!("GROUP BY column {idx} has no compacted position"),
                    }
                })?;
                read_pseudo_column(em, &pseudo_schema, cursors.pseudo, compact_idx, r)?;
                Ok(r)
            }
            OrderByTarget::Expr(_) => compile_value(em, reg, &pseudo_scope, expr),
        })
        .collect::<Result<_, CodegenError>>()?;

    let group_key_p4s: Vec<P4> = select
        .group_by
        .iter()
        .map(|expr| {
            let collation = collation_of(expr)
                .or_else(|| expr_collation(&table_scope, expr))
                .unwrap_or(Collation::Binary);
            let affinity = comparison_affinity(expr_affinity(&table_scope, expr), None);
            p4_coll_seq(collation, affinity)
        })
        .collect();

    let boundary_label = em.new_label();
    let not_boundary_label = em.new_label();
    let first_row_check = em.emit(Instruction::new(Opcode::Eq, have_group_reg, 0, zero_reg));
    em.patch_p2(first_row_check, boundary_label);
    emit_group_boundary_check(
        em,
        reg,
        &cur_key_regs,
        &prev_key_regs,
        &group_key_p4s,
        boundary_label,
        not_boundary_label,
    )?;

    let flush_return_reg = reg.alloc();
    let flush_subrtn_label = em.new_label();

    em.place(boundary_label);
    let skip_flush = em.new_label();
    let flush_check = em.emit(Instruction::new(Opcode::Eq, have_group_reg, 0, zero_reg));
    em.patch_p2(flush_check, skip_flush);
    emit_flush_gosub(em, flush_return_reg, flush_subrtn_label);
    em.place(skip_flush);
    for (&cur, &prev) in cur_key_regs.iter().zip(&prev_key_regs) {
        em.emit(Instruction::new(Opcode::Copy, cur, prev, 0));
    }
    em.emit(Instruction::new(Opcode::Integer, 1, have_group_reg, 0));
    // This is a *new* group's first row: reset via the shared
    // subroutine (#409, mirroring SQLite's own `Gosub` at every group
    // boundary) so a slot number reused from the previous group starts
    // a fresh accumulator, then fold this row's value with a plain
    // (non-reset) `AggStep` — then skip the fold below, which is only
    // for a group's second-and-later rows.
    emit_reset_gosub(em, reset_return_reg, reset_subrtn_label);
    for agg in &agg_slots {
        emit_agg_step(em, reg, &pseudo_scope, agg, false, bare_row)?;
    }
    // A plain (non-aggregate) result/`HAVING` column has no aggregate
    // to fold, so it takes on a single "arbitrary row" from the group
    // instead — and the real oracle's own sort-then-group strategy
    // (`select.c`) observably picks the *first* row of the group for
    // that arbitrary choice, not the last. So the snapshot happens
    // exactly once, here, on the group's first (boundary) row; a
    // group's second-and-later rows (`not_boundary_label` below) only
    // fold their aggregates and never touch `snapshot_regs` again.
    //
    // #665: `snapshot_regs` is still one register per *original*
    // `schema` column (unchanged — `flush_group`'s own synthetic schema
    // still zips against it 1:1), but the sort record itself now only
    // has `needed_order`'s columns, so only those get a real read; the
    // rest keep the NULL they were initialized to above (exactly the
    // value they'd have decoded to anyway, since `needed_columns`
    // already covers every column any compiled expression touches).
    for (orig_idx, &dest) in snapshot_regs.iter().enumerate() {
        if let Some(compact_idx) = compact_of.get(orig_idx).copied().flatten() {
            read_pseudo_column(em, &pseudo_schema, cursors.pseudo, compact_idx, dest)?;
        }
    }
    let after_accumulate = em.new_label();
    let goto_after_accumulate = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(goto_after_accumulate, after_accumulate);

    em.place(not_boundary_label);
    for agg in &agg_slots {
        emit_agg_step(em, reg, &pseudo_scope, agg, false, bare_row)?;
    }
    if let Some(hit) = bare_row {
        let skip = em.emit(Instruction::new(Opcode::IfNot, hit.reg, 0, 0));
        for (orig_idx, &dest) in snapshot_regs.iter().enumerate() {
            if let Some(compact_idx) = compact_of.get(orig_idx).copied().flatten() {
                read_pseudo_column(em, &pseudo_schema, cursors.pseudo, compact_idx, dest)?;
            }
        }
        em.patch_p2(skip, after_accumulate);
    }

    em.place(after_accumulate);
    let sorted_next = em.emit(Instruction::new(Opcode::SorterNext, cursors.sort, 0, 0));
    em.patch_p2(sorted_next, sorted_loop);

    // Tail flush: the very last group never sees another row to trigger
    // `boundary_label`'s mid-loop flush. An explicit `GROUP BY` over
    // zero matching rows correctly produces zero groups (skip the
    // flush when `have_group_reg` never went high); the implicit
    // whole-table group (#287) always flushes exactly one row, even
    // over an empty table — `count(*)` finalizes to 0, other
    // aggregates to NULL, via `snapshot_regs`'s NULL initialization
    // above and `AggFinal`'s never-stepped-slot handling.
    if implicit_group {
        em.place(empty_sorter_target);
    }
    let skip_tail_flush = em.new_label();
    if !implicit_group {
        let tail_check = em.emit(Instruction::new(Opcode::Eq, have_group_reg, 0, zero_reg));
        em.patch_p2(tail_check, skip_tail_flush);
    }
    emit_flush_gosub(em, flush_return_reg, flush_subrtn_label);
    em.place(skip_tail_flush);

    emit_flush_subroutine(
        em,
        reg,
        select,
        schema,
        catalog,
        &snapshot_regs,
        &agg_slots,
        limit.as_ref(),
        end_label,
        sink,
        flush_return_reg,
        flush_subrtn_label,
    )?;
    emit_reset_subroutine(em, &agg_slots, reset_return_reg, reset_subrtn_label);
    Ok(())
}

/// Compiles an explicit `GROUP BY <indexed col(s)>` (#310) as a direct
/// index b-tree walk feeding [`compile_grouped_scan`]'s pass-2
/// boundary-detection/accumulate/flush logic directly, in place of pass
/// 1's `SorterOpen`/full-table-buffer/`SorterSort` — mirroring #296's
/// [`super::index_scan::try_compile_index_ordered_scan`] MVP, but for
/// `GROUP BY` instead of `ORDER BY`. Since the index already produces
/// rows in group-key order, there is nothing to sort: each row is
/// fetched straight off `cursors.table` (via `IdxRowid` + `SeekRowid`,
/// same as the `ORDER BY` fast path) and read directly through
/// `table_scope`, with no pseudo cursor, no `MakeRecord`, and no
/// sorter at all — `cursors.table` plays the role `cursors.pseudo`
/// plays in [`compile_grouped_scan`]'s pass 2, since both are simply
/// "the cursor positioned on the current row" as far as
/// `read_row_columns_into`/[`emit_agg_step`] are concerned.
///
/// Returns `Ok(true)` when this fast path was taken; `Ok(false)` leaves
/// `em`/`reg` untouched so the caller falls back to
/// [`compile_grouped_scan`]. MVP guardrail (matching #296's own): only
/// taken with no `WHERE` clause (no cardinality estimation to judge an
/// index scan against a filtered table scan), an ordinary rowid table,
/// and every `GROUP BY` term a bare column (a computed `GROUP BY`
/// expression has no corresponding index column to match against).
/// Whether `select`'s `GROUP BY` can walk an existing index in key order
/// instead of sorting (`(index_position, forward)` if so) — the shared
/// eligibility check `try_compile_index_ordered_group_by` gates on before
/// compiling, factored out so [`super::eqp::explain_query_plan`] can ask
/// the identical question (whether the compiled program needs a
/// `Sorter`, i.e. a temp b-tree, for this `GROUP BY`) without
/// duplicating — and risking drifting from — this eligibility logic.
pub(super) fn group_by_index_ordering(
    select: &Select,
    schema: &TableSchema,
    implicit_group: bool,
) -> Result<Option<(usize, bool)>, CodegenError> {
    if implicit_group || select.group_by.is_empty() {
        // No GROUP BY key at all: nothing for an index to order by,
        // and #287's implicit whole-table group has exactly one group
        // regardless — sorting a single group is already free.
        return Ok(None);
    }
    if select.where_clause.is_some() || schema.without_rowid {
        return Ok(None);
    }
    let group_targets: Vec<OrderByTarget> = select
        .group_by
        .iter()
        .map(|expr| order_by_target_for_expr(expr, schema))
        .collect::<Result<_, _>>()?;
    // Every target must be a bare column — a computed GROUP BY
    // expression has no corresponding index column to match against.
    // Collected into `group_col_indices` up front (rather than
    // re-matching `OrderByTarget::Column` inside the per-row loop
    // below) so that loop has no "already-rejected, can't happen"
    // branch to justify with an `unreachable!` the qualified-subset
    // gate (`make check-mvl-limit`) doesn't allow.
    let Some(_group_col_indices): Option<Vec<usize>> = group_targets
        .iter()
        .map(|t| match t {
            OrderByTarget::Column(idx) => Some(*idx),
            OrderByTarget::Expr(_) => None,
        })
        .collect()
    else {
        return Ok(None);
    };
    // #607: in ORDER BY's direction when it lists the keys, so a
    // descending ORDER BY walks the index backward.
    let directions = super::post_group::group_order(select, schema).unwrap_or_default();
    let plans: Vec<OrderByPlan> = select
        .group_by
        .iter()
        .zip(&group_targets)
        .enumerate()
        .map(|(i, (expr, target))| OrderByPlan {
            target: target.clone(),
            descending: directions.get(i).copied().unwrap_or(false),
            collation: collation_of(expr).unwrap_or_else(|| match target {
                OrderByTarget::Column(idx) => schema
                    .column_collations
                    .get(*idx)
                    .copied()
                    .unwrap_or(Collation::Binary),
                OrderByTarget::Expr(_) => Collation::Binary,
            }),
            nulls_first: !directions.get(i).copied().unwrap_or(false),
        })
        .collect();
    Ok(super::index_scan::find_ordering_index(schema, &plans))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_index_ordered_group_by<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    implicit_group: bool,
    sink: &mut F,
) -> Result<bool, CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let Some((index_idx, forward)) = group_by_index_ordering(select, schema, implicit_group)?
    else {
        return Ok(false);
    };
    let group_targets: Vec<OrderByTarget> = select
        .group_by
        .iter()
        .map(|expr| order_by_target_for_expr(expr, schema))
        .collect::<Result<_, _>>()?;
    // `group_by_index_ordering` already confirmed every target is a
    // bare column (that's what makes it index-orderable) — re-derived
    // here since it doesn't return the indices themselves.
    let Some(group_col_indices): Option<Vec<usize>> = group_targets
        .iter()
        .map(|t| match t {
            OrderByTarget::Column(idx) => Some(*idx),
            OrderByTarget::Expr(_) => None,
        })
        .collect()
    else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(index_idx) else {
        return Ok(false);
    };

    let table_scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);

    // No dedicated cursor slot exists for this path's index cursor —
    // reuse the sort cursor number, since `SorterOpen`/`SorterInsert`
    // never run on this branch (matching #296's own convention).
    let index_cursor = cursors.sort;
    let root_page = valid_index_root_page(index)?;
    let mut open_instr = Instruction::new(
        Opcode::OpenRead,
        index_cursor,
        root_page,
        schema.database_p3(),
    );
    open_instr.p5 = 1;
    em.emit(open_instr);

    let limit = compile_limit_setup(em, reg, &table_scope, select)?;

    let aggs = collect_aggregates(select)?;
    let zero_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, zero_reg, 0));
    let have_group_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Integer, 0, have_group_reg, 0));

    let prev_key_regs: Vec<i32> = group_targets.iter().map(|_| reg.alloc()).collect();
    let snapshot_regs: Vec<i32> = schema.columns.iter().map(|_| reg.alloc()).collect();
    for &r in &snapshot_regs {
        em.emit(Instruction::new(Opcode::Null, 0, r, 0));
    }
    let agg_slots: Vec<AggSlot> = aggs
        .into_iter()
        .map(|(call, name, arg, distinct)| {
            let slot = reg.alloc_agg_slot();
            let eph_cursor = distinct.then(|| reg.alloc_cursor());
            AggSlot {
                call,
                name,
                arg,
                slot,
                eph_cursor,
            }
        })
        .collect();

    // Reset the accumulators before the index walk starts (#409), same
    // rationale as `compile_grouped_scan`'s own pre-loop `Gosub`.
    let bare_row = BareRow::new(reg, &agg_slots);
    let reset_return_reg = reg.alloc();
    let reset_subrtn_label = em.new_label();
    emit_reset_gosub(em, reset_return_reg, reset_subrtn_label);

    let (rewind_op, next_op) = if forward {
        (Opcode::IdxRewind, Opcode::IdxNext)
    } else {
        (Opcode::IdxLast, Opcode::IdxPrev)
    };
    let empty_index_target = end_label;
    let rewind_addr = em.emit(Instruction::new(rewind_op, index_cursor, 0, 0));
    em.patch_p2(rewind_addr, empty_index_target);

    let indexed_loop = em.new_label();
    em.place(indexed_loop);
    let rowid_reg = reg.alloc();
    em.emit(Instruction::new(
        Opcode::IdxRowid,
        index_cursor,
        rowid_reg,
        0,
    ));
    let row_skip = em.new_label();
    let table_seek_addr = em.emit(Instruction::new(
        Opcode::SeekRowid,
        cursors.table,
        0,
        rowid_reg,
    ));
    em.patch_p2(table_seek_addr, row_skip);

    // Compute this row's GROUP BY key straight off the table cursor —
    // `group_col_indices` (checked above) means this is always a plain
    // column read, never `compile_value`.
    let cur_key_regs: Vec<i32> = group_col_indices
        .iter()
        .map(|&idx| {
            let r = reg.alloc();
            read_pseudo_column(em, schema, cursors.table, idx, r)?;
            Ok(r)
        })
        .collect::<Result<_, CodegenError>>()?;

    let group_key_p4s: Vec<P4> = select
        .group_by
        .iter()
        .map(|expr| {
            let collation = collation_of(expr)
                .or_else(|| expr_collation(&table_scope, expr))
                .unwrap_or(Collation::Binary);
            let affinity = comparison_affinity(expr_affinity(&table_scope, expr), None);
            p4_coll_seq(collation, affinity)
        })
        .collect();

    let boundary_label = em.new_label();
    let not_boundary_label = em.new_label();
    let first_row_check = em.emit(Instruction::new(Opcode::Eq, have_group_reg, 0, zero_reg));
    em.patch_p2(first_row_check, boundary_label);
    emit_group_boundary_check(
        em,
        reg,
        &cur_key_regs,
        &prev_key_regs,
        &group_key_p4s,
        boundary_label,
        not_boundary_label,
    )?;

    let flush_return_reg = reg.alloc();
    let flush_subrtn_label = em.new_label();

    em.place(boundary_label);
    let skip_flush = em.new_label();
    let flush_check = em.emit(Instruction::new(Opcode::Eq, have_group_reg, 0, zero_reg));
    em.patch_p2(flush_check, skip_flush);
    emit_flush_gosub(em, flush_return_reg, flush_subrtn_label);
    em.place(skip_flush);
    for (&cur, &prev) in cur_key_regs.iter().zip(&prev_key_regs) {
        em.emit(Instruction::new(Opcode::Copy, cur, prev, 0));
    }
    em.emit(Instruction::new(Opcode::Integer, 1, have_group_reg, 0));
    emit_reset_gosub(em, reset_return_reg, reset_subrtn_label);
    for agg in &agg_slots {
        emit_agg_step(em, reg, &table_scope, agg, false, bare_row)?;
    }
    read_row_columns_into(em, schema, cursors.table, &snapshot_regs)?;
    let after_accumulate = em.new_label();
    let goto_after_accumulate = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(goto_after_accumulate, after_accumulate);

    em.place(not_boundary_label);
    for agg in &agg_slots {
        emit_agg_step(em, reg, &table_scope, agg, false, bare_row)?;
    }

    if let Some(hit) = bare_row {
        let skip = em.emit(Instruction::new(Opcode::IfNot, hit.reg, 0, 0));
        read_row_columns_into(em, schema, cursors.table, &snapshot_regs)?;
        em.patch_p2(skip, after_accumulate);
    }

    em.place(after_accumulate);

    em.place(row_skip);
    let idx_next_addr = em.emit(Instruction::new(next_op, index_cursor, 0, 0));
    em.patch_p2(idx_next_addr, indexed_loop);

    // Tail flush: the very last group never sees another row to
    // trigger `boundary_label`'s mid-loop flush. Zero matching rows
    // (an empty table) means `empty_index_target == end_label` was
    // taken above, so this tail flush is only reached having seen at
    // least one row — `have_group_reg` is unconditionally set by then,
    // matching the explicit-`GROUP BY` (non-implicit) case in
    // `compile_grouped_scan`.
    emit_flush_gosub(em, flush_return_reg, flush_subrtn_label);

    emit_flush_subroutine(
        em,
        reg,
        select,
        schema,
        catalog,
        &snapshot_regs,
        &agg_slots,
        limit.as_ref(),
        end_label,
        sink,
        flush_return_reg,
        flush_subrtn_label,
    )?;
    emit_reset_subroutine(em, &agg_slots, reset_return_reg, reset_subrtn_label);
    Ok(true)
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::dispatch::{compile_statement, DispatchError};
    use crate::codegen::row::{IndexSchema, IndexedColumn, TableSchema};
    use crate::value::Collation;
    use crate::vm::row::{Opcode, Program};

    fn table(name: &str, root_page: u32, cols: &[&str]) -> TableSchema {
        TableSchema {
            name: name.to_string(),
            root_page,
            columns: cols.iter().map(|c| (*c).to_string()).collect(),
            column_types: cols.iter().map(|_| "INTEGER".to_string()).collect(),
            column_collations: cols.iter().map(|_| Collation::Binary).collect(),
            sql: format!("CREATE TABLE {name} ({})", cols.join(", ")),
            ..Default::default()
        }
    }

    fn with_index(mut schema: TableSchema, index: &str, root_page: u32, col: &str) -> TableSchema {
        schema.indexes.push(IndexSchema {
            name: index.to_string(),
            unique: false,
            columns: vec![IndexedColumn {
                name: col.to_string(),
                desc: false,
                collation: Collation::Binary,
            }],
            root_page,
        });
        schema
    }

    /// `t(a, b)` at root 2 with index `ia(a)` at root 5.
    fn t_indexed_a() -> TableSchema {
        with_index(table("t", 2, &["a", "b"]), "ia", 5, "a")
    }

    fn compile(sql: &str, schemas: &[TableSchema]) -> Result<Program, DispatchError> {
        compile_statement(sql, schemas, &[])
    }

    fn ok(sql: &str, schemas: &[TableSchema]) -> Program {
        match compile(sql, schemas) {
            Ok(p) => p,
            Err(e) => panic!("{sql}: expected Ok, got {e:?}"),
        }
    }

    fn parsed(sql: &str) -> crate::parser::ast::Select {
        match crate::parser::row::parse_select(sql) {
            crate::parser::row::ParseOutcome::Accepted(s) => *s,
            _ => panic!("{sql}"),
        }
    }

    fn has(program: &Program, opcode: Opcode) -> bool {
        program.instructions.iter().any(|i| i.opcode == opcode)
    }

    /// Whether `program` opens a read cursor on `root_page`.
    fn opens(program: &Program, root_page: i32) -> bool {
        program
            .instructions
            .iter()
            .any(|i| i.opcode == Opcode::OpenRead && i.p2 == root_page)
    }

    /// The index-only aggregate fast path: the table cursor is opened but
    /// never walked -- every row visit is an `IdxRewind`/`IdxNext` over the
    /// index and every `Column` read comes off that index cursor.
    fn index_only(program: &Program) -> bool {
        has(program, Opcode::IdxRewind)
            && !has(program, Opcode::Rewind)
            && program
                .instructions
                .iter()
                .filter(|i| i.opcode == Opcode::Column)
                .all(|i| i.p1 == 1)
    }

    // ---------------------------------------------------------------------
    // #279 -- `compile_grouped_scan`/`try_compile_direct_agg_scan` now try
    // an index range seek (`SeekIndexGE`/`IdxCompareGT`/`IdxNext`) before
    // falling back to a full `Rewind` on a range/BETWEEN `WHERE` against
    // an indexed column.
    // ---------------------------------------------------------------------
    #[test]
    fn range_seek_279_implicit_group_count_over_indexed_range_seeks() {
        let p = ok("SELECT count(*) FROM t WHERE a > 5", &[t_indexed_a()]);
        assert!(has(&p, Opcode::SeekIndexGE));
        assert!(!has(&p, Opcode::Rewind));
    }

    #[test]
    fn range_seek_279_implicit_group_sum_over_indexed_between_seeks() {
        let p = ok(
            "SELECT sum(b) FROM t WHERE a BETWEEN 1 AND 10",
            &[t_indexed_a()],
        );
        assert!(has(&p, Opcode::SeekIndexGE));
        assert!(has(&p, Opcode::IdxCompareGT));
        assert!(!has(&p, Opcode::Rewind));
    }

    #[test]
    fn range_seek_279_explicit_group_by_over_indexed_range_seeks() {
        let p = ok(
            "SELECT a, count(*) FROM t WHERE a > 5 GROUP BY a",
            &[t_indexed_a()],
        );
        assert!(has(&p, Opcode::SeekIndexGE));
        assert!(!has(&p, Opcode::Rewind));
    }

    #[test]
    fn range_seek_279_non_range_where_still_falls_back_to_a_scan() {
        let p = ok("SELECT count(*) FROM t WHERE b > 5", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::SeekIndexGE));
        assert!(has(&p, Opcode::Rewind));
    }

    #[test]
    fn range_seek_279_computed_bound_seeks() {
        // #280: a constant-arithmetic bound is loop-constant, computed
        // once before the seek same as a bare literal.
        let p = ok("SELECT count(*) FROM t WHERE a > (5 + 1)", &[t_indexed_a()]);
        assert!(has(&p, Opcode::SeekIndexGE));
        assert!(!has(&p, Opcode::Rewind));
    }

    // ---------------------------------------------------------------------
    // #484 -- `try_compile_direct_agg_scan` snapshots only the columns the
    // select list reads, and walks the range seek's index as a covering
    // index (no `IdxRowid`/`SeekRowid`, no table-cursor reads) when that
    // key holds every column read.
    // ---------------------------------------------------------------------
    /// `Column`/`Rowid` reads against the table cursor (0).
    fn table_reads(program: &Program) -> usize {
        program
            .instructions
            .iter()
            .filter(|i| matches!(i.opcode, Opcode::Column | Opcode::Rowid) && i.p1 == 0)
            .count()
    }

    #[test]
    fn covering_484_count_star_over_range_never_touches_the_table() {
        let p = ok("SELECT count(*) FROM t WHERE a > 5", &[t_indexed_a()]);
        assert!(has(&p, Opcode::SeekIndexGE));
        assert!(!has(&p, Opcode::SeekRowid), "{p:?}");
        assert!(!has(&p, Opcode::IdxRowid), "{p:?}");
        assert_eq!(table_reads(&p), 0, "{p:?}");
    }

    #[test]
    fn covering_484_aggregate_of_the_key_column_reads_the_index_entry() {
        let p = ok(
            "SELECT sum(a), max(a) FROM t WHERE a BETWEEN 1 AND 10",
            &[t_indexed_a()],
        );
        assert!(has(&p, Opcode::SeekIndexGE));
        assert!(!has(&p, Opcode::SeekRowid), "{p:?}");
        assert_eq!(table_reads(&p), 0, "{p:?}");
        // `a` is key position 0 of `ia`, read off the index cursor (1).
        assert!(
            p.instructions
                .iter()
                .any(|i| i.opcode == Opcode::Column && i.p1 == 1 && i.p2 == 0),
            "{p:?}"
        );
    }

    #[test]
    fn covering_484_bare_key_column_is_snapshotted_off_the_index() {
        let p = ok("SELECT count(*), a FROM t WHERE a > 5", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::SeekRowid), "{p:?}");
        assert_eq!(table_reads(&p), 0, "{p:?}");
        assert!(
            p.instructions
                .iter()
                .any(|i| i.opcode == Opcode::Column && i.p1 == 1 && i.p2 == 0),
            "{p:?}"
        );
    }

    #[test]
    fn covering_484_non_key_column_still_seeks_the_table_row_but_only_for_needed_columns() {
        let p = ok("SELECT sum(b) FROM t WHERE a > 5", &[t_indexed_a()]);
        assert!(has(&p, Opcode::SeekIndexGE));
        assert!(has(&p, Opcode::SeekRowid), "{p:?}");
        // `sum(b)` reads `b` (column 1) twice (reset + fold arms); the
        // snapshot no longer reads `a` or `b` since neither is a bare
        // result column.
        assert!(
            p.instructions
                .iter()
                .filter(|i| i.opcode == Opcode::Column && i.p1 == 0)
                .all(|i| i.p2 == 1),
            "{p:?}"
        );
    }

    #[test]
    fn covering_484_rowid_alias_read_keeps_the_table_lookup() {
        let mut schema = t_indexed_a();
        schema.rowid_alias = Some(1);
        let p = ok("SELECT count(*), b FROM t WHERE a > 5", &[schema]);
        assert!(has(&p, Opcode::SeekRowid), "{p:?}");
        assert!(has(&p, Opcode::Rowid), "{p:?}");
    }

    #[test]
    fn covering_484_star_result_reads_every_column_off_the_table() {
        let p = ok("SELECT count(*), * FROM t WHERE a > 5", &[t_indexed_a()]);
        assert!(has(&p, Opcode::SeekRowid), "{p:?}");
        assert_eq!(table_reads(&p), 2, "{p:?}");
    }

    #[test]
    fn covering_484_full_scan_fallback_prunes_dead_snapshot_columns() {
        let p = ok("SELECT count(*) FROM t WHERE b > 5", &[t_indexed_a()]);
        assert!(has(&p, Opcode::Rewind));
        // Only the WHERE's own `b` read remains on the table cursor.
        assert!(
            p.instructions
                .iter()
                .filter(|i| matches!(i.opcode, Opcode::Column | Opcode::Rowid) && i.p1 == 0)
                .all(|i| i.opcode == Opcode::Column && i.p2 == 1),
            "{p:?}"
        );
    }

    // ---------------------------------------------------------------------
    // aggregate_54 -- `try_compile_index_only_count`'s clause guard:
    // `having.is_some() || limit.is_some() || !order_by.is_empty()`.
    // Observable: the fast path emits `Opcode::Count`; the fallback scans.
    // ---------------------------------------------------------------------
    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_count_09980e36__v1_bare_count_star_takes_the_count_fast_path(
    ) {
        let p = ok("SELECT count(*) FROM t", &[t_indexed_a()]);
        assert!(has(&p, Opcode::Count));
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_count_09980e36__v2_having_falls_back_to_a_scan(
    ) {
        let p = ok(
            "SELECT count(*) FROM t HAVING count(*) > 0",
            &[t_indexed_a()],
        );
        assert!(!has(&p, Opcode::Count));
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_count_09980e36__v3_limit_falls_back_to_a_scan(
    ) {
        let p = ok("SELECT count(*) FROM t LIMIT 1", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::Count));
    }

    /// The `ORDER BY` leaf: `compile_select_scan` rejects "ORDER BY combined
    /// with an aggregate (no GROUP BY)" before this decision is reached, so
    /// the fast path is never taken -- observed as the rejection itself.
    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_count_09980e36__v4_order_by_never_reaches_the_count_fast_path(
    ) {
        // Since #597 the planner strips ORDER BY before the aggregate
        // runs, so the guard is checked on the function itself.
        let select = parsed("SELECT count(*) FROM t ORDER BY 1");
        assert!(super::find_index_only_count(&select, &t_indexed_a()).is_none());
        // ...and the query itself compiles: one row, nothing to sort.
        ok("SELECT count(*) FROM t ORDER BY 1", &[t_indexed_a()]);
    }

    // ---------------------------------------------------------------------
    // aggregate_66 -- the aggregate-shape guard of the same fast path:
    // `*distinct || !name == count || !args == Star`.
    // ---------------------------------------------------------------------
    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_count_6f016c2b__v1_count_star_matches_the_shape(
    ) {
        let p = ok("SELECT count(*) FROM t", &[t_indexed_a()]);
        assert!(has(&p, Opcode::Count));
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_count_6f016c2b__v2_count_distinct_is_not_index_only(
    ) {
        let p = ok("SELECT count(DISTINCT a) FROM t", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::Count));
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_count_6f016c2b__v3_other_function_name_is_not_a_count(
    ) {
        let p = ok("SELECT max(a) FROM t", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::Count));
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_count_6f016c2b__v4_count_of_a_column_is_not_count_star(
    ) {
        let p = ok("SELECT count(a) FROM t", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::Count));
    }

    // ---------------------------------------------------------------------
    // aggregate_198 -- `try_compile_index_only_sum`'s clause guard (WHERE /
    // HAVING / LIMIT / ORDER BY / GROUP BY). Observable: the fast path reads
    // only the index (root 5), never opening the table (root 2).
    // ---------------------------------------------------------------------
    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_sum_183395db__v1_bare_sum_reads_only_the_index(
    ) {
        let p = ok("SELECT sum(a) FROM t", &[t_indexed_a()]);
        assert!(index_only(&p), "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_sum_183395db__v2_where_opens_the_table() {
        let p = ok("SELECT sum(a) FROM t WHERE b > 1", &[t_indexed_a()]);
        assert!(opens(&p, 2), "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_sum_183395db__v3_having_opens_the_table()
    {
        let p = ok("SELECT sum(a) FROM t HAVING sum(a) > 1", &[t_indexed_a()]);
        assert!(opens(&p, 2), "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_sum_183395db__v4_limit_opens_the_table() {
        let p = ok("SELECT sum(a) FROM t LIMIT 1", &[t_indexed_a()]);
        assert!(opens(&p, 2), "{p:?}");
    }

    /// `ORDER BY` with an ungrouped aggregate is rejected upstream by
    /// `compile_select_scan`; the fast path is never consulted.
    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_sum_183395db__v5_order_by_never_reaches_the_sum_fast_path(
    ) {
        // Since #597 the planner strips ORDER BY before the aggregate
        // runs, so the guard is checked on the function itself.
        let select = parsed("SELECT sum(a) FROM t ORDER BY 1");
        assert!(super::find_index_only_sum(&select, &t_indexed_a()).is_none());
    }

    /// A `GROUP BY` routes to the grouped-scan branch of
    /// `compile_select_scan` before the ungrouped fast paths; the table is
    /// scanned (or index-walked in key order) and the aggregate accumulated
    /// per group rather than summed off the index alone.
    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_sum_183395db__v6_group_by_never_reaches_the_sum_fast_path(
    ) {
        let p = ok("SELECT b, sum(a) FROM t GROUP BY b", &[t_indexed_a()]);
        assert!(opens(&p, 2), "{p:?}");
    }

    // ---------------------------------------------------------------------
    // aggregate_218 -- the same fast path's function guard:
    // `*distinct || !(name == sum || name == avg)`.
    // ---------------------------------------------------------------------
    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_sum_dba1570c__v1_plain_sum_is_index_only()
    {
        let p = ok("SELECT sum(a) FROM t", &[t_indexed_a()]);
        assert!(index_only(&p), "{p:?}");
    }

    #[test]
    fn sum_distinct_opens_the_table() {
        let p = ok("SELECT sum(DISTINCT a) FROM t", &[t_indexed_a()]);
        assert!(opens(&p, 2), "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_find_index_only_sum_dba1570c__v2_count_is_neither_sum_nor_avg(
    ) {
        let p = ok("SELECT count(a) FROM t", &[t_indexed_a()]);
        assert!(!index_only(&p), "{p:?}");
    }

    // ---------------------------------------------------------------------
    // codegen_row_select_aggregate_group_by_index_ordering_d63afa68 -- `group_by_index_ordering`'s
    // `implicit_group || select.group_by.is_empty()`. Only reached from
    // `compile_select_scan`'s explicit-GROUP-BY branch (with
    // `implicit_group == false`) and from EQP (same), so `(false, false)` is
    // the one vector the code can produce; the other two leaves describe
    // the routing that keeps them unreachable. Observable: an index-ordered
    // GROUP BY needs no `SorterOpen`.
    // ---------------------------------------------------------------------
    #[test]
    fn mcdc__codegen_row_select_aggregate_group_by_index_ordering_d63afa68__v1_explicit_group_by_on_indexed_column_walks_the_index(
    ) {
        let p = ok("SELECT a, count(*) FROM t GROUP BY a", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::SorterOpen) && opens(&p, 5), "{p:?}");
    }

    /// `implicit_group == true` (an aggregate with no GROUP BY) never asks
    /// for index ordering: there is one group, nothing to order.
    #[test]
    fn mcdc__codegen_row_select_aggregate_group_by_index_ordering_d63afa68__v2_implicit_group_never_asks_for_index_ordering(
    ) {
        let p = ok("SELECT count(*) FROM t", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::SorterOpen) && !opens(&p, 5), "{p:?}");
    }

    /// `group_by.is_empty()` with no aggregate is a plain scan; the grouped
    /// branch (and with it this decision) is skipped entirely.
    #[test]
    fn mcdc__codegen_row_select_aggregate_group_by_index_ordering_d63afa68__v3_no_group_by_and_no_aggregate_is_a_plain_scan(
    ) {
        let p = ok("SELECT a FROM t", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::SorterOpen), "{p:?}");
    }

    // ---------------------------------------------------------------------
    // aggregate_1123 -- `select.where_clause.is_some() || schema.without_rowid`
    // (same function): either disqualifies the index-ordered GROUP BY.
    // ---------------------------------------------------------------------
    #[test]
    fn mcdc__codegen_row_select_aggregate_group_by_index_ordering_ae83a762__v1_no_where_on_a_rowid_table_is_index_ordered(
    ) {
        let p = ok("SELECT a, count(*) FROM t GROUP BY a", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::SorterOpen), "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_group_by_index_ordering_ae83a762__v2_where_clause_needs_a_sorter(
    ) {
        let p = ok(
            "SELECT a, count(*) FROM t WHERE b > 0 GROUP BY a",
            &[t_indexed_a()],
        );
        assert!(has(&p, Opcode::SorterOpen), "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_group_by_index_ordering_ae83a762__v3_without_rowid_table_needs_a_sorter(
    ) {
        let mut schema = t_indexed_a();
        schema.without_rowid = true;
        let p = ok("SELECT a, count(*) FROM t GROUP BY a", &[schema]);
        assert!(has(&p, Opcode::SorterOpen), "{p:?}");
    }

    // ---------------------------------------------------------------------
    // aggregate_940 -- `emit_reset_subroutine`'s `let Some(eph_cursor) =
    // agg.eph_cursor` (#409): only a `DISTINCT` aggregate slot reopens its
    // dedup cursor from the shared reset subroutine.
    // ---------------------------------------------------------------------
    #[test]
    fn mcdc__codegen_row_select_aggregate_emit_reset_subroutine_6ed41c5c__v1_a_plain_aggregate_slot_has_no_dedup_cursor_to_reopen(
    ) {
        let p = ok("SELECT a, count(*) FROM t GROUP BY a", &[t_indexed_a()]);
        assert!(!has(&p, Opcode::OpenEphemeral), "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_aggregate_emit_reset_subroutine_6ed41c5c__v2_a_distinct_aggregate_slot_reopens_its_dedup_cursor(
    ) {
        let p = ok(
            "SELECT a, count(DISTINCT b) FROM t GROUP BY a",
            &[t_indexed_a()],
        );
        assert!(has(&p, Opcode::OpenEphemeral), "{p:?}");
    }
}
