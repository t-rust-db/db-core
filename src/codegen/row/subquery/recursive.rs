// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Recursive common table expressions (#1077), run as sqlite3 runs them:
//! the non-recursive cores seed a queue; rows leave it one at a time, each
//! one is emitted and then read by the recursive cores, whose rows join
//! the queue. `UNION` never queues a row twice, `ORDER BY` turns the queue
//! into a priority queue, and `LIMIT`/`OFFSET` count the rows leaving it.
//!
//! CTE expansion ([`super::cte`]) marks the body
//! [`Recursion::Body`] and puts a [`Recursion::Queue`] subquery where a
//! recursive core names the CTE; that subquery is bound to a one-row
//! table holding the current row.

use super::from_clause::materialize_from_subquery;
use crate::codegen::row::select::window::select_has_window;
use crate::codegen::row::select::{
    arm_as_select, compile_limit_setup, emit_dedup_check, emit_limit_guard, emit_offset_guard,
    recursive_queue_keys, select_has_aggregate, CodegenError,
};
use crate::codegen::row::{Emitter, RegAlloc, Scope, TableSchema};
use crate::parser::ast::{
    CompoundOp, CompoundSelect, Expr, ExprKind, FromClause, Limit, Literal, Recursion, Select,
    TableRef, TableRefKind, UnaryOp,
};
use crate::value::Collation;
use crate::vm::row::{Instruction, Opcode, P4};

/// The `FROM`/`JOIN` items of one core.
fn items(from: &Option<FromClause>) -> impl Iterator<Item = &TableRef> {
    from.iter()
        .flat_map(|f| std::iter::once(&f.first).chain(f.joins.iter().map(|j| &j.table)))
}

fn items_mut(from: &mut Option<FromClause>) -> impl Iterator<Item = &mut TableRef> {
    from.iter_mut()
        .flat_map(|f| std::iter::once(&mut f.first).chain(f.joins.iter_mut().map(|j| &mut j.table)))
}

/// Whether `item` is the CTE's own name: unqualified, so `main.t` stays
/// the real table.
fn names_cte(item: &TableRef, name: &str) -> bool {
    item.schema.is_none()
        && matches!(&item.kind, TableRefKind::Name(n) if n.eq_ignore_ascii_case(name))
}

/// A stand-in until [`finish_body`] knows the queue's columns.
fn placeholder(like: &Select) -> Select {
    Select {
        with_clause: None,
        distinct: None,
        columns: Vec::new(),
        from: None,
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        compound: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        scope: None,
        recursion: Some(Recursion::Queue),
        span: like.span,
    }
}

/// Finds where the CTE `name`'s body refers to itself and puts a
/// [`Recursion::Queue`] subquery there. Returns how many leading cores
/// don't, or `None` for a body that isn't recursive.
///
/// # Errors
///
/// sqlite3's refusals: a self-reference in the first core, in a
/// non-recursive core after a recursive one or behind `INTERSECT`/
/// `EXCEPT`; two in one core; aggregates or window functions.
pub(super) fn mark_self_references(
    query: &mut Select,
    name: &str,
) -> Result<Option<usize>, CodegenError> {
    let count = |from: &Option<FromClause>| items(from).filter(|i| names_cte(i, name)).count();
    let counts: Vec<usize> = std::iter::once(count(&query.from))
        .chain(query.compound.iter().map(|arm| count(&arm.from)))
        .collect();
    let Some(setup) = counts.iter().position(|&n| n > 0) else {
        return Ok(None);
    };
    let circular = || CodegenError::Rejected(format!("circular reference: {name}"));
    let Some(first_arm) = setup.checked_sub(1) else {
        return Err(circular());
    };
    let op = query
        .compound
        .get(first_arm)
        .map(|arm| arm.op)
        .filter(|op| matches!(op, CompoundOp::Union | CompoundOp::UnionAll))
        .ok_or_else(circular)?;
    for (arm, &refs) in query
        .compound
        .iter()
        .zip(counts.iter().skip(1))
        .skip(first_arm)
    {
        if refs == 0 || arm.op != op {
            return Err(circular());
        }
        if refs > 1 {
            return Err(CodegenError::Rejected(format!(
                "multiple references to recursive table: {name}"
            )));
        }
        check_recursive_core(arm)?;
    }
    let stand_in = placeholder(query);
    for arm in query.compound.iter_mut().skip(first_arm) {
        for item in items_mut(&mut arm.from).filter(|i| names_cte(i, name)) {
            item.alias.get_or_insert_with(|| name.to_string());
            item.kind = TableRefKind::Subquery(Box::new(stand_in.clone()));
        }
    }
    Ok(Some(setup))
}

