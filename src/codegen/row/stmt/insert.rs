// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `Insert` AST -> `Program` compilation (#195): builds on #194's write
//! opcodes (`NewRowid`/`MakeRecord`/`Insert`/`Delete`) plus constraint
//! checks (NOT NULL, PRIMARY KEY/rowid, CHECK, DEFAULT). `TableSchema`
//! is deliberately naive (see `src/schema/ddl_reader.rs`, spec
//! 002 Requirement 5 — the minimal DDL reader must not depend on the
//! full parser) and doesn't store constraint info structurally, so
//! this module recovers it by parsing `schema.sql` with the real
//! parser — but only once per distinct DDL text: [`cached_create_table`]
//! memoizes the parsed `CreateTable` in a process-wide, content-addressed
//! cache (#643), so a schema reused across many INSERT/UPDATE compiles
//! (e.g. `exec.rs`'s multi-statement script mode) only pays the
//! tokenize+parse cost once. Measured in isolation this reparse costs
//! ~5µs — negligible next to the ~14ms/iter of I/O-dominated execution
//! `tests/performance/crud.rs`'s `insert_single`/`update_pk` benchmarks
//! spend most of their time on (and that bench compiles the program once
//! outside its timed loop besides), so this cache doesn't move those
//! numbers; it's still correct and worth having for repeated-compile
//! workloads.
//!
//! Secondary indexes are maintained on every row (#196): each index on
//! the table gets its own write cursor, and once a row is inserted the
//! table cursor is `SeekRowid`'d back onto it so the index key can be
//! read back via `Column`/`Rowid` and written via `IdxInsert` (see
//! `index_maintenance`).
//!
//! `InsertSource::Select` (#208) drives `select.rs`'s
//! `compile_select_scan` — the same scan/filter/project/ORDER BY/
//! DISTINCT/LIMIT machinery `compile_select` uses — with a `sink` that
//! feeds each projected row's registers into [`compile_row`] instead of
//! emitting `ResultRow`. `compile_row` itself is source-agnostic: its
//! per-column value comes from a `column_at(pos)` closure that either
//! hands back a literal-or-computed `Expr` (`VALUES`/`DEFAULT VALUES`)
//! or a [`ColumnSource::Reg`] already populated by the SELECT scan,
//! since every constraint check downstream of "the value is in
//! register `r`" (NOT NULL, CHECK, `MakeRecord`/`Insert`, index
//! maintenance) doesn't care how `r` was populated. The SELECT's
//! source-table scan gets its own cursor numbers (via
//! `select::ScanCursors`), offset above this module's target-table/
//! index cursors, so the two scans never collide within the same
//! program.
//!
//! UNIQUE constraints on non-rowid columns (#207) are enforced against
//! every index in `schema.indexes` with `unique: true`: `emit_unique_check`
//! probes the candidate row via the new `Opcode::NoConflict` real-index
//! seek+branch primitive (`src/vdbe/cursor.rs`, built on
//! `IndexCursor::seek`) and dispatches `ON CONFLICT` the same way
//! `emit_pk_conflict` does for the rowid-PK case. A `PRIMARY KEY`/
//! `UNIQUE` constraint is such an index too: `CREATE TABLE` creates its
//! `sqlite_autoindex_<table>_<n>` entry and the catalog reads sqlite3's
//! back (#694), so it is enforced like any `CREATE UNIQUE INDEX`. A
//! `NULL` in any key column never conflicts, and a `NOCASE`/`RTRIM` key
//! compares by its collation (`index_maintenance::probe_key`).
//!
//! Known simplifications (deferred to follow-up tickets, not chased
//! here):
//! - `InsertSource::Select` does not compile (`VALUES`/`DEFAULT VALUES`
//!   only) — filed separately from #195.
//! - An index with a `DESC` column is rejected outright
//!   (`CodegenError::Unsupported`), not silently mis-keyed — see
//!   `index_maintenance`.
//! - `WITHOUT ROWID` tables are rejected (`Unsupported`) — the
//!   rowid-based insert/seek machinery this module uses doesn't apply.
//! - `ON CONFLICT ROLLBACK`/`FAIL` both compile identically to `ABORT`
//!   (a single `Halt`) — there's no per-transaction/per-statement
//!   partial-rollback machinery at the VDBE layer to distinguish them.
//! - A `CHECK` expression that references the rowid-alias
//!   (`INTEGER PRIMARY KEY`) column sees `NULL` for it, not the row's
//!   actual (about-to-be-assigned) rowid — the on-disk record always
//!   stores `NULL` there (matching stock SQLite), and the pseudo-cursor
//!   `CHECK` evaluates against is built from that same record.
//! - A `NOT NULL` column's `DEFAULT` expression is only substituted for an
//!   explicit `NULL` under `OR REPLACE` when that `NULL` is a literal
//!   in the `INSERT` statement itself; a parameter/expression that
//!   merely evaluates to `NULL` at runtime is not distinguished from
//!   an ordinary `NOT NULL` violation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use super::returning::emit_returning_written;
use crate::codegen::row::expr::{column_index, compile_cond, compile_value};
use crate::codegen::row::first_reg;
use crate::codegen::row::index_maintenance::{
    emit_index_key_ops, emit_index_key_ops_from_regs, open_index_cursors, refuse_partial_index,
    valid_table_root_page,
};
use crate::codegen::row::select::{
    compile_select_compound_scan, compile_select_joined_scan, compile_select_scan,
    select_result_column_count, select_result_column_count_joined, CodegenError, ScanCursors,
};
use crate::codegen::row::TableSchema;
use crate::codegen::row::{CondTargets, Emitter, Label, NullTarget, RegAlloc, Target};
use crate::parser::ast::{
    ColumnConstraint, ConflictAction, CreateTable, DefaultValue, Expr, ExprKind, FromClause,
    FunctionArgs, Insert, InsertSource, JoinConstraint, Literal, ResultColumn, Select,
    TableConstraint, TableRef, TableRefKind, UpsertAction,
};
use crate::parser::row::error::ParseOutcome;
use crate::parser::row::parse_create_table;
use crate::vm::row::{
    affinity_of, Instruction, Opcode, Program, OPFLAG_LASTROWID, OPFLAG_NCHANGE, OPFLAG_REPLACED,
    P4,
};

/// Process-wide cache of parsed `CREATE TABLE` DDL, keyed by the exact
/// `schema.sql` text — content-addressed, since the parse result depends
/// only on that text. Populated by [`cached_create_table`], the shared
/// entry point `compile_insert`/`compile_update_with_catalog` use instead
/// of calling `parse_create_table` directly (#643). Unbounded: a process
/// with many distinct, short-lived `CREATE TABLE` texts (e.g. repeated
/// create/drop of differently-named tables) will grow this map without
/// eviction, the same tradeoff `src/vfs/shm.rs`'s `SHM_FILES` cache makes.
static CREATE_TABLE_CACHE: OnceLock<Mutex<HashMap<String, Arc<CreateTable>>>> = OnceLock::new();

/// Parses `schema.sql` into a [`CreateTable`], reusing a cached parse for
/// the same DDL text instead of re-tokenizing/re-parsing it on every call
/// (#643 — this ran once per INSERT/UPDATE compile, i.e. once per
/// single-row statement).
pub(crate) fn cached_create_table(schema: &TableSchema) -> Result<Arc<CreateTable>, CodegenError> {
    let cache = CREATE_TABLE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(create) = cache.get(&schema.sql) {
        return Ok(create.clone());
    }

    let create = match parse_create_table(&schema.sql) {
        ParseOutcome::Accepted(create) => Arc::new(*create),
        ParseOutcome::Unsupported { message, .. } | ParseOutcome::Invalid { message, .. } => {
            return Err(CodegenError::Unsupported {
                reason: format!("could not recover constraints from schema DDL: {message}"),
            })
        }
    };

    cache.insert(schema.sql.clone(), create.clone());
    Ok(create)
}

const TABLE_CURSOR: i32 = 0;
const CHECK_CURSOR: i32 = 1;
const FIRST_INDEX_CURSOR: i32 = 2;

// SQLite's own extended result codes (sqlite3.h) — nothing in this
// codebase defines these yet (grep turns up nothing), so they're
// introduced here rather than borrowed from an existing constant.
pub(crate) const SQLITE_CONSTRAINT_NOTNULL: i32 = 1299;
pub(crate) const SQLITE_CONSTRAINT_PRIMARYKEY: i32 = 1555;
pub(crate) const SQLITE_CONSTRAINT_CHECK: i32 = 275;
// #207: non-rowid UNIQUE violation, enforced via the new `NoConflict`
// real-index seek+branch primitive (`src/vdbe/cursor.rs::no_conflict`).
pub(crate) const SQLITE_CONSTRAINT_UNIQUE: i32 = 2067;

#[derive(Debug, Default)]
pub(crate) struct ColumnPlan {
    pub(crate) not_null: bool,
    pub(crate) default: Option<Expr>,
    /// Each `CHECK` on this column with the label sqlite3 names it by in
    /// `CHECK constraint failed: <label>` (#503) -- see [`check_label`].
    pub(crate) checks: Vec<(Expr, String)>,
}

/// The name sqlite3 gives a `CHECK` constraint in its violation message
/// (#503): the declared `CONSTRAINT name` when there is one, otherwise
/// the source text between the parentheses, trimmed -- sliced from the
/// table's stored DDL (`schema.sql`, the text `cached_create_table`
/// parsed, so `body`'s offsets index it directly). Falls back to the
/// table name if the span does not fit the DDL, which cannot happen for
/// a schema read from the file but keeps a hand-built `TableSchema`
/// from panicking.
pub(crate) fn check_label(
    schema: &TableSchema,
    name: Option<&str>,
    body: crate::parser::Span,
) -> String {
    if let Some(name) = name {
        return name.to_string();
    }
    let start = body.offset as usize;
    let end = start.saturating_add(body.len as usize);
    schema
        .sql
        .get(start..end)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| schema.name.clone(), str::to_string)
}

