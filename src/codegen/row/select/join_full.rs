// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
use super::aggregate::{compile_joined_grouped_scan, select_has_aggregate};
use super::eqp::table_binding_name;
use super::join_access::{
    compile_join_order_by_sort_keys, compile_joined_computed_results, emit_full_joined_row,
    emit_joined_pseudo_projection, record_computed_offsets, resolve_join_order_by, JoinOrderPlan,
};
use super::joins::{emit_join_final_row, resolve_join_constraint};
use super::limit_scan::{compile_limit_setup, emit_limit_guard, emit_offset_guard};
use super::*;
use crate::codegen::row::index_maintenance::valid_table_root_page;
use crate::codegen::row::record_width;
/// What the two passes of a `FULL JOIN` need besides its tables.
pub(super) struct FullScan {
    constraint: Option<Expr>,
    /// The ephemeral index of the `B` rowids pass 1 matched.
    matched_cursor: i32,
}

/// Runs the two passes of a `FULL JOIN` over its open tables, calling
/// `emit_row` with the scope of each joined row, one side `NULL` where it
/// matched nothing.
pub(super) fn scan_full_join<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    bindings: &[TableBinding],
    dedup_star: &[std::collections::HashSet<String>],
    full_catalog: &[TableSchema],
    scan: &FullScan,
    emit_row: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, &Scope) -> Result<(), CodegenError>,
{
    em.emit(Instruction::new(
        Opcode::OpenEphemeral,
        scan.matched_cursor,
        0,
        0,
    ));
    let (Some(a_cursor), Some(b_cursor)) = (
        bindings.first().map(|b| b.cursor),
        bindings.get(1).map(|b| b.cursor),
    ) else {
        return Err(CodegenError::Internal {
            reason: "FULL JOIN needs two tables".to_string(),
        });
    };
    let matched = reg.alloc();

    // Pass 1: `A LEFT JOIN B ON cond`, instrumented to record every
    // matched `B` rowid.
    let a_rewind_end = em.new_label();
    let a_rewind = em.emit(Instruction::new(Opcode::Rewind, a_cursor, 0, 0));
    em.patch_p2(a_rewind, a_rewind_end);
    let a_loop = em.new_label();
    em.place(a_loop);

    em.emit(Instruction::new(Opcode::Integer, 0, matched, 0));

    let b_rewind_end = em.new_label();
    let b_rewind = em.emit(Instruction::new(Opcode::Rewind, b_cursor, 0, 0));
    em.patch_p2(b_rewind, b_rewind_end);
    let b_loop = em.new_label();
    em.place(b_loop);

    let b_skip = em.new_label();
    let match_scope = Scope {
        tables: bindings.to_vec(),
        catalog: std::rc::Rc::from(full_catalog),
        outer: None,
        dedup_star: dedup_star.to_vec(),
        ..Scope::default()
    };
    if let Some(c) = &scan.constraint {
        compile_cond(
            em,
            reg,
            &match_scope,
            c,
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(b_skip)),
        )?;
    }
    em.emit(Instruction::new(Opcode::Integer, 1, matched, 0));
    let rowid_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Rowid, b_cursor, rowid_reg, 0));
    em.emit(Instruction::with_p4(
        Opcode::IdxInsert,
        scan.matched_cursor,
        rowid_reg,
        0,
        P4::Int(1),
    ));
    emit_row(em, reg, &match_scope)?;
    em.place(b_skip);
    let b_next = em.emit(Instruction::new(Opcode::Next, b_cursor, 0, 0));
    em.patch_p2(b_next, b_loop);
    em.place(b_rewind_end);

    let do_null = em.new_label();
    let after_null = em.new_label();
    let addr = em.emit(Instruction::new(Opcode::IfNot, matched, 0, 0));
    em.patch_p2(addr, do_null);
    em.goto(after_null);
    em.place(do_null);
    let mut b_null_bindings = bindings.to_vec();
    if let Some(b) = b_null_bindings.get_mut(1) {
        b.forced_null = true;
    }
    let b_null_scope = Scope {
        tables: b_null_bindings,
        catalog: std::rc::Rc::from(full_catalog),
        outer: None,
        dedup_star: dedup_star.to_vec(),
        ..Scope::default()
    };
    emit_row(em, reg, &b_null_scope)?;
    em.place(after_null);

    let a_next = em.emit(Instruction::new(Opcode::Next, a_cursor, 0, 0));
    em.patch_p2(a_next, a_loop);
    em.place(a_rewind_end);

    // Pass 2: one `A`-nulled row for every `B` rowid pass 1 never
    // recorded.
    let b2_rewind_end = em.new_label();
    let b2_rewind = em.emit(Instruction::new(Opcode::Rewind, b_cursor, 0, 0));
    em.patch_p2(b2_rewind, b2_rewind_end);
    let b2_loop = em.new_label();
    em.place(b2_loop);
    let b2_skip = em.new_label();
    let rowid2_reg = reg.alloc();
    em.emit(Instruction::new(Opcode::Rowid, b_cursor, rowid2_reg, 0));
    let found_addr = em.emit(Instruction::with_p4(
        Opcode::Found,
        scan.matched_cursor,
        0,
        rowid2_reg,
        P4::Int(1),
    ));
    em.patch_p2(found_addr, b2_skip);
    let mut a_null_bindings = bindings.to_vec();
    if let Some(a) = a_null_bindings.get_mut(0) {
        a.forced_null = true;
    }
    let a_null_scope = Scope {
        tables: a_null_bindings,
        catalog: std::rc::Rc::from(full_catalog),
        outer: None,
        dedup_star: dedup_star.to_vec(),
        ..Scope::default()
    };
    emit_row(em, reg, &a_null_scope)?;
    em.place(b2_skip);
    let b2_next = em.emit(Instruction::new(Opcode::Next, b_cursor, 0, 0));
    em.patch_p2(b2_next, b2_loop);
    em.place(b2_rewind_end);
    Ok(())
}