fn check_recursive_core(arm: &CompoundSelect) -> Result<(), CodegenError> {
    let core = arm_as_select(arm);
    if select_has_aggregate(&core) || !core.group_by.is_empty() {
        return Err(CodegenError::Rejected(
            "recursive aggregate queries not supported".to_string(),
        ));
    }
    if select_has_window(&core) {
        return Err(CodegenError::Rejected(
            "cannot use window functions in recursive queries".to_string(),
        ));
    }
    Ok(())
}

/// Marks `query` as a recursive body and gives its queue subqueries the
/// first core, which names and types the CTE's columns.
pub(super) fn finish_body(query: &mut Select, setup: usize) {
    let mut row = query.clone();
    row.compound = Vec::new();
    row.order_by = Vec::new();
    row.limit = None;
    row.with_clause = None;
    row.recursion = Some(Recursion::Queue);
    for arm in &mut query.compound {
        for item in items_mut(&mut arm.from) {
            if let TableRefKind::Subquery(inner) = &mut item.kind {
                if inner.recursion == Some(Recursion::Queue) {
                    **inner = row.clone();
                }
            }
        }
    }
    query.recursion = Some(Recursion::Body { setup });
}

/// `SELECT ... FROM <recursive cte> LIMIT n` stops the recursion after
/// `n` rows, as in sqlite3, when nothing between the two can drop, add or
/// reorder rows. The CTE is materialized before the outer query runs, so
/// without this an endless one would never finish.
pub(crate) fn bound_by_outer_limit(select: &mut Select) {
    let integer = |expr: &Expr| match &expr.kind {
        ExprKind::Literal(Literal::Integer(n)) => Some(*n),
        ExprKind::Unary {
            op: UnaryOp::Minus,
            expr,
        } => match expr.kind {
            ExprKind::Literal(Literal::Integer(n)) => n.checked_neg(),
            _ => None,
        },
        _ => None,
    };
    let Some(limit) = &select.limit else {
        return;
    };
    let offset = match &limit.offset {
        Some(offset) => integer(offset),
        None => Some(0),
    };
    let (Some(count), Some(offset)) = (integer(&limit.limit), offset) else {
        return;
    };
    let span = limit.limit.span;
    let plain = select.where_clause.is_none()
        && select.group_by.is_empty()
        && select.having.is_none()
        && select.order_by.is_empty()
        && select.distinct.is_none()
        && select.compound.is_empty()
        && !select_has_aggregate(select)
        && !select_has_window(select);
    let Some(from) = select.from.as_mut().filter(|f| plain && f.joins.is_empty()) else {
        return;
    };
    if let TableRefKind::Subquery(body) = &mut from.first.kind {
        // The body's own `LIMIT -1 OFFSET k` bounds nothing: keep the `k`.
        let unbounded = body
            .limit
            .as_ref()
            .is_none_or(|own| integer(&own.limit).is_some_and(|n| n < 0));
        if matches!(body.recursion, Some(Recursion::Body { .. })) && unbounded {
            let total = count.saturating_add(offset.max(0));
            body.limit = Some(Limit {
                limit: Expr {
                    kind: ExprKind::Literal(Literal::Integer(total)),
                    span,
                },
                offset: body.limit.take().and_then(|own| own.offset),
            });
        }
    }
}

/// The registers and cursors the loop works with.
struct Queue {
    queue: i32,
    /// `ORDER BY`: the queue is a sorter rather than a table read in
    /// insertion order.
    sorted: bool,
    /// `UNION`: every row ever queued.
    seen: Option<i32>,
    collations: Vec<Collation>,
}

/// Allocates one register per column and returns the first.
fn block(reg: &mut RegAlloc, count: i32) -> i32 {
    let first = reg.peek();
    for _ in 0..count {
        reg.alloc();
    }
    first
}

fn read_columns(em: &mut Emitter, cursor: i32, first: i32, count: i32) {
    for i in 0..count {
        em.emit(Instruction::new(
            Opcode::Column,
            cursor,
            i,
            first.saturating_add(i),
        ));
    }
}

fn open_table(em: &mut Emitter, cursor: i32) {
    let mut open = Instruction::new(Opcode::OpenEphemeral, cursor, 0, 0);
    open.p5 = 1;
    em.emit(open);
}

fn append(em: &mut Emitter, reg: &mut RegAlloc, cursor: i32, first: i32, count: i32) {
    let rowid = reg.alloc();
    em.emit(Instruction::new(Opcode::Sequence, cursor, rowid, 0));
    let record = reg.alloc();
    em.emit(Instruction::new(Opcode::MakeRecord, first, count, record));
    em.emit(Instruction::new(Opcode::Insert, cursor, rowid, record));
}