fn is_null_literal(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Literal(Literal::Null))
}

/// A single column's value, from wherever `compile_row` was told to get
/// it: a literal-or-computed `Expr` it must still compile itself
/// (`VALUES`/`DEFAULT VALUES`), or a register a `SELECT` scan already
/// populated (#208) — the latter is never statically known to be a
/// `NULL` literal, since its value isn't known until runtime. Owns its
/// `Expr` (rather than borrowing it) so this type carries no lifetime
/// parameter, per this codebase's qualified-subset gate (`make
/// mvl-limit`) — `Expr` is cheap enough to clone (used the same way
/// throughout `insert.rs`/`select.rs` already, e.g. `ColumnPlan`'s own
/// `checks: Vec<Expr>`).
#[derive(Debug, Clone)]
enum ColumnSource {
    Expr(Expr),
    Reg(i32),
}

/// Resolves a column's value into a *freshly allocated* register,
/// mirroring `compile_value`'s own contract: every column in
/// `compile_row`'s Pass 2 must bump-allocate exactly one new register,
/// so `col_regs` stays the contiguous run `MakeRecord` requires. A
/// `SELECT`-sourced register (`ColumnSource::Reg`) is therefore never
/// returned verbatim — it's copied (`Opcode::Copy`, #208) into a new
/// register instead, since it may sit anywhere in the scan's own
/// register layout (reordered by an explicit target column list,
/// interleaved with other columns, etc.), not necessarily where this
/// column needs to land.
fn compile_column_source(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    cursor: i32,
    source: &ColumnSource,
) -> Result<i32, CodegenError> {
    match source {
        ColumnSource::Expr(expr) => compile_value(
            em,
            reg,
            &crate::codegen::row::Scope::single(schema, cursor),
            expr,
        ),
        ColumnSource::Reg(src) => {
            let dest = reg.alloc();
            em.emit(Instruction::new(Opcode::Copy, *src, dest, 0));
            Ok(dest)
        }
    }
}

/// Returns `regs` unchanged when it is already one ascending contiguous
/// run, else `Copy`s every value into a freshly allocated block of the
/// same length and returns that block (#497). See the call in
/// [`compile_insert`] for why the run can be broken.
fn stage_contiguous(em: &mut Emitter, reg: &mut RegAlloc, regs: Vec<i32>) -> Vec<i32> {
    let contiguous = regs
        .windows(2)
        .all(|w| w.get(1).copied() == w.first().and_then(|r| r.checked_add(1)));
    if contiguous {
        return regs;
    }
    let block: Vec<i32> = regs.iter().map(|_| reg.alloc()).collect();
    for (&src, &dest) in regs.iter().zip(&block) {
        em.emit(Instruction::new(Opcode::Copy, src, dest, 0));
    }
    block
}

/// Emits `NewRowid` for `schema`'s table cursor into register `dest`.
/// When `is_autoincrement`, sets `P5`/`P4` so the opcode also
/// consults/bumps `sqlite_sequence` (see `NewRowid`'s own doc in
/// `src/vdbe/cursor.rs`) — without this, `INTEGER PRIMARY KEY
/// AUTOINCREMENT` compiled identically to a plain rowid alias and could
/// reuse a rowid after every row referencing it was deleted.
fn emit_new_rowid(em: &mut Emitter, dest: i32, schema: &TableSchema, is_autoincrement: bool) {
    if is_autoincrement {
        let mut instr = Instruction::with_p4(
            Opcode::NewRowid,
            TABLE_CURSOR,
            dest,
            0,
            P4::Str(schema.name.clone()),
        );
        instr.p5 = 1;
        em.emit(instr);
    } else {
        em.emit(Instruction::new(Opcode::NewRowid, TABLE_CURSOR, dest, 0));
    }
}

/// Compiles `insert` against `schema` (the resolved target table) into
/// a `Program`. `select_schemas` is only consulted when `insert.source`
/// is `InsertSource::Select` — it's the resolved schema for every table
/// in that `SELECT`'s `FROM` clause, one per table in `FROM`-clause
/// order (the first table, then each `JOIN`'s table, #208/#250); pass
/// `None` if the caller couldn't resolve it (or `insert.source` isn't
/// `Select`). A single-element slice is the pre-#250 single-table case;
/// more than one element means the `SELECT` has a JOIN.
///
/// A subquery in that `SELECT` resolves its own `FROM` against
/// `select_schemas` alone here; [`compile_insert_with_catalog`] takes the
/// database's full catalog instead.
pub fn compile_insert(
    insert: &Insert,
    schema: &TableSchema,
    select_schemas: Option<&[TableSchema]>,
) -> Result<Program, CodegenError> {
    compile_insert_with_catalog(
        insert,
        schema,
        select_schemas,
        &[],
        select_schemas.unwrap_or_default(),
    )
}