/// #250: `A FULL JOIN B ON cond` (or `USING (...)`/`NATURAL`),
/// restricted to the two-table case — `compile_select_joined` only
/// calls this when `FULL` is the sole join in the `FROM` clause; any
/// other shape (a `FULL JOIN` combined with another join) is rejected
/// there with a clean `Unsupported` error instead.
///
/// `A FULL JOIN B ON cond` is exactly `(A LEFT JOIN B ON cond)` rows,
/// plus any row of `B` matched by no row of `A` at all (null-extended
/// on `A`'s side instead). This is *not* simply `A LEFT JOIN B` unioned
/// with `B LEFT JOIN A` — that would double-count every matched pair —
/// so pass 1 runs the ordinary two-table LEFT JOIN nested loop
/// (mirroring the shape [`compile_join_level`] emits for a plain LEFT
/// JOIN), additionally recording every matched `B` rowid into an
/// ephemeral index the moment `cond` passes (mirroring
/// `emit_distinct_guard`'s `OpenEphemeral`/`Found`/`IdxInsert` dedup
/// mechanism, keyed by `B`'s rowid instead of a result-row tuple); pass
/// 2 then re-scans `B` and emits one `A`-nulled row for every `B`
/// rowid pass 1 never recorded. `WHERE`/`LIMIT`/`OFFSET` apply
/// identically at all three emission points via
/// [`emit_join_final_row`].
///
/// #288: `ORDER BY` and `DISTINCT` are each independently supported on
/// top of this two-pass shape now. `DISTINCT` (no `ORDER BY`) just
/// threads a `distinct_cursor` through the same three
/// [`emit_join_final_row`] call sites — identical to how the ordinary
/// join tree's `DISTINCT` support works, since that function already
/// accepts one. `ORDER BY` instead routes all three emission points
/// through [`emit_full_join_sort_row`], which buffers the full joined
/// row (every column of both tables, `WHERE`-filtered but pre-
/// `LIMIT`/`DISTINCT`) into a sorter cursor — mirroring
/// [`super::join_access::compile_joined_sorted_scan`]'s pass 1/pass 2
/// split for the ordinary join tree. Once both FULL JOIN passes finish,
/// a fourth pass drains the sorter and re-projects `select`'s result
/// columns from the sorted, flat pseudo-record, applying `LIMIT`/
/// `OFFSET` there (post-sort, matching SQLite's own pipeline order).
/// `ORDER BY` and `DISTINCT` combined stay rejected — `compile_select_joined`
/// turns that away before ever reaching this function.
/// The cursors and patch address a `FULL JOIN` with `ORDER BY` allocates
/// up front, present exactly when the query has an ORDER BY.
struct FullJoinSort {
    sort_cursor: i32,
    pseudo_cursor: i32,
    open_addr: usize,
}