/// Moves every row of the table at `source` into the queue.
fn enqueue(em: &mut Emitter, reg: &mut RegAlloc, q: &Queue, source: i32) {
    let count = i32::try_from(q.collations.len()).unwrap_or(0);
    let done = em.new_label();
    let top = em.new_label();
    let skip = em.new_label();
    let rewind = em.emit(Instruction::new(Opcode::Rewind, source, 0, 0));
    em.patch_p2(rewind, done);
    em.place(top);
    let first = block(reg, count);
    read_columns(em, source, first, count);
    if let Some(seen) = q.seen {
        emit_dedup_check(em, seen, first, q.collations.clone(), skip);
    }
    if q.sorted {
        let record = reg.alloc();
        em.emit(Instruction::new(Opcode::MakeRecord, first, count, record));
        em.emit(Instruction::new(Opcode::SorterInsert, q.queue, record, 0));
    } else {
        append(em, reg, q.queue, first, count);
    }
    em.place(skip);
    let next = em.emit(Instruction::new(Opcode::Next, source, 0, 0));
    em.patch_p2(next, top);
    em.place(done);
}

/// Materializes the recursive body `body` into `dest_cursor`.
pub(super) fn materialize_recursive(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    body: &Select,
    setup: usize,
    catalog: &[TableSchema],
    dest_cursor: i32,
) -> Result<TableSchema, CodegenError> {
    let mark = reg.cte_mark();

    let mut seed = body.clone();
    seed.recursion = None;
    seed.compound.truncate(setup.saturating_sub(1));
    seed.order_by = Vec::new();
    seed.limit = None;
    let seed_cursor = reg.alloc_cursor();
    let schema = materialize_from_subquery(em, reg, &seed, catalog, seed_cursor)?;
    let width = schema.columns.len();
    let count = i32::try_from(width).unwrap_or(0);

    let arms: Vec<&CompoundSelect> = body.compound.iter().skip(setup.saturating_sub(1)).collect();
    let keys = recursive_queue_keys(body, &schema)?;
    let union = arms.first().is_some_and(|arm| arm.op == CompoundOp::Union);
    let q = Queue {
        queue: reg.alloc_cursor(),
        sorted: !keys.is_empty(),
        seen: union.then(|| reg.alloc_cursor()),
        collations: schema.column_collations.clone(),
    };
    let current = reg.alloc_cursor();
    let pseudo = reg.alloc_cursor();

    open_table(em, dest_cursor);
    if q.sorted {
        em.emit(Instruction::with_p4(
            Opcode::SorterOpen,
            q.queue,
            0,
            0,
            P4::SortKey(keys),
        ));
    } else {
        open_table(em, q.queue);
    }
    if let Some(seen) = q.seen {
        em.emit(Instruction::new(Opcode::OpenEphemeral, seen, 0, 0));
    }
    let limit = compile_limit_setup(em, reg, &Scope::single(&schema, pseudo), body)?;
    enqueue(em, reg, &q, seed_cursor);

    let done = em.new_label();
    let top = em.new_label();
    let skip_row = em.new_label();
    let row = block(reg, count);
    if q.sorted {
        em.place(top);
        let sort = em.emit(Instruction::new(Opcode::SorterSort, q.queue, 0, 0));
        em.patch_p2(sort, done);
        let record = reg.alloc();
        em.emit(Instruction::new(Opcode::SorterData, q.queue, record, 0));
        em.emit(Instruction::new(Opcode::OpenPseudo, pseudo, record, 0));
        read_columns(em, pseudo, row, count);
        em.emit(Instruction::new(Opcode::Delete, q.queue, 0, 0));
    } else {
        let rewind = em.emit(Instruction::new(Opcode::Rewind, q.queue, 0, 0));
        em.patch_p2(rewind, done);
        em.place(top);
        read_columns(em, q.queue, row, count);
    }

    // A row skipped by OFFSET still recurses.
    if let Some(limit) = &limit {
        emit_offset_guard(em, limit, skip_row);
        emit_limit_guard(em, limit, done);
    }
    append(em, reg, dest_cursor, row, count);
    em.place(skip_row);

    open_table(em, current);
    append(em, reg, current, row, count);
    for arm in arms {
        let core = arm_as_select(arm);
        let before_arm = reg.cte_mark();
        for item in items(&core.from) {
            if let TableRefKind::Subquery(inner) = &item.kind {
                if inner.recursion == Some(Recursion::Queue) {
                    reg.bind_queue_row(inner, current, schema.clone());
                }
            }
        }
        let out = reg.alloc_cursor();
        let found = materialize_from_subquery(em, reg, &core, catalog, out)?
            .columns
            .len();
        reg.forget_ctes(before_arm);
        if found != width {
            return Err(CodegenError::CompoundColumnMismatch {
                expected: width,
                found,
            });
        }
        enqueue(em, reg, &q, out);
    }

    if q.sorted {
        let again = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
        em.patch_p2(again, top);
    } else {
        let next = em.emit(Instruction::new(Opcode::Next, q.queue, 0, 0));
        em.patch_p2(next, top);
    }
    em.place(done);

    // Nothing materialized inside the loop outlives it: with an empty
    // queue that code never ran.
    reg.forget_ctes(mark);
    reg.cache_cte(body, dest_cursor, schema.clone());
    Ok(schema)
}