/// [`compile_insert`] with the database's full `catalog` (#937): a
/// subquery in an `INSERT ... SELECT` (scalar, `IN`, `EXISTS`, or a
/// subquery in a joined `FROM`) may read a table that is not among the
/// `SELECT`'s own `FROM` tables. `arm_schemas` holds a compound
/// source's arm tables, one per `UNION`/`UNION ALL` arm (#939).
pub(crate) fn compile_insert_with_catalog(
    insert: &Insert,
    schema: &TableSchema,
    select_schemas: Option<&[TableSchema]>,
    arm_schemas: &[TableSchema],
    catalog: &[TableSchema],
) -> Result<Program, CodegenError> {
    // A `WITHOUT ROWID` table is written by key (#722): no rowid, no
    // rowid-keyed upsert, and a source scan must not read the b-tree it is
    // inserting into (a split under a live scan would move rows it has yet
    // to reach).
    refuse_partial_index(schema)?;
    let without_rowid_key = if schema.without_rowid {
        if !insert.upsert.is_empty() {
            return Err(CodegenError::Unsupported {
                reason: "INSERT ... ON CONFLICT on a WITHOUT ROWID table isn't supported yet"
                    .to_string(),
            });
        }
        if select_schemas
            .unwrap_or_default()
            .iter()
            .any(|source| source.name.eq_ignore_ascii_case(&schema.name))
        {
            return Err(CodegenError::Unsupported {
                reason: format!(
                    "INSERT ... SELECT from WITHOUT ROWID table {0} into itself isn't supported yet",
                    schema.name
                ),
            });
        }
        Some(super::without_rowid::writable_key(schema, "INSERT")?)
    } else {
        None
    };

    let create = cached_create_table(schema)?;

    let rowid_alias = schema.rowid_alias;
    let mut plans = column_plans(schema, &create, rowid_alias);
    // Every column of a `WITHOUT ROWID` table's primary key is NOT NULL,
    // however it was declared.
    for &column in without_rowid_key.iter().flatten() {
        if let Some(plan) = plans.get_mut(column) {
            plan.not_null = true;
        }
    }
    // `AUTOINCREMENT` only ever attaches to the rowid-alias column's
    // own `INTEGER PRIMARY KEY` declaration (SQLite grammar doesn't
    // allow it on a table-level `PRIMARY KEY(...)`), so it's enough to
    // check that one column's constraints.
    let is_autoincrement = rowid_alias.is_some_and(|idx| {
        schema
            .columns
            .get(idx)
            .and_then(|name| {
                create
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(name))
            })
            .is_some_and(|def| {
                def.constraints.iter().any(|c| {
                    matches!(
                        c,
                        ColumnConstraint::PrimaryKey {
                            autoincrement: true,
                            ..
                        }
                    )
                })
            })
    });
    let table_checks: Vec<(Expr, String)> = table_check_constraints(schema, &create);

    let target_columns: Vec<usize> = match &insert.columns {
        Some(names) => {
            let mut out = Vec::with_capacity(names.len());
            for name in names {
                let idx = column_index(schema, name)
                    .ok_or_else(|| CodegenError::UnknownColumn { name: name.clone() })?;
                out.push(idx);
            }
            out
        }
        None => (0..schema.columns.len()).collect(),
    };

    // sqlite3: `INSERT INTO t (cols) DEFAULT VALUES` supplies 0 values
    // for those columns -- "0 values for N columns" (#563).
    if let (InsertSource::DefaultValues, Some(columns)) = (&insert.source, &insert.columns) {
        return Err(CodegenError::RowShapeMismatch {
            table: schema.name.clone(),
            expected: columns.len(),
            found: 0,
        });
    }
    if let InsertSource::Values(rows) = &insert.source {
        for row in rows {
            if !row.is_empty() && row.len() != target_columns.len() {
                return Err(CodegenError::RowShapeMismatch {
                    table: schema.name.clone(),
                    expected: target_columns.len(),
                    found: row.len(),
                });
            }
        }
    }
    // Validated up front (rather than inline in the `Select` compile arm
    // below) so a missing `select_schema` or a row-shape mismatch is
    // reported before any code is emitted, matching the literal-`VALUES`
    // check above.
    if let InsertSource::Select(select) = &insert.source {
        // A compound source (#939) needs each arm's table; without them
        // (the public `compile_insert`) only the first arm would run, so
        // it is refused rather than inserting an incomplete row set. A
        // FROM-less compound is materialized as constant rows instead.
        if !select.compound.is_empty()
            && select.from.is_some()
            && arm_schemas.len() != select.compound.len()
        {
            return Err(CodegenError::Unsupported {
                reason: "INSERT ... SELECT with a compound (UNION/UNION ALL) source is not yet \
                         supported"
                    .to_string(),
            });
        }
        let found = match select_schemas {
            // #939: a FROM-less source counts its own result columns.
            Some([]) if select.from.is_none() => {
                select_result_column_count(select, &TableSchema::default())
            }
            Some([single]) => select_result_column_count(select, single),
            Some(joined) if joined.len() > 1 => {
                let Some(from) = &select.from else {
                    return Err(CodegenError::NoFromClause);
                };
                let table_refs: Vec<&TableRef> = std::iter::once(&from.first)
                    .chain(from.joins.iter().map(|j| &j.table))
                    .collect();
                select_result_column_count_joined(select, joined, &table_refs)?
            }
            Some(_) | None => {
                return Err(CodegenError::Unsupported {
                    reason: "INSERT ... SELECT: the SELECT's FROM table schema(s) were not \
                             resolved"
                        .to_string(),
                })
            }
        };
        if found != target_columns.len() {
            return Err(CodegenError::RowShapeMismatch {
                table: schema.name.clone(),
                expected: target_columns.len(),
                found,
            });
        }
    }

    let action = insert.or_action.unwrap_or(ConflictAction::Abort);
    let handlers = conflict_handlers(insert, schema)?;
    let updates = upsert_updates(insert, schema)?;

    // Column references inside `CHECK` expressions resolve against
    // this shadow schema instead of `schema` itself: same columns, but
    // `rowid_alias` cleared (and no cached DDL text), so nothing can make `compile_cond`/`compile_value`
    // emit `Opcode::Rowid` — which the `CHECK` pseudo-cursor (built
    // from a plain record blob, not a real table cursor) doesn't
    // support. Every `CHECK` column reference reads via ordinary
    // `Opcode::Column` instead.
    let check_schema = TableSchema {
        sql: String::new(),
        rowid_alias: None,
        ..schema.clone()
    };

    super::without_rowid::refuse_returning(schema.without_rowid && !insert.returning.is_empty())?;
    let mut em = Emitter::new();
    em.set_returning(&insert.returning, catalog);
    let mut reg = RegAlloc::new();

    let init_addr = em.emit(Instruction::new(Opcode::Init, 0, 0, 0));
    let body_start = em.new_label();
    em.place(body_start);
    em.patch_p2(init_addr, body_start);

    let root_page = valid_table_root_page(schema)?;
    em.emit(Instruction::new(
        Opcode::OpenWrite,
        TABLE_CURSOR,
        root_page,
        schema.database_p3(),
    ));
    open_index_cursors(&mut em, schema, FIRST_INDEX_CURSOR)?;

    match &insert.source {
        InsertSource::Values(rows) => {
            for values in rows {
                compile_row(
                    &mut em,
                    &mut reg,
                    schema,
                    &check_schema,
                    &plans,
                    &table_checks,
                    &target_columns,
                    |pos| values.get(pos).cloned().map(ColumnSource::Expr),
                    rowid_alias,
                    action,
                    &handlers,
                    &updates,
                    without_rowid_key.as_deref(),
                    is_autoincrement,
                )?;
            }
        }
        InsertSource::DefaultValues => {
            compile_row(
                &mut em,
                &mut reg,
                schema,
                &check_schema,
                &plans,
                &table_checks,
                &target_columns,
                |_pos| None,
                rowid_alias,
                action,
                &handlers,
                &updates,
                without_rowid_key.as_deref(),
                is_autoincrement,
            )?;
        }
        InsertSource::Select(select) => {
            // Re-checked (rather than trusted from the validation above)
            // so this arm never needs an infallible unwrap.
            let Some(select_schemas) = select_schemas else {
                return Err(CodegenError::Unsupported {
                    reason: "INSERT ... SELECT: the SELECT's FROM table schema(s) were not \
                             resolved"
                        .to_string(),
                });
            };
            // The select's source-table scan needs cursor numbers of its
            // own, distinct from this INSERT's target-table/index
            // cursors above — offset above the last index cursor
            // (`open_index_cursors` uses `FIRST_INDEX_CURSOR..
            // FIRST_INDEX_CURSOR+schema.indexes.len()`).
            let select_table_cursor =
                FIRST_INDEX_CURSOR.saturating_add(i32::try_from(schema.indexes.len()).unwrap_or(0));
            let end_label = em.new_label();
            // #937: a SELECT that reads the target table anywhere (its FROM,
            // a join, or a subquery at any depth) runs to completion into an
            // ephemeral table first, as sqlite3 does; inserting while it
            // still scans would let it see (or, after a page split, skip)
            // the statement's own rows.
            // #939: a FROM-less source is always buffered: its rows are
            // materialized (the constant-row path of a FROM-less subquery)
            // and replayed below, like a buffered scan's.
            let from_less = select.from.is_none();
            let buffer = (from_less || select_reads_table(select, &schema.name)).then(|| {
                let cursor = reg.alloc_cursor();
                if from_less {
                    // `materialize_from_subquery` opens it itself.
                    return cursor;
                }
                em.emit(Instruction {
                    opcode: Opcode::OpenEphemeral,
                    p1: cursor,
                    p2: 0,
                    p3: 0,
                    p4: P4::None,
                    p5: 1,
                    comment: None,
                });
                cursor
            });
            let scan_end = if buffer.is_some() {
                em.new_label()
            } else {
                end_label
            };
            let sink = |em: &mut Emitter, reg: &mut RegAlloc, first: i32, count: i32| {
                let count = usize::try_from(count).map_err(|_| CodegenError::Internal {
                    reason: format!("INSERT ... SELECT produced a negative column count {count}"),
                })?;
                compile_row(
                    em,
                    reg,
                    schema,
                    &check_schema,
                    &plans,
                    &table_checks,
                    &target_columns,
                    |pos| {
                        (pos < count)
                            .then(|| first.saturating_add(i32::try_from(pos).unwrap_or(i32::MAX)))
                            .map(ColumnSource::Reg)
                    },
                    rowid_alias,
                    action,
                    &handlers,
                    &updates,
                    without_rowid_key.as_deref(),
                    is_autoincrement,
                )
            };
            // Without a buffer each row goes straight to the insert.
            let mut scan_sink = |em: &mut Emitter, reg: &mut RegAlloc, first: i32, count: i32| {
                let Some(cursor) = buffer else {
                    return sink(em, reg, first, count);
                };
                let rowid_reg = reg.alloc();
                em.emit(Instruction::new(Opcode::Sequence, cursor, rowid_reg, 0));
                let record_reg = reg.alloc();
                em.emit(Instruction::new(
                    Opcode::MakeRecord,
                    first,
                    count,
                    record_reg,
                ));
                em.emit(Instruction::new(
                    Opcode::Insert,
                    cursor,
                    rowid_reg,
                    record_reg,
                ));
                Ok(())
            };
            if from_less {
                let cursor = buffer.ok_or_else(|| CodegenError::Internal {
                    reason: "a FROM-less INSERT ... SELECT source has no buffer".to_string(),
                })?;
                crate::codegen::row::subquery::materialize_from_subquery(
                    &mut em, &mut reg, select, catalog, cursor,
                )?;
            } else if !select.compound.is_empty() {
                // #939: a UNION/UNION ALL source; its arms' cursors start
                // above this INSERT's own, like the scans below.
                let first_schema =
                    select_schemas
                        .first()
                        .ok_or_else(|| CodegenError::Internal {
                            reason: "a compound INSERT ... SELECT source has no first arm schema"
                                .to_string(),
                        })?;
                compile_select_compound_scan(
                    &mut em,
                    &mut reg,
                    select,
                    first_schema,
                    arm_schemas,
                    catalog,
                    select_table_cursor,
                    scan_end,
                    &mut scan_sink,
                )?;
            } else if select_schemas.len() > 1 {
                // #250: the SELECT's FROM clause has a JOIN — drive the
                // same nested-loop join scan `compile_select_joined`
                // uses, with cursor numbers offset above this INSERT's
                // own cursors (`compile_select_joined_scan` opens every
                // source-table cursor itself, unlike the single-table
                // `compile_select_scan` path below, which expects its
                // one cursor already open).
                // `catalog` resolves a subquery's own FROM table(s), in
                // FROM (#257) or in an expression (#937).
                compile_select_joined_scan(
                    &mut em,
                    &mut reg,
                    select,
                    select_schemas,
                    catalog,
                    select_table_cursor,
                    scan_end,
                    &std::collections::HashMap::new(),
                    &mut scan_sink,
                )?;
            } else {
                let Some(select_schema) = select_schemas.first() else {
                    return Err(CodegenError::Unsupported {
                        reason: "INSERT ... SELECT: the SELECT's FROM table schema was not \
                                 resolved"
                            .to_string(),
                    });
                };
                let select_cursors = ScanCursors {
                    table: select_table_cursor,
                    sort: select_table_cursor.saturating_add(1),
                    pseudo: select_table_cursor.saturating_add(2),
                    distinct: select_table_cursor.saturating_add(3),
                };
                // #939: a FROM-subquery (a view or CTE after expansion) is
                // materialized into the scan's cursor, as a plain SELECT
                // does; a real table is opened by its root page.
                match select.from.as_ref().map(|from| &from.first.kind) {
                    Some(TableRefKind::Subquery(subquery)) => {
                        crate::codegen::row::subquery::materialize_from_subquery(
                            &mut em,
                            &mut reg,
                            subquery,
                            catalog,
                            select_cursors.table,
                        )?;
                    }
                    _ => {
                        let select_root_page = valid_table_root_page(select_schema)?;
                        em.emit(Instruction::new(
                            Opcode::OpenRead,
                            select_cursors.table,
                            select_root_page,
                            select_schema.database_p3(),
                        ));
                    }
                }
                compile_select_scan(
                    &mut em,
                    &mut reg,
                    select,
                    &std::rc::Rc::new(select_schema.clone()),
                    select_cursors,
                    scan_end,
                    catalog,
                    &crate::codegen::row::planner::Stats::default(),
                    &mut scan_sink,
                )?;
            }
            if let Some(cursor) = buffer {
                // Replay the buffered rows, in scan order, into the insert.
                em.place(scan_end);
                let width = i32::try_from(target_columns.len()).unwrap_or(i32::MAX);
                let rewind = em.emit(Instruction::new(Opcode::Rewind, cursor, 0, 0));
                em.patch_p2(rewind, end_label);
                let replay = em.new_label();
                em.place(replay);
                // `alloc` hands out consecutive registers: `first..first+width`.
                let first = reg.peek();
                for i in 0..width {
                    let r = reg.alloc();
                    em.emit(Instruction::new(Opcode::Column, cursor, i, r));
                }
                sink(&mut em, &mut reg, first, width)?;
                let next = em.emit(Instruction::new(Opcode::Next, cursor, 0, 0));
                em.patch_p2(next, replay);
            }
            em.place(end_label);
        }
    }

    em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    Ok(em.finish())
}