pub(super) fn compile_full_join_two_table(
    select: &Select,
    schemas: &[TableSchema],
    full_catalog: &[TableSchema],
    from: &FromClause,
    stats_by_table: &std::collections::HashMap<String, crate::codegen::row::planner::Stats>,
) -> Result<Program, CodegenError> {
    let table_refs: Vec<&TableRef> = std::iter::once(&from.first)
        .chain(from.joins.iter().map(|j| &j.table))
        .collect();

    let mut em = Emitter::new();
    em.enable_const_hoisting();
    let mut reg = RegAlloc::new();
    let init_addr = em.emit(Instruction::new(Opcode::Init, 0, 0, 0));
    let body_start = em.new_label();
    em.place(body_start);
    em.patch_p2(init_addr, body_start);

    let mut bindings = Vec::with_capacity(2);
    for (i, (table_ref, schema)) in table_refs.iter().zip(schemas.iter()).enumerate() {
        let cursor = i32::try_from(i).unwrap_or(0);
        let root_page = valid_table_root_page(schema)?;
        em.emit(Instruction::new(
            Opcode::OpenRead,
            cursor,
            root_page,
            schema.database_p3(),
        ));
        bindings.push(TableBinding {
            alias: table_ref.alias.clone(),
            name: table_binding_name(table_ref),
            schema: std::rc::Rc::new(schema.clone()),
            cursor,
            forced_null: false,
            stats: stats_by_table
                .get(&schema.name)
                .cloned()
                .unwrap_or_default(),
        });
    }
    let Some(join) = from.joins.first() else {
        return Err(CodegenError::Unsupported {
            reason: "FULL JOIN codegen only supports a single two-table FULL JOIN today"
                .to_string(),
        });
    };
    let out_of_range = || CodegenError::Unsupported {
        reason: "FULL JOIN codegen only supports a single two-table FULL JOIN today".to_string(),
    };
    let binding_a = bindings.first().cloned().ok_or_else(out_of_range)?;
    let binding_b = bindings.get(1).cloned().ok_or_else(out_of_range)?;

    let mut dedup_star: Vec<std::collections::HashSet<String>> =
        vec![std::collections::HashSet::new(); 2];
    let left = std::slice::from_ref(&binding_a);
    let constraint = resolve_join_constraint(join, left, &binding_b, 1, &mut dedup_star)?;
    if let Some(first) = dedup_star.first_mut() {
        first.insert(KEEPS_BOTH_SIDES.to_string());
    }

    let full_scope = Scope {
        tables: bindings.clone(),
        catalog: std::rc::Rc::from(full_catalog),
        outer: None,
        dedup_star: dedup_star.clone(),
        ..Scope::default()
    };

    // db-core#219 (carried over from db-core#208): `ORDER BY` and
    // `DISTINCT` combine -- the dedup then runs over the sorted output
    // (below), on cursor 5, past the sorter's own 3/4.
    let has_order_by = !select.order_by.is_empty();
    let has_distinct = matches!(select.distinct, Some(Distinctness::Distinct));
    let order_by_plans = if has_order_by {
        resolve_join_order_by(select, &full_scope)?
    } else {
        Vec::new()
    };

    // Cursors 0 and 1 are the tables, 2 the matched rowids of `B`.
    if !select.group_by.is_empty() || select_has_aggregate(select) {
        let end_label = em.new_label();
        let mut sink = |em: &mut Emitter, _reg: &mut RegAlloc, first: i32, count: i32| {
            em.emit(Instruction::new(Opcode::ResultRow, first, count, 0));
            Ok(())
        };
        compile_joined_grouped_scan(
            &mut em,
            &mut reg,
            select,
            &bindings,
            &bindings,
            &[0, 1],
            &[],
            &dedup_star,
            full_catalog,
            &full_scope,
            3,
            4,
            5,
            (!select.order_by.is_empty()).then_some((6, 7)),
            has_distinct.then_some(8),
            end_label,
            select.group_by.is_empty(),
            Some(&FullScan {
                constraint: constraint.clone(),
                matched_cursor: 2,
            }),
            &mut sink,
        )?;
        em.place(end_label);
        em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
        return Ok(em.finish());
    }

    let limit = compile_limit_setup(&mut em, &mut reg, &full_scope, select)?;

    // `distinct_cursor` (DISTINCT, no ORDER BY) and `sort_cursor`/
    // `pseudo_cursor` (ORDER BY) never coexist — rejected above — so
    // cursor 3 (and 4) are safely reused across either shape.
    let distinct_cursor = has_distinct.then_some(if has_order_by { 5 } else { 3 });
    if let Some(dc) = distinct_cursor {
        em.emit(Instruction::new(Opcode::OpenEphemeral, dc, 0, 0));
    }
    // The three ORDER BY resources travel together (db-core#232): one
    // `Option` matched once per use site, instead of three `Option`s each
    // `unwrap_or(0)`ed -- a default that would have aimed the sorter at
    // table cursor 0 and patched instruction 0's P4.
    let sort = has_order_by.then(|| FullJoinSort {
        sort_cursor: 3,
        pseudo_cursor: 4,
        open_addr: em.emit(Instruction::with_p4(Opcode::SorterOpen, 3, 0, 0, P4::None)),
    });
    // #937: each emission point's computed-result offsets (all equal).
    let mut computed: Option<Vec<usize>> = None;

    let end_label = em.new_label();
    let mut sink = |em: &mut Emitter, _reg: &mut RegAlloc, first: i32, count: i32| {
        em.emit(Instruction::new(Opcode::ResultRow, first, count, 0));
        Ok(())
    };

    let scan = FullScan {
        constraint: constraint.clone(),
        matched_cursor: 2,
    };
    scan_full_join(
        &mut em,
        &mut reg,
        &bindings,
        &dedup_star,
        full_catalog,
        &scan,
        &mut |em, reg, scope| {
            if let Some(sort) = &sort {
                emit_full_join_sort_row(
                    em,
                    reg,
                    select,
                    scope,
                    sort.sort_cursor,
                    sort.open_addr,
                    &order_by_plans,
                    Some(&mut computed),
                )
            } else {
                emit_join_final_row(
                    em,
                    reg,
                    select,
                    scope,
                    end_label,
                    limit.as_ref(),
                    distinct_cursor,
                    &mut sink,
                )
            }
        },
    )?;

    // #288: once both passes have finished buffering every candidate
    // row into the sorter, drain it in sorted order and re-project
    // `select`'s result columns from the flat pseudo-record — applying
    // `LIMIT`/`OFFSET` here (post-sort), mirroring
    // `compile_joined_sorted_scan`'s own pass 2 for the ordinary join
    // tree.
    if let Some(sort) = &sort {
        let sort_cursor = sort.sort_cursor;
        let pseudo_cursor = sort.pseudo_cursor;
        let sort_addr = em.emit(Instruction::new(Opcode::SorterSort, sort_cursor, 0, 0));
        em.patch_p2(sort_addr, end_label);

        let sorted_loop = em.new_label();
        em.place(sorted_loop);
        let sorter_data_reg = reg.alloc();
        em.emit(Instruction::new(
            Opcode::SorterData,
            sort_cursor,
            sorter_data_reg,
            0,
        ));
        em.emit(Instruction::new(
            Opcode::OpenPseudo,
            pseudo_cursor,
            sorter_data_reg,
            0,
        ));

        let row_skip = em.new_label();
        let (first, count) = emit_joined_pseudo_projection(
            &mut em,
            &mut reg,
            select,
            &full_scope,
            pseudo_cursor,
            computed.as_deref().unwrap_or_default(),
        )?;
        if let Some(distinct_cursor) = distinct_cursor {
            // #613: each column under its collation.
            let collations = super::projection::joined_result_collations(
                select,
                &full_scope,
                &full_scope.dedup_star,
            );
            super::projection::emit_dedup_check(
                &mut em,
                distinct_cursor,
                first,
                collations,
                row_skip,
            );
        }
        if let Some(limit) = &limit {
            emit_offset_guard(&mut em, limit, row_skip);
        }
        if let Some(limit) = &limit {
            emit_limit_guard(&mut em, limit, end_label);
        }
        sink(&mut em, &mut reg, first, i32::try_from(count).unwrap_or(0))?;

        em.place(row_skip);
        let sorted_next = em.emit(Instruction::new(Opcode::SorterNext, sort_cursor, 0, 0));
        em.patch_p2(sorted_next, sorted_loop);
    }

    em.place(end_label);
    em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    Ok(em.finish())
}

