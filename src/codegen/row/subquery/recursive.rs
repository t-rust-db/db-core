// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Recursive common table expressions (#1077), run as sqlite3 runs them:
//! the non-recursive cores seed a queue; rows leave it one at a time, each
//! one is emitted and then read by the recursive cores, whose rows join
//! the queue. `UNION` never queues a row twice, `ORDER BY` turns the queue
//! into a priority queue, and `LIMIT`/`OFFSET` count the rows leaving it.
//! The loop is a coroutine: each emitted row yields to whoever reads the
//! CTE, so an outer `LIMIT` ends an endless recursion.
//!
//! CTE expansion ([`super::cte`]) marks the body
//! [`Recursion::Body`] and puts a [`Recursion::Queue`] subquery where a
//! recursive core names the CTE; that subquery is bound to a one-row
//! table holding the current row.

use super::from_clause::materialize_from_subquery;
use crate::codegen::row::select::window::select_has_window;
use crate::codegen::row::select::{
    arm_as_select, compile_limit_setup, emit_dedup_check, emit_limit_exit, emit_limit_guard,
    emit_offset_guard, recursive_queue_keys, select_has_aggregate, CodegenError,
};
use crate::codegen::row::{Emitter, Label, RegAlloc, Scope, TableSchema};
use crate::parser::ast::{
    CompoundOp, CompoundSelect, FromClause, Recursion, Select, TableRef, TableRefKind,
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

/// Opens the coroutine that fills `dest_cursor`: the code up to
/// [`end_coroutine`] runs only as far as that table is read.
pub(super) fn begin_coroutine(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    dest_cursor: i32,
) -> (i32, Label) {
    let coroutine = reg.alloc();
    let entry = i32::try_from(em.here())
        .unwrap_or(i32::MAX)
        .saturating_add(1);
    let after = em.new_label();
    let init = em.emit(Instruction::with_p4(
        Opcode::InitCoroutine,
        coroutine,
        0,
        entry,
        P4::Int(i64::from(dest_cursor)),
    ));
    em.patch_p2(init, after);
    (coroutine, after)
}

pub(super) fn end_coroutine(em: &mut Emitter, coroutine: i32, after: Label) {
    em.emit(Instruction::new(Opcode::EndCoroutine, coroutine, 0, 0));
    em.place(after);
}

/// Whether `select`'s FROM reads a recursive CTE, directly or through
/// further subqueries. Such a subquery has to be a coroutine itself:
/// read to its end, an endless one never ends.
pub(super) fn reads_recursive(select: &Select) -> bool {
    select.from.as_ref().is_some_and(|from| {
        std::iter::once(&from.first)
            .chain(from.joins.iter().map(|j| &j.table))
            .any(|item| match &item.kind {
                TableRefKind::Subquery(s) => s.recursion.is_some() || reads_recursive(s),
                _ => false,
            })
    })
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
    // The loop is a coroutine, as in sqlite3: it runs only as far as the
    // rows `dest_cursor`'s readers ask for.
    let (coroutine, after) = begin_coroutine(em, reg, dest_cursor);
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
    em.emit(Instruction::new(Opcode::Yield, coroutine, 0, 0));
    if let Some(limit) = &limit {
        emit_limit_exit(em, limit, done);
    }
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
    end_coroutine(em, coroutine, after);

    // Nothing materialized inside the loop outlives it: with an empty
    // queue that code never ran.
    reg.forget_ctes(mark);
    reg.cache_cte(body, dest_cursor, schema.clone());
    Ok(schema)
}