/// Builds each schema column's constraint facts from the re-parsed
/// `CREATE TABLE` AST, keyed by schema position (column name matched
/// case-insensitively — the same convention `column_index` uses).
pub(crate) fn column_plans(
    schema: &TableSchema,
    create: &crate::parser::ast::CreateTable,
    rowid_alias: Option<usize>,
) -> Vec<ColumnPlan> {
    let mut plans: Vec<ColumnPlan> = schema
        .columns
        .iter()
        .map(|_| ColumnPlan::default())
        .collect();
    for (idx, col_name) in schema.columns.iter().enumerate() {
        let Some(def) = create
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
        else {
            continue;
        };
        let Some(plan) = plans.get_mut(idx) else {
            continue;
        };
        for constraint in &def.constraints {
            match constraint {
                ColumnConstraint::NotNull => plan.not_null = true,
                // NULL on the rowid-alias column means "assign a fresh
                // rowid", not a constraint violation, so its implicit
                // NOT NULL is deliberately not enforced.
                ColumnConstraint::PrimaryKey { .. } => {
                    if rowid_alias != Some(idx) {
                        plan.not_null = true;
                    }
                }
                ColumnConstraint::Default(
                    DefaultValue::Literal(expr) | DefaultValue::Paren(expr),
                ) => {
                    plan.default = Some(expr.clone());
                }
                ColumnConstraint::Check { expr, name, body } => plan
                    .checks
                    .push((expr.clone(), check_label(schema, name.as_deref(), *body))),
                // Foreign keys are checked per statement by `engine::row` (#1065).
                ColumnConstraint::Unique
                | ColumnConstraint::Collate(_)
                | ColumnConstraint::References(_)
                | ColumnConstraint::Deferrable(_) => {}
            }
        }
    }
    plans
}

/// `column_at(pos)` resolves the value supplied for the `pos`-th
/// position in `insert.columns`' (or the schema's default) order — a
/// literal `VALUES`/`DEFAULT VALUES` row's `Expr` at that position, or
/// (#208) the SELECT-projected row's `pos`-th register — generic
/// (rather than a boxed/`dyn` closure) per this codebase's
/// qualified-subset gate (`make check-mvl-limit`).
#[allow(clippy::too_many_arguments)]
fn compile_row(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    check_schema: &TableSchema,
    plans: &[ColumnPlan],
    table_checks: &[(Expr, String)],
    target_columns: &[usize],
    mut column_at: impl FnMut(usize) -> Option<ColumnSource>,
    rowid_alias: Option<usize>,
    action: ConflictAction,
    handlers: &ConflictHandlers,
    updates: &[Option<UpsertUpdate>],
    without_rowid_key: Option<&[usize]>,
    is_autoincrement: bool,
) -> Result<(), CodegenError> {
    let mut value_sources: Vec<Option<ColumnSource>> = vec![None; schema.columns.len()];
    for (pos, &col_idx) in target_columns.iter().enumerate() {
        if let (Some(source), Some(slot)) = (column_at(pos), value_sources.get_mut(col_idx)) {
            // sqlite3 keeps the first value of a column listed twice, and
            // still prepares the others: compile those into a scratch
            // emitter so their errors surface (#650).
            if slot.is_some() {
                compile_column_source(
                    &mut Emitter::new(),
                    &mut RegAlloc::new(),
                    schema,
                    TABLE_CURSOR,
                    &source,
                )?;
            } else {
                *slot = Some(source);
            }
        }
    }
    let value_source_at =
        |idx: usize| -> Option<ColumnSource> { value_sources.get(idx).and_then(Option::clone) };

    let row_skip = em.new_label();

    let mut rowid_probe_deferred = false;

    // Pass 1: resolve the rowid before touching any column's register,
    // so its register(s) never fall inside the contiguous run `col_regs`
    // needs for `MakeRecord` below.
    let rowid_reg = if without_rowid_key.is_some() {
        // No rowid: `Insert` still takes a register there, and ignores it.
        let r = reg.alloc();
        em.emit(Instruction::new(Opcode::Integer, 0, r, 0));
        r
    } else {
        match rowid_alias {
            Some(idx) => {
                let explicit = value_source_at(idx).filter(
                    |source| !matches!(source, ColumnSource::Expr(e) if is_null_literal(e)),
                );
                match explicit {
                    Some(source) => {
                        let value = compile_column_source(em, reg, schema, TABLE_CURSOR, &source)?;
                        // INTEGER PRIMARY KEY affinity (#946): a lossless
                        // TEXT/REAL becomes an INTEGER; anything else is
                        // sqlite3's `datatype mismatch`. Copied first so a
                        // shared source register is never rewritten.
                        let r = reg.alloc();
                        em.emit(Instruction::new(Opcode::Copy, value, r, 0));
                        em.emit(Instruction::new(Opcode::MustBeInt, r, 0, 0));
                        // `DO UPDATE` needs the new row's other values (for
                        // `excluded`), so its probe waits until they exist.
                        if let Some(Handler::Update(_)) = handlers.rowid {
                            rowid_probe_deferred = true;
                        } else {
                            let no_conflict = em.new_label();
                            let seek_addr =
                                em.emit(Instruction::new(Opcode::SeekRowid, TABLE_CURSOR, 0, r));
                            em.patch_p2(seek_addr, no_conflict);
                            let pk_action = if let Some(Handler::Skip) = handlers.rowid {
                                ConflictAction::Ignore
                            } else {
                                action
                            };
                            emit_pk_conflict(em, reg, pk_action, row_skip, schema, idx)?;
                            em.place(no_conflict);
                        }
                        r
                    }
                    None => {
                        let r = reg.alloc();
                        emit_new_rowid(em, r, schema, is_autoincrement);
                        r
                    }
                }
            }
            None => {
                let r = reg.alloc();
                emit_new_rowid(em, r, schema, is_autoincrement);
                r
            }
        }
    };

    // Pass 2: exactly one register per schema column, in order — the
    // contiguous run `MakeRecord` reads.
    let mut col_regs = Vec::with_capacity(schema.columns.len());
    for (idx, plan) in plans.iter().enumerate() {
        if Some(idx) == rowid_alias {
            // Matches stock SQLite: the rowid-alias column is always
            // stored as NULL in the record; readers substitute the
            // cursor's actual rowid instead (see
            // `crate::codegen::row::expr::emit_column_read`).
            let r = reg.alloc();
            em.emit(Instruction::new(Opcode::Null, 0, r, 0));
            col_regs.push(r);
            continue;
        }

        let provided = value_source_at(idx);
        let use_default = provided.is_none()
            || (matches!(&provided, Some(ColumnSource::Expr(e)) if is_null_literal(e))
                && action == ConflictAction::Replace
                && plan.not_null
                && plan.default.is_some());
        let chosen: Option<ColumnSource> = if use_default {
            plan.default.clone().map(ColumnSource::Expr).or(provided)
        } else {
            provided
        };

        let r = match &chosen {
            Some(source) => compile_column_source(em, reg, schema, TABLE_CURSOR, source)?,
            None => {
                let r = reg.alloc();
                em.emit(Instruction::new(Opcode::Null, 0, r, 0));
                r
            }
        };
        col_regs.push(r);

        if plan.not_null {
            let violation = em.new_label();
            let ok = em.new_label();
            let addr = em.emit(Instruction::new(Opcode::IsNull, r, 0, 0));
            em.patch_p2(addr, violation);
            em.goto(ok);
            em.place(violation);
            emit_constraint_violation(
                em,
                action,
                SQLITE_CONSTRAINT_NOTNULL,
                format!(
                    "NOT NULL constraint failed: {}.{}",
                    schema.name,
                    schema.columns.get(idx).map_or("?", String::as_str)
                ),
                row_skip,
            );
            em.place(ok);
        }
    }

    // #497: `compile_value` does *not* guarantee one register per
    // expression -- a unary minus, an arithmetic expression or a function
    // call leaves its result past the temporaries it allocated, so a
    // column after it no longer sits at `prev + 1`. `MakeRecord` reads a
    // contiguous run, so when the values ended up scattered, stage them
    // into a fresh block (as `projection.rs` does before `ResultRow`).
    // The all-literal/all-`Reg` row stays as it was: no extra opcodes.
    let col_regs = stage_contiguous(em, reg, col_regs);

    let unique_indexes: Vec<(i32, &crate::codegen::row::IndexSchema)> = schema
        .indexes
        .iter()
        .enumerate()
        .filter(|(_, idx)| idx.unique)
        .map(|(i, idx)| {
            (
                FIRST_INDEX_CURSOR.saturating_add(i32::try_from(i).unwrap_or(0)),
                idx,
            )
        })
        .collect();

    let has_checks = !table_checks.is_empty() || plans.iter().any(|p| !p.checks.is_empty());
    let needs_row_pseudo = has_checks || !unique_indexes.is_empty();
    if needs_row_pseudo {
        let base_reg = first_reg(&col_regs)?;
        let count = i32::try_from(col_regs.len()).unwrap_or(0);
        let check_record_reg = reg.alloc();
        // Affinity first, as sqlite3 orders it: CHECK and the unique
        // probes judge the values the row will store.
        em.emit(Instruction::with_p4(
            Opcode::MakeRecord,
            base_reg,
            count,
            check_record_reg,
            column_affinities(schema),
        ));
        em.emit(Instruction::new(
            Opcode::OpenPseudo,
            CHECK_CURSOR,
            check_record_reg,
            0,
        ));
    }

    if has_checks {
        let mut check_exprs: Vec<&(Expr, String)> =
            plans.iter().flat_map(|p| p.checks.iter()).collect();
        check_exprs.extend(table_checks.iter());
        for (expr, label) in check_exprs {
            let violation = em.new_label();
            let ok = em.new_label();
            compile_cond(
                em,
                reg,
                &crate::codegen::row::Scope::single(check_schema, CHECK_CURSOR),
                expr,
                CondTargets {
                    on_true: Target::Fallthrough,
                    on_false: Target::Jump(violation),
                    on_null: NullTarget::True,
                },
            )?;
            em.goto(ok);
            em.place(violation);
            emit_constraint_violation(
                em,
                action,
                SQLITE_CONSTRAINT_CHECK,
                format!("CHECK constraint failed: {label}"),
                row_skip,
            );
            em.place(ok);
        }
    }

    // The rowid conflict of a `DO UPDATE`, probed now that the new row's
    // values are staged (after its NOT NULL and CHECK checks, as sqlite3
    // orders them).
    if let (true, Some(Handler::Update(clause))) = (rowid_probe_deferred, handlers.rowid) {
        let no_conflict = em.new_label();
        let seek_addr = em.emit(Instruction::new(
            Opcode::SeekRowid,
            TABLE_CURSOR,
            0,
            rowid_reg,
        ));
        em.patch_p2(seek_addr, no_conflict);
        let update = upsert_update_at(updates, clause)?;
        emit_upsert_update(
            em,
            reg,
            schema,
            check_schema,
            plans,
            table_checks,
            update,
            &col_regs,
            rowid_reg,
            row_skip,
        )?;
        em.place(no_conflict);
    }

    for (index_cursor, index) in &unique_indexes {
        match handlers.index(&index.name) {
            Some(Handler::Update(clause)) => {
                let (conflict_rowid_reg, no_conflict) =
                    emit_unique_probe(em, reg, schema, check_schema, *index_cursor, index)?;
                // The existing row, to update; gone already means no
                // conflict to answer.
                let seek_addr = em.emit(Instruction::new(
                    Opcode::SeekRowid,
                    TABLE_CURSOR,
                    0,
                    conflict_rowid_reg,
                ));
                em.patch_p2(seek_addr, no_conflict);
                let update = upsert_update_at(updates, clause)?;
                emit_upsert_update(
                    em,
                    reg,
                    schema,
                    check_schema,
                    plans,
                    table_checks,
                    update,
                    &col_regs,
                    rowid_reg,
                    row_skip,
                )?;
                em.place(no_conflict);
            }
            other => {
                let index_action = if let Some(Handler::Skip) = other {
                    ConflictAction::Ignore
                } else {
                    action
                };
                emit_unique_check(
                    em,
                    reg,
                    schema,
                    check_schema,
                    *index_cursor,
                    index,
                    index_action,
                    row_skip,
                )?;
            }
        }
    }

    let base_reg = first_reg(&col_regs)?;
    let count = i32::try_from(col_regs.len()).unwrap_or(0);
    let record_reg = reg.alloc();
    em.emit(Instruction::with_p4(
        Opcode::MakeRecord,
        base_reg,
        count,
        record_reg,
        column_affinities(schema),
    ));
    // A `WITHOUT ROWID` row has a rowid to report no more than it has one
    // to allocate: it counts as a change and leaves `last_insert_rowid`.
    let insert_flags = if let Some(key) = without_rowid_key {
        emit_without_rowid_key_check(em, reg, schema, record_reg, key, action, row_skip)?;
        OPFLAG_NCHANGE
    } else {
        OPFLAG_NCHANGE | OPFLAG_LASTROWID
    };
    em.emit(
        Instruction::new(Opcode::Insert, TABLE_CURSOR, rowid_reg, record_reg).with_p5(insert_flags),
    );

    if !schema.indexes.is_empty() {
        // The new row's values are already sitting in `col_regs`/
        // `rowid_reg` — build index keys from those directly instead of
        // seeking `TABLE_CURSOR` back onto the just-written row.
        emit_index_key_ops_from_regs(
            em,
            reg,
            schema,
            &col_regs,
            rowid_reg,
            FIRST_INDEX_CURSOR,
            None,
        )?;
    }

    emit_returning_written(em, reg, schema, rowid_reg)?;

    em.place(row_skip);
    Ok(())
}