/// #288: `ORDER BY` combined with a `FULL JOIN` — buffers one candidate
/// row (`WHERE`-filtered, pre-`LIMIT`/`DISTINCT`) into `sort_cursor`
/// instead of emitting it directly, mirroring
/// [`super::join_access::compile_join_level_for_sort`]'s innermost
/// emission for the ordinary join tree. Called at all three of
/// [`compile_full_join_two_table`]'s emission points (matched,
/// left-nulled, right-unmatched) — `scope` already reflects each
/// branch's forced-null bindings, exactly like
/// [`emit_join_final_row`]'s own three call sites. The `SorterOpen`'s
/// sort-key descriptor is identical across all three (same buffered-row
/// layout regardless of which side is null-extended), so it's patched
/// only once via `patched`.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_full_join_sort_row(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    scope: &Scope,
    sort_cursor: i32,
    sorter_open_addr: usize,
    order_by_plans: &[JoinOrderPlan],
    computed: Option<&mut Option<Vec<usize>>>,
) -> Result<(), CodegenError> {
    let row_skip = em.new_label();
    if let Some(where_expr) = &select.where_clause {
        compile_cond(
            em,
            reg,
            scope,
            where_expr,
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(row_skip)),
        )?;
    }
    let Some(first) = emit_full_joined_row(em, reg, scope, None)? else {
        em.place(row_skip);
        return Ok(());
    };
    let sort_keys = compile_join_order_by_sort_keys(em, reg, scope, order_by_plans, first)?;
    em.patch_p4(sorter_open_addr, P4::SortKey(sort_keys));
    // The grouped path (`None`) projects from its aggregates after
    // grouping, never per buffered row.
    if let Some(computed) = computed {
        let offsets = compile_joined_computed_results(em, reg, scope, select, first)?;
        record_computed_offsets(computed, offsets)?;
    }
    let count = record_width(reg.peek(), first)?;
    let record_reg = reg.alloc();
    em.emit(Instruction::new(
        Opcode::MakeRecord,
        first,
        i32::try_from(count).unwrap_or(0),
        record_reg,
    ));
    em.emit(Instruction::new(
        Opcode::SorterInsert,
        sort_cursor,
        record_reg,
        0,
    ));
    em.place(row_skip);
    Ok(())
}