/// The primary-key conflict check of a `WITHOUT ROWID` row (#722), run on
/// the finished record so the key it probes has its column affinities
/// applied. On a conflict the cursor sits on the row that already has the
/// key: `OR IGNORE` skips the new row, `OR REPLACE` deletes that row first
/// (one change, as sqlite3 counts it), anything else fails.
fn emit_without_rowid_key_check(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    record_reg: i32,
    key: &[usize],
    action: ConflictAction,
    row_skip: Label,
) -> Result<(), CodegenError> {
    use super::without_rowid::{emit_key_from_record, emit_seek_key, key_violation_message};
    let probe = emit_key_from_record(em, reg, schema, record_reg, key)?;
    let no_conflict = em.new_label();
    emit_seek_key(em, reg, TABLE_CURSOR, &probe, no_conflict);
    match action {
        ConflictAction::Ignore => em.goto(row_skip),
        ConflictAction::Replace => {
            super::without_rowid::emit_replaced_delete(em, reg, schema, TABLE_CURSOR, key)?;
        }
        ConflictAction::Abort | ConflictAction::Fail | ConflictAction::Rollback => {
            em.emit(Instruction::with_p4(
                Opcode::Halt,
                SQLITE_CONSTRAINT_PRIMARYKEY,
                0,
                0,
                P4::Str(key_violation_message(schema, key)),
            ));
        }
    }
    em.place(no_conflict);
    Ok(())
}

/// Every table-level `CHECK` of `create` with its message label (#503).
pub(crate) fn table_check_constraints(
    schema: &TableSchema,
    create: &CreateTable,
) -> Vec<(Expr, String)> {
    create
        .constraints
        .iter()
        .filter_map(|c| match c {
            TableConstraint::Check { expr, name, body } => {
                Some((expr.clone(), check_label(schema, name.as_deref(), *body)))
            }
            TableConstraint::PrimaryKey(_)
            | TableConstraint::Unique(_)
            | TableConstraint::ForeignKey { .. } => None,
        })
        .collect()
}

pub(crate) fn emit_constraint_violation(
    em: &mut Emitter,
    action: ConflictAction,
    code: i32,
    message: String,
    row_skip: Label,
) {
    match action {
        ConflictAction::Ignore => em.goto(row_skip),
        ConflictAction::Abort
        | ConflictAction::Fail
        | ConflictAction::Rollback
        | ConflictAction::Replace => {
            em.emit(Instruction::with_p4(
                Opcode::Halt,
                code,
                0,
                0,
                P4::Str(message),
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_pk_conflict(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    action: ConflictAction,
    row_skip: Label,
    schema: &TableSchema,
    idx: usize,
) -> Result<(), CodegenError> {
    match action {
        ConflictAction::Ignore => em.goto(row_skip),
        ConflictAction::Replace => {
            // `SeekRowid` above landed the cursor on the row this
            // INSERT is about to displace — its secondary-index
            // entries must be removed before it's deleted, exactly
            // like `delete.rs`'s ordinary `DELETE` path, or they go
            // stale (`#196` follow-up: this conflict path predates
            // index maintenance and wasn't updated when it landed).
            emit_index_key_ops(
                em,
                reg,
                schema,
                TABLE_CURSOR,
                FIRST_INDEX_CURSOR,
                Opcode::IdxDelete,
                None,
            )?;
            em.emit(Instruction::new(Opcode::Delete, TABLE_CURSOR, 0, 0).with_p5(OPFLAG_REPLACED));
        }
        ConflictAction::Abort | ConflictAction::Fail | ConflictAction::Rollback => {
            let message = format!(
                "UNIQUE constraint failed: {}.{} (PRIMARY KEY)",
                schema.name,
                schema.columns.get(idx).map_or("?", String::as_str)
            );
            em.emit(Instruction::with_p4(
                Opcode::Halt,
                SQLITE_CONSTRAINT_PRIMARYKEY,
                0,
                0,
                P4::Str(message),
            ));
        }
    }
    Ok(())
}

/// What an `INSERT`'s `ON CONFLICT` clause does when the new row
/// conflicts on one uniqueness constraint (#696).
#[derive(Clone, Copy)]
enum Handler {
    /// `DO NOTHING`: skip the row.
    Skip,
    /// `DO UPDATE`: update the existing row with the clause at this
    /// position of `Insert::upsert` (see [`UpsertUpdate`]).
    Update(usize),
}

/// Which `ON CONFLICT` clause answers which uniqueness constraint: the
/// rowid, and the unique indexes by name. A constraint with no entry (and
/// every NOT NULL or CHECK violation) still follows the statement's own
/// `OR` action -- unlike `OR IGNORE`, an upsert clause only covers
/// uniqueness.
#[derive(Default)]
struct ConflictHandlers {
    rowid: Option<Handler>,
    indexes: Vec<(String, Handler)>,
}

impl ConflictHandlers {
    fn index(&self, name: &str) -> Option<Handler> {
        self.indexes
            .iter()
            .find(|(index, _)| index == name)
            .map(|(_, handler)| *handler)
    }

    /// Records `handler` for `name` unless an earlier clause already
    /// answers that constraint (the first matching clause wins).
    fn add_index(&mut self, name: &str, handler: Handler) {
        if self.index(name).is_none() {
            self.indexes.push((name.to_string(), handler));
        }
    }
}

/// Resolves `insert`'s upsert clauses against `schema`. A clause without
/// a target answers every uniqueness conflict no earlier clause does. A
/// target names the constraint it answers -- the rowid (`INTEGER PRIMARY
/// KEY`, or `rowid`) or a unique index over the same columns -- and
/// sqlite3 refuses one that matches none (partial indexes do not exist
/// here, so a target `WHERE` matches none either).
fn conflict_handlers(
    insert: &Insert,
    schema: &TableSchema,
) -> Result<ConflictHandlers, CodegenError> {
    let mismatch = || {
        CodegenError::Rejected(
            "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint".to_string(),
        )
    };
    let mut handlers = ConflictHandlers::default();
    for (position, clause) in insert.upsert.iter().enumerate() {
        let handler = match clause.action {
            UpsertAction::DoNothing => Handler::Skip,
            UpsertAction::DoUpdate { .. } => Handler::Update(position),
        };
        let Some(target) = &clause.target else {
            handlers.rowid.get_or_insert(handler);
            for index in schema.indexes.iter().filter(|index| index.unique) {
                handlers.add_index(&index.name, handler);
            }
            continue;
        };
        let mut names = Vec::with_capacity(target.columns.len());
        for term in &target.columns {
            let mut expr = &term.expr;
            while let ExprKind::Paren(inner) | ExprKind::Collate { expr: inner, .. } = &expr.kind {
                expr = inner;
            }
            let ExprKind::Column { name, .. } = &expr.kind else {
                return Err(mismatch());
            };
            // `rowid` and its aliases name the rowid unless a column
            // shadows them, and only on a table that has one.
            let is_column = schema
                .columns
                .iter()
                .any(|col| col.eq_ignore_ascii_case(name));
            let is_rowid_keyword = !schema.without_rowid
                && !is_column
                && ["rowid", "oid", "_rowid_"]
                    .iter()
                    .any(|r| name.eq_ignore_ascii_case(r));
            if let (false, false) = (is_column, is_rowid_keyword) {
                return Err(CodegenError::Rejected(format!("no such column: {name}")));
            }
            names.push((name.as_str(), is_rowid_keyword));
        }
        let is_rowid_target = match (names.as_slice(), schema.rowid_alias) {
            ([(only, is_rowid_keyword)], alias) => {
                let named_alias = alias
                    .and_then(|idx| schema.columns.get(idx))
                    .is_some_and(|col| col.eq_ignore_ascii_case(only));
                named_alias || *is_rowid_keyword
            }
            _ => false,
        };
        let matching_index = schema.indexes.iter().find(|index| {
            index.unique
                && index.columns.len() == names.len()
                && names.iter().all(|(name, _)| {
                    index
                        .columns
                        .iter()
                        .any(|col| col.name.eq_ignore_ascii_case(name))
                })
        });
        // A target `WHERE` selects a partial index; there are none.
        if target.where_clause.is_some() {
            return Err(mismatch());
        }
        if is_rowid_target {
            handlers.rowid.get_or_insert(handler);
        } else if let Some(index) = matching_index {
            handlers.add_index(&index.name, handler);
        } else {
            return Err(mismatch());
        }
    }
    Ok(handlers)
}

/// One `DO UPDATE SET ... [WHERE ...]` clause, resolved against the table
/// (#696): the expression each column is set to (`None` for a column the
/// clause leaves alone), the `WHERE` that gates the update, and which
/// indexes the `SET` re-keys.
struct UpsertUpdate {
    assigned: Vec<Option<Expr>>,
    where_clause: Option<Expr>,
    index_touched: Vec<bool>,
    rowid_reassigned: bool,
}

/// [`UpsertUpdate`] for each of `insert`'s upsert clauses, `None` for a
/// `DO NOTHING`.
fn upsert_updates(
    insert: &Insert,
    schema: &TableSchema,
) -> Result<Vec<Option<UpsertUpdate>>, CodegenError> {
    let mut updates = Vec::with_capacity(insert.upsert.len());
    for clause in &insert.upsert {
        let UpsertAction::DoUpdate {
            assignments,
            where_clause,
        } = &clause.action
        else {
            updates.push(None);
            continue;
        };
        let mut assigned: Vec<Option<Expr>> = vec![None; schema.columns.len()];
        for assignment in assignments {
            for name in &assignment.columns {
                let idx = column_index(schema, name)
                    .ok_or_else(|| CodegenError::UnknownColumn { name: name.clone() })?;
                if let Some(slot) = assigned.get_mut(idx) {
                    *slot = Some(assignment.value.clone());
                }
            }
        }
        let refs: Vec<Option<&Expr>> = assigned.iter().map(Option::as_ref).collect();
        let index_touched = crate::codegen::row::stmt::update::index_touched_flags(schema, &refs);
        let rowid_reassigned = schema
            .rowid_alias
            .and_then(|idx| assigned.get(idx))
            .is_some_and(Option::is_some);
        updates.push(Some(UpsertUpdate {
            assigned,
            where_clause: where_clause.clone(),
            index_touched,
            rowid_reassigned,
        }));
    }
    Ok(updates)
}

fn upsert_update_at(
    updates: &[Option<UpsertUpdate>],
    clause: usize,
) -> Result<&UpsertUpdate, CodegenError> {
    updates
        .get(clause)
        .and_then(Option::as_ref)
        .ok_or_else(|| CodegenError::Internal {
            reason: format!("upsert clause {clause} has no DO UPDATE to compile"),
        })
}

/// The `DO UPDATE` of a conflicting row (#696), emitted with `TABLE_CURSOR`
/// already on the existing row: stage the row that would have been
/// inserted as the `excluded` pseudo-table (affinities applied, the real
/// rowid in an `INTEGER PRIMARY KEY` column), gate on the clause's
/// `WHERE`, then run `UPDATE`'s own row body -- so the new values meet
/// the same NOT NULL, CHECK and UNIQUE checks and keep every index in
/// step -- and finally skip the insert (`row_skip`). A bare column in the
/// `SET`/`WHERE` is the existing row's; only `excluded.<column>` reads
/// the new one.
#[allow(clippy::too_many_arguments)]
fn emit_upsert_update(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    check_schema: &TableSchema,
    plans: &[ColumnPlan],
    table_checks: &[(Expr, String)],
    update: &UpsertUpdate,
    col_regs: &[i32],
    rowid_reg: i32,
    row_skip: Label,
) -> Result<(), CodegenError> {
    let mut staged = Vec::with_capacity(col_regs.len());
    for (idx, col_reg) in col_regs.iter().enumerate() {
        let src = if Some(idx) == schema.rowid_alias {
            rowid_reg
        } else {
            *col_reg
        };
        let r = reg.alloc();
        em.emit(Instruction::new(Opcode::Copy, src, r, 0));
        staged.push(r);
    }
    let base_reg = first_reg(&staged)?;
    let count = i32::try_from(staged.len()).unwrap_or(0);
    let excluded_record = reg.alloc();
    em.emit(Instruction::with_p4(
        Opcode::MakeRecord,
        base_reg,
        count,
        excluded_record,
        column_affinities(schema),
    ));
    let excluded_cursor = reg.alloc_cursor();
    em.emit(Instruction::new(
        Opcode::OpenPseudo,
        excluded_cursor,
        excluded_record,
        0,
    ));
    let excluded_schema = TableSchema {
        name: "excluded".to_string(),
        indexes: Vec::new(),
        partial_indexes: Vec::new(),
        ..schema.clone()
    };
    let scope = crate::codegen::row::Scope::single(schema, TABLE_CURSOR).with_outer(
        crate::codegen::row::Scope::single(&excluded_schema, excluded_cursor).with_record_cursors(),
    );

    if let Some(where_clause) = &update.where_clause {
        compile_cond(
            em,
            reg,
            &scope,
            where_clause,
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(row_skip)),
        )?;
    }
    let assigned: Vec<Option<&Expr>> = update.assigned.iter().map(Option::as_ref).collect();
    crate::codegen::row::stmt::update::emit_update_row_body(
        em,
        reg,
        schema,
        &scope,
        plans,
        table_checks,
        check_schema,
        ConflictAction::Abort,
        schema.rowid_alias,
        update.rowid_reassigned,
        &assigned,
        &update.index_touched,
        None,
        row_skip,
    )?;
    em.goto(row_skip);
    Ok(())
}

/// Probes one non-rowid UNIQUE index (#207) for the row currently staged
/// in `col_regs` (read back via `CHECK_CURSOR`'s pseudo cursor, same trick
/// `has_checks` uses — see `compile_row`). Emits the probe key (the
/// index's declared columns, in order) into a fresh contiguous register
/// run, reserves one more register for `Opcode::NoConflict`'s
/// conflicting-rowid output, and `NoConflict`. Returns that register and
/// the label of the no-conflict path; falling through the emitted code
/// means the key is taken and the register holds the other row's rowid.
fn emit_unique_probe(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    check_schema: &TableSchema,
    index_cursor: i32,
    index: &crate::codegen::row::IndexSchema,
) -> Result<(i32, Label), CodegenError> {
    let count = i32::try_from(index.columns.len()).unwrap_or(0);
    // `NoConflict`'s contract (`src/vdbe/cursor.rs::no_conflict`): the
    // register immediately after the probe range receives the
    // conflicting row's rowid on a fallthrough (conflict) -- the one
    // extra slot, reserved even when the caller doesn't need it
    // (`Ignore`/`Abort`/etc.), to keep the register layout uniform.
    let start = crate::codegen::row::index_maintenance::emit_index_key_columns(
        em,
        reg,
        schema,
        index,
        1,
        &crate::codegen::row::index_maintenance::KeySource::Cursor {
            schema: check_schema.clone(),
            cursor: CHECK_CURSOR,
            record: true,
        },
    )?;
    let conflict_rowid_reg = start.saturating_add(count);

    let no_conflict = em.new_label();
    // A NULL in any key column never conflicts: sqlite3 treats NULLs as
    // distinct in a UNIQUE index, so `(1, NULL)` can repeat (#694).
    for offset in 0..count {
        let null_addr = em.emit(Instruction::new(
            Opcode::IsNull,
            start.saturating_add(offset),
            0,
            0,
        ));
        em.patch_p2(null_addr, no_conflict);
    }
    let addr = em.emit(Instruction::with_p4(
        Opcode::NoConflict,
        index_cursor,
        0,
        start,
        crate::codegen::row::index_maintenance::probe_key(index),
    ));
    em.patch_p2(addr, no_conflict);
    Ok((conflict_rowid_reg, no_conflict))
}

/// Enforces one non-rowid UNIQUE index (#207): [`emit_unique_probe`], then
/// dispatches on `action` exactly like `emit_pk_conflict` does for the
/// rowid-PK case.
#[allow(clippy::too_many_arguments)]
fn emit_unique_check(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    check_schema: &TableSchema,
    index_cursor: i32,
    index: &crate::codegen::row::IndexSchema,
    action: ConflictAction,
    row_skip: Label,
) -> Result<(), CodegenError> {
    let (conflict_rowid_reg, no_conflict) =
        emit_unique_probe(em, reg, schema, check_schema, index_cursor, index)?;
    match action {
        ConflictAction::Ignore => em.goto(row_skip),
        ConflictAction::Replace => {
            // The conflicting row's rowid was written into
            // `conflict_rowid_reg` by `NoConflict` itself — seek the
            // table cursor onto it, remove its index entries, then
            // delete it, exactly like `emit_pk_conflict`'s `Replace`
            // branch (which instead already had the cursor positioned
            // via `SeekRowid`).
            let seek_ok = em.new_label();
            let seek_addr = em.emit(Instruction::new(
                Opcode::SeekRowid,
                TABLE_CURSOR,
                0,
                conflict_rowid_reg,
            ));
            em.patch_p2(seek_addr, seek_ok);
            crate::codegen::row::index_maintenance::emit_index_key_ops(
                em,
                reg,
                schema,
                TABLE_CURSOR,
                FIRST_INDEX_CURSOR,
                Opcode::IdxDelete,
                None,
            )?;
            em.emit(Instruction::new(Opcode::Delete, TABLE_CURSOR, 0, 0).with_p5(OPFLAG_REPLACED));
            em.place(seek_ok);
        }
        ConflictAction::Abort | ConflictAction::Fail | ConflictAction::Rollback => {
            let message =
                crate::codegen::row::index_maintenance::unique_violation_message(schema, index);
            em.emit(Instruction::with_p4(
                Opcode::Halt,
                SQLITE_CONSTRAINT_UNIQUE,
                0,
                0,
                P4::Str(message),
            ));
        }
    }
    em.place(no_conflict);
    Ok(())
}

/// Whether `select` reads table `name` anywhere: its FROM and joins, any
/// compound arm, or a subquery at any depth (#937). An expression form
/// this walk doesn't look inside counts as reading it, so a gap here
/// costs a buffer, never a wrong row.
fn select_reads_table(select: &Select, name: &str) -> bool {
    if select.with_clause.is_some() {
        return true;
    }
    let core = |columns: &[ResultColumn],
                from: Option<&FromClause>,
                where_clause: Option<&Expr>,
                group_by: &[Expr],
                having: Option<&Expr>| {
        from.is_some_and(|f| from_reads_table(f, name))
            || columns.iter().any(|c| match c {
                ResultColumn::Expr { expr, .. } => expr_reads_table(expr, name),
                ResultColumn::Star | ResultColumn::TableStar { .. } => false,
            })
            || where_clause.is_some_and(|e| expr_reads_table(e, name))
            || group_by.iter().any(|e| expr_reads_table(e, name))
            || having.is_some_and(|e| expr_reads_table(e, name))
    };
    core(
        &select.columns,
        select.from.as_ref(),
        select.where_clause.as_ref(),
        &select.group_by,
        select.having.as_ref(),
    ) || select.compound.iter().any(|arm| {
        core(
            &arm.columns,
            arm.from.as_ref(),
            arm.where_clause.as_ref(),
            &arm.group_by,
            arm.having.as_ref(),
        )
    }) || select
        .order_by
        .iter()
        .any(|t| expr_reads_table(&t.expr, name))
        || select.limit.as_ref().is_some_and(|l| {
            expr_reads_table(&l.limit, name)
                || l.offset.as_ref().is_some_and(|o| expr_reads_table(o, name))
        })
}

fn from_reads_table(from: &FromClause, name: &str) -> bool {
    std::iter::once(&from.first)
        .chain(from.joins.iter().map(|j| &j.table))
        .any(|t| match &t.kind {
            TableRefKind::Name(table) => table.eq_ignore_ascii_case(name),
            TableRefKind::Subquery(inner) => select_reads_table(inner, name),
            TableRefKind::Unnest { expr, .. } => expr_reads_table(expr, name),
        })
        || from.joins.iter().any(|j| match &j.constraint {
            Some(JoinConstraint::On(on)) => expr_reads_table(on, name),
            Some(JoinConstraint::Using(_)) | None => false,
        })
}

fn expr_reads_table(expr: &Expr, name: &str) -> bool {
    let any = |list: &[Expr]| list.iter().any(|e| expr_reads_table(e, name));
    match &expr.kind {
        ExprKind::Literal(_) | ExprKind::Param(_) | ExprKind::Column { .. } => false,
        ExprKind::Subquery(sub) | ExprKind::Exists { subquery: sub, .. } => {
            select_reads_table(sub, name)
        }
        ExprKind::InSubquery { expr, subquery, .. } => {
            expr_reads_table(expr, name) || select_reads_table(subquery, name)
        }
        ExprKind::InSubqueryMulti {
            exprs, subquery, ..
        } => any(exprs) || select_reads_table(subquery, name),
        ExprKind::FunctionCall { args, tail, .. } => {
            // FILTER/OVER: not walked, so assume it does.
            tail.is_some() || matches!(args, FunctionArgs::List(list) if any(list))
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. }
        | ExprKind::Collate { expr, .. }
        | ExprKind::Paren(expr) => expr_reads_table(expr, name),
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            expr_reads_table(lhs, name) || expr_reads_table(rhs, name)
        }
        ExprKind::Between { expr, lo, hi, .. } => {
            expr_reads_table(expr, name) || expr_reads_table(lo, name) || expr_reads_table(hi, name)
        }
        ExprKind::In { expr, list, .. } => expr_reads_table(expr, name) || any(list),
        ExprKind::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_reads_table(expr, name)
                || expr_reads_table(pattern, name)
                || escape.as_deref().is_some_and(|e| expr_reads_table(e, name))
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_reads_table(e, name))
                || whens
                    .iter()
                    .any(|(w, t)| expr_reads_table(w, name) || expr_reads_table(t, name))
                || else_.as_deref().is_some_and(|e| expr_reads_table(e, name))
        }
    }
}
/// The `P4` of a `MakeRecord` that applies the table's column affinities.
pub(super) fn column_affinities(schema: &TableSchema) -> P4 {
    P4::Affinity(
        schema
            .column_types
            .iter()
            .map(|t| affinity_of(t).to_p4_byte())
            .collect(),
    )
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::{compile_insert, CodegenError, TableSchema};
    use crate::parser::row::{parse_insert, ParseOutcome};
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

    /// #497: a negative literal (compiled as `0 - 1` through a temporary)
    /// in a non-first column must still land inside the run `MakeRecord`
    /// reads. Before the fix `MakeRecord 1 2` read `(3, 1)`: the literal
    /// `1` temporary, not the `-1` two registers further on.
    #[test]
    fn insert_497_make_record_reads_the_computed_value_not_its_temporary() {
        use crate::vm::row::Opcode;
        for (sql, producer) in [
            ("INSERT INTO t VALUES (3, -1)", Opcode::Subtract),
            ("INSERT INTO t VALUES (-7, -8)", Opcode::Subtract),
            ("INSERT INTO t VALUES (1, 2 * 3)", Opcode::Multiply),
        ] {
            let p = insert_result(sql).unwrap();
            let ops = &p.instructions;
            let mr = ops
                .iter()
                .rposition(|i| i.opcode == Opcode::MakeRecord)
                .unwrap();
            let (base, count) = (ops[mr].p1, ops[mr].p2);
            let in_record = |r: i32| r >= base && r < base + count;
            // The last arithmetic result before MakeRecord is the second
            // column's value: it must be read by MakeRecord directly, or
            // copied into a register MakeRecord reads.
            let value_reg = ops[..mr]
                .iter()
                .rev()
                .find(|i| i.opcode == producer)
                .map(|i| i.p3)
                .unwrap_or_else(|| panic!("{sql}: no {producer:?}"));
            let staged = ops[..mr]
                .iter()
                .any(|i| i.opcode == Opcode::Copy && i.p1 == value_reg && in_record(i.p2));
            assert!(in_record(value_reg) || staged, "{sql}: {p:?}");
        }
        // The all-literal row needs no staging at all: no `Copy` emitted.
        let p = insert_result("INSERT INTO t VALUES (1, 2)").unwrap();
        assert!(
            !p.instructions.iter().any(|i| i.opcode == Opcode::Copy),
            "{p:?}"
        );
    }

    // insert_304: `!row.is_empty() && row.len() != target_columns.len()`
    fn insert_result(sql: &str) -> Result<Program, CodegenError> {
        let insert = match parse_insert(sql) {
            ParseOutcome::Accepted(insert) => *insert,
            other => panic!("{sql:?} must parse, got {other:?}"),
        };
        compile_insert(&insert, &table("t", 2, &["a", "b"]), None)
    }

    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_insert_with_catalog_e9674d7a__v1_short_row_is_a_shape_mismatch(
    ) {
        assert!(matches!(
            insert_result("INSERT INTO t VALUES (1)"),
            Err(CodegenError::RowShapeMismatch {
                expected: 2,
                found: 1,
                ..
            })
        ));
    }

    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_insert_with_catalog_e9674d7a__v2_full_row_compiles() {
        assert!(insert_result("INSERT INTO t VALUES (1, 2)").is_ok());
    }

    /// The `!row.is_empty()` leaf: an empty `VALUES ()` row is not a shape
    /// mismatch at this check (whatever the later stages make of it). If the
    /// grammar refuses an empty row outright the leaf is unreachable from
    /// SQL, and this vector records that instead.
    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_insert_with_catalog_e9674d7a__v3_empty_row_is_not_a_shape_mismatch(
    ) {
        let ParseOutcome::Accepted(insert) = parse_insert("INSERT INTO t VALUES ()") else {
            return;
        };
        let result = compile_insert(&insert, &table("t", 2, &["a", "b"]), None);
        assert!(!matches!(
            result,
            Err(CodegenError::RowShapeMismatch { .. })
        ));
    }

    // codegen_row_stmt_insert_compile_row_4d66f676: `slot.is_some()` (#650).
    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_row_4d66f676__v1_a_column_listed_twice_validates_its_later_values(
    ) {
        for sql in [
            "INSERT INTO t(a, a) VALUES (1, nosuch(2))",
            "INSERT INTO t(a, a) VALUES (nosuch(1), 2)",
        ] {
            let message = insert_result(sql).unwrap_err().to_string();
            assert_eq!(message, "no such function: nosuch", "{sql}");
        }
    }

    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_row_4d66f676__v2_each_column_listed_once_compiles() {
        assert!(insert_result("INSERT INTO t(a, b) VALUES (1, 2)").is_ok());
        assert!(insert_result("INSERT INTO t(a, a) VALUES (1, 2)").is_ok());
    }

    // codegen_row_stmt_insert_compile_insert_with_catalog_c969e194:
    // `!select.compound.is_empty() && select.from.is_some()
    //  && arm_schemas.len() != select.compound.len()` (#939).
    fn compound_insert(sql: &str, arm_schemas: &[TableSchema]) -> Result<Program, CodegenError> {
        let ParseOutcome::Accepted(insert) = parse_insert(sql) else {
            panic!("{sql} does not parse");
        };
        let u = table("u", 3, &["a", "b"]);
        let select_schemas: &[TableSchema] = if sql.contains("FROM u") {
            std::slice::from_ref(&u)
        } else {
            &[]
        };
        super::compile_insert_with_catalog(
            &insert,
            &table("t", 2, &["a", "b"]),
            Some(select_schemas),
            arm_schemas,
            std::slice::from_ref(&u),
        )
    }

    fn refused_as_compound(result: Result<Program, CodegenError>) -> bool {
        matches!(result, Err(CodegenError::Unsupported { reason }) if reason.contains("compound"))
    }

    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_insert_with_catalog_c969e194__v1_union_without_arm_schemas_is_refused(
    ) {
        assert!(refused_as_compound(compound_insert(
            "INSERT INTO t SELECT a, b FROM u UNION ALL SELECT a, b FROM u",
            &[],
        )));
    }

    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_insert_with_catalog_c969e194__v2_no_compound_compiles()
    {
        assert!(compound_insert("INSERT INTO t SELECT a, b FROM u", &[]).is_ok());
    }

    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_insert_with_catalog_c969e194__v3_from_less_union_compiles(
    ) {
        assert!(compound_insert("INSERT INTO t SELECT 1, 2 UNION ALL SELECT 3, 4", &[]).is_ok());
    }

    #[test]
    fn mcdc__codegen_row_stmt_insert_compile_insert_with_catalog_c969e194__v4_union_with_arm_schemas_compiles(
    ) {
        let u = table("u", 3, &["a", "b"]);
        assert!(compound_insert(
            "INSERT INTO t SELECT a, b FROM u UNION ALL SELECT a, b FROM u",
            std::slice::from_ref(&u),
        )
        .is_ok());
    }
}

#[cfg(test)]
mod select_reads_table_tests {
    use super::select_reads_table;
    use crate::parser::row::{parse_select, ParseOutcome};

    fn reads(sql: &str) -> bool {
        match parse_select(sql) {
            ParseOutcome::Accepted(select) => select_reads_table(&select, "T"),
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn finds_the_target_wherever_a_table_or_subquery_can_name_it() {
        for sql in [
            "SELECT * FROM t",
            "SELECT * FROM t AS x",
            "SELECT * FROM a JOIN t ON t.k = a.k",
            "SELECT * FROM a JOIN b ON b.k IN (SELECT k FROM t)",
            "SELECT * FROM (SELECT k FROM t) AS s",
            "SELECT (SELECT max(k) FROM t) FROM a",
            "SELECT abs((SELECT max(k) FROM t)) FROM a",
            "SELECT -(SELECT max(k) FROM t) FROM a",
            "SELECT CAST((SELECT max(k) FROM t) AS TEXT) FROM a",
            "SELECT 1 + (SELECT max(k) FROM t) FROM a",
            "SELECT k IS (SELECT max(k) FROM t) FROM a",
            "SELECT (SELECT max(k) FROM t) IS NULL FROM a",
            "SELECT * FROM a WHERE EXISTS (SELECT 1 FROM t)",
            "SELECT * FROM a WHERE NOT EXISTS (SELECT 1 FROM t WHERE t.k = a.k)",
            "SELECT * FROM a WHERE (k + 1) IN (SELECT k FROM t)",
            "SELECT * FROM a WHERE (k, k) IN (SELECT k, k FROM t)",
            "SELECT * FROM a WHERE k IN (1, (SELECT max(k) FROM t))",
            "SELECT * FROM a WHERE k BETWEEN 0 AND (SELECT max(k) FROM t)",
            "SELECT * FROM a WHERE k LIKE (SELECT max(k) FROM t)",
            "SELECT * FROM a WHERE k LIKE 'x' ESCAPE (SELECT max(k) FROM t)",
            "SELECT CASE WHEN k = 1 THEN (SELECT max(k) FROM t) END FROM a",
            "SELECT CASE (SELECT max(k) FROM t) WHEN 1 THEN 2 END FROM a",
            "SELECT CASE WHEN k = 1 THEN 2 ELSE (SELECT max(k) FROM t) END FROM a",
            "SELECT k FROM a GROUP BY (SELECT max(k) FROM t)",
            "SELECT k FROM a GROUP BY k HAVING count(*) > (SELECT count(*) FROM t)",
            "SELECT k FROM a ORDER BY (SELECT max(k) FROM t)",
            "SELECT k FROM a LIMIT (SELECT count(*) FROM t)",
            "SELECT k FROM a LIMIT 1 OFFSET (SELECT count(*) FROM t)",
            "SELECT k FROM a UNION ALL SELECT k FROM t",
            "SELECT k FROM a UNION SELECT k FROM b WHERE EXISTS (SELECT 1 FROM t)",
            // FILTER/OVER aren't walked: assumed to read it.
            "SELECT count(*) FILTER (WHERE k > 0) FROM a",
        ] {
            assert!(reads(sql), "{sql}");
        }
    }

    #[test]
    fn a_select_that_never_names_the_target_does_not_read_it() {
        for sql in [
            "SELECT 1",
            "SELECT t.k, ? FROM a AS t",
            "SELECT * FROM a JOIN b USING (k)",
            "SELECT * FROM a NATURAL JOIN b",
            "SELECT k FROM a WHERE k IN (SELECT k FROM b) AND EXISTS (SELECT 1 FROM tt)",
            "SELECT CASE k WHEN 1 THEN 2 ELSE 3 END, count(*), abs(k) FROM a GROUP BY k \
             HAVING k > 0 ORDER BY 1 LIMIT 1 OFFSET 1",
            "SELECT k FROM a UNION SELECT k FROM b",
            "SELECT * FROM (SELECT k FROM b) AS t",
        ] {
            assert!(!reads(sql), "{sql}");
        }
    }
}
