// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
use super::joins::LevelPlan;
use super::limit_scan::{
    compile_limit_setup, emit_limit_guard, emit_offset_guard, is_rowid_reference,
    top_level_equality_operands,
};
use super::order_by::strip_collate;
use super::projection::{emit_dedup_check, joined_result_collations, pack_contiguous};
pub(in crate::codegen::row) use super::range_scan::conjuncts;
use super::range_scan::{emit_bounded_index_walk, operand_matches_column_affinity};
use super::*;
use crate::codegen::row::index_maintenance::valid_index_root_page;
use crate::codegen::row::planner::{estimate_index_cost, estimate_scan_cost};
use crate::codegen::row::{key_index, record_width};
use crate::parser::ast::UnaryOp;
use crate::vm::row::affinity_of;
/// The access strategy #243's join-level planner picked for a table
/// binding, in place of an unconditional `Rewind`/`Next` full scan --
/// see [`choose_join_access`].
pub(in crate::codegen::row) enum JoinAccess {
    /// The `ON` equality's other side is a rowid reference (the
    /// `rowid`/`_rowid_`/`oid` keywords, or the table's `INTEGER PRIMARY
    /// KEY` alias column): a `SeekRowid` point lookup, generalizing
    /// [`try_compile_rowid_seek`] to a join's inner table.
    Rowid(Expr),
    /// The equality's other side is the leading column of an index
    /// (unique or not, single-column or composite): a `SeekIndexGE` walk
    /// over every entry with that key, each followed by a `SeekRowid`
    /// (#243, db-core#1088).
    IndexPrefix { index: IndexSchema, operand: Expr },
}

/// Whether `table`/`name` (a `Column` expression's qualifier and column
/// name) names a column of `binding`'s own schema -- used by
/// [`choose_join_access`] to tell which side of a join's `=` belongs to
/// the table currently being brought into the loop.
pub(super) fn column_belongs_to_binding(
    binding: &TableBinding,
    table: Option<&str>,
    name: &str,
) -> bool {
    if let Some(table) = table {
        if !binding.matches_qualifier(table) {
            return false;
        }
    }
    column_index(&binding.schema, name).is_some()
}

/// Whether every `Column` reference inside `expr` resolves only to one
/// of `prior_bindings` (already-positioned tables earlier in the join
/// order) -- the safety condition for using `expr` as a join-level index
/// seek's probe value, since it compiles against cursors that must
/// already hold a row. Deliberately narrow: only a bare/qualified
/// column reference, a literal/parameter and arithmetic over them are
/// recognized; anything else (a subquery, a function call) is rejected rather than
/// risk treating a reference to the *current* or a *not-yet-bound*
/// table as safe.
pub(super) fn expr_is_safe_join_probe(expr: &Expr, prior_bindings: &[TableBinding]) -> bool {
    match &expr.kind {
        ExprKind::Literal(_) | ExprKind::Param(_) => true,
        ExprKind::Column { table, name, .. } => prior_bindings
            .iter()
            .any(|b| column_belongs_to_binding(b, table.as_deref(), name)),
        ExprKind::Paren(inner) => expr_is_safe_join_probe(inner, prior_bindings),
        // Arithmetic over safe probes (`a.id + 1`).
        ExprKind::Unary {
            op: UnaryOp::Minus,
            expr,
        } => expr_is_safe_join_probe(expr, prior_bindings),
        ExprKind::Binary {
            op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod,
            lhs,
            rhs,
        } => {
            expr_is_safe_join_probe(lhs, prior_bindings)
                && expr_is_safe_join_probe(rhs, prior_bindings)
        }
        _ => false,
    }
}

/// The declared affinity and collation of a column of one of `bindings`
/// (the rowid and its aliases are integers), or `None` if `expr` is not
/// such a column.
fn binding_column(expr: &Expr, bindings: &[TableBinding]) -> Option<(Affinity, Collation)> {
    let ExprKind::Column { table, name, .. } = &expr.kind else {
        return None;
    };
    bindings.iter().find_map(|b| {
        if table.as_deref().is_some_and(|t| !b.matches_qualifier(t)) {
            return None;
        }
        match column_index(&b.schema, name) {
            Some(i) => Some((
                b.schema
                    .column_types
                    .get(i)
                    .map_or(Affinity::Blob, |ty| affinity_of(ty)),
                b.schema
                    .column_collations
                    .get(i)
                    .copied()
                    .unwrap_or(Collation::Binary),
            )),
            None => is_rowid_reference(&b.schema, expr)
                .then_some((Affinity::Integer, Collation::Binary)),
        }
    })
}

/// Whether an index keyed on a column of affinity `key` can be searched
/// with `probe`'s raw value: false when the comparison would convert
/// the *stored* values (a number compared with a TEXT column) or would
/// need the probe converted first (db-core#1088).
fn probe_matches_key(probe: &Expr, key: Affinity, prior_bindings: &[TableBinding]) -> bool {
    let numeric = matches!(key, Affinity::Integer | Affinity::Real | Affinity::Numeric);
    match &probe.kind {
        ExprKind::Column { .. } => binding_column(probe, prior_bindings).is_some_and(|(p, _)| {
            if numeric {
                matches!(p, Affinity::Integer | Affinity::Real | Affinity::Numeric)
            } else {
                matches!(p, Affinity::Text | Affinity::Blob)
            }
        }),
        ExprKind::Literal(_) | ExprKind::Param(_) => operand_matches_column_affinity(probe, key),
        ExprKind::Paren(inner) => probe_matches_key(inner, key, prior_bindings),
        // Arithmetic yields a number or NULL.
        _ => numeric,
    }
}

/// The equality `term`, split into `binding`'s own column and the other
/// side, when the other side can be evaluated from `prior_bindings`
/// alone. Also returns the collation the comparison uses: the left
/// column's, else the right's.
fn seek_sides(
    binding: &TableBinding,
    term: &Expr,
    prior_bindings: &[TableBinding],
) -> Option<(Expr, Expr, Collation)> {
    let (lhs, rhs) = top_level_equality_operands(term)?;
    let own = |e: &Expr| {
        matches!(&e.kind, ExprKind::Column { table, name, .. }
            if column_belongs_to_binding(binding, table.as_deref(), name)
                || table.as_deref().is_none_or(|t| binding.matches_qualifier(t))
                    && is_rowid_reference(&binding.schema, e))
    };
    // An unqualified name the binding has resolves to the binding, even
    // if an earlier (or outer) table has a column of that name too.
    let probe = |e: &Expr| !own(e) && expr_is_safe_join_probe(e, prior_bindings);
    let (this_side, other_side) = if own(lhs) && probe(rhs) {
        (lhs, rhs)
    } else if own(rhs) && probe(lhs) {
        (rhs, lhs)
    } else {
        return None;
    };
    let collation_on = |e: &Expr| {
        binding_column(e, std::slice::from_ref(binding))
            .filter(|_| std::ptr::eq(e, this_side))
            .or_else(|| binding_column(e, prior_bindings))
            .map(|(_, c)| c)
    };
    let collation = collation_on(lhs)
        .or_else(|| collation_on(rhs))
        .unwrap_or(Collation::Binary);
    Some((this_side.clone(), other_side.clone(), collation))
}

/// Picks a rowid or index seek for a join level out of `terms`, the
/// equalities every row of the level must satisfy, or `None` to keep the
/// full scan. A rowid seek wins, then a single-column `UNIQUE` index,
/// then any index whose leading column a term names. The seek only has
/// to yield a superset of the matching rows: the caller re-checks the
/// level's constraints on each.
///
/// #461/spec 011/Req 4: an index pick is vetoed back to a full scan when
/// `binding.stats` (`ANALYZE` data) says its `avg_eq` is no cheaper than
/// the scan. Without stats both estimates are `u64::MAX`, so the veto
/// never fires. A rowid seek is never vetoed.
pub(in crate::codegen::row) fn choose_join_access(
    binding: &TableBinding,
    terms: &[&Expr],
    prior_bindings: &[TableBinding],
) -> Option<JoinAccess> {
    let mut best: Option<(bool, IndexSchema, Expr)> = None;
    for term in terms {
        let Some((this_side, other_side, collation)) = seek_sides(binding, term, prior_bindings)
        else {
            continue;
        };
        if is_rowid_reference(&binding.schema, &this_side) {
            return Some(JoinAccess::Rowid(other_side));
        }
        let ExprKind::Column { name, .. } = &this_side.kind else {
            continue;
        };
        let Some((key, _)) = binding_column(&this_side, std::slice::from_ref(binding)) else {
            continue;
        };
        if !probe_matches_key(&other_side, key, prior_bindings) {
            continue;
        }
        for index in &binding.schema.indexes {
            let leads = index
                .columns
                .first()
                .is_some_and(|c| c.name.eq_ignore_ascii_case(name) && c.collation == collation);
            if index.columns.iter().any(|c| c.desc) || !leads {
                continue;
            }
            let index_cost = estimate_index_cost(&index.name, &binding.stats);
            if index_cost.estimated_rows > estimate_scan_cost(&binding.stats).estimated_rows {
                continue;
            }
            let single_unique = index.unique && index.columns.len() == 1;
            if best.as_ref().is_none_or(|(u, ..)| single_unique && !u) {
                best = Some((single_unique, index.clone(), other_side.clone()));
            }
        }
    }
    best.map(|(_, index, operand)| JoinAccess::IndexPrefix { index, operand })
}

/// Emits `access`'s seek on `cursor` with the probe in `value_reg`, and
/// `body` for each row it positions: at most one for a rowid, one per
/// index entry otherwise. `body` receives the label to jump to for the
/// next candidate. No (further) candidate jumps to `miss` or falls
/// through, so the caller places `miss` right after.
///
/// `body` reads from the index instead of seeking the table when the entry
/// holds every column of `schema` it reads ([`read_from_index`]).
///
/// `open_once` keeps the index cursor open across the passes of an enclosing
/// loop. Only a join may: a subquery of a `DML` statement runs between
/// writes to the index it reads.
#[allow(clippy::too_many_arguments)]
pub(in crate::codegen::row) fn emit_seek<B>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    access: &JoinAccess,
    database: i32,
    cursor: i32,
    value_reg: i32,
    miss: Label,
    schema: &TableSchema,
    open_once: bool,
    body: B,
) -> Result<(), CodegenError>
where
    B: FnOnce(&mut Emitter, &mut RegAlloc, Label) -> Result<(), CodegenError>,
{
    match access {
        JoinAccess::Rowid(_) => {
            // `MustBeInt` rewrites its register, so work on a copy; a
            // NULL, fraction or non-numeric probe matches no rowid.
            let rowid_reg = reg.alloc();
            em.emit(Instruction::new(Opcode::Copy, value_reg, rowid_reg, 0));
            let int_addr = em.emit(Instruction::new(Opcode::MustBeInt, rowid_reg, 0, 0));
            em.patch_p2(int_addr, miss);
            let seek_addr = em.emit(Instruction::new(Opcode::SeekRowid, cursor, 0, rowid_reg));
            em.patch_p2(seek_addr, miss);
            body(em, reg, miss)
        }
        JoinAccess::IndexPrefix { index, .. } => {
            let index_cursor = reg.alloc_cursor();
            let root_page = valid_index_root_page(index)?;
            let mut open_instr =
                Instruction::new(Opcode::OpenRead, index_cursor, root_page, database);
            open_instr.p5 = 1;
            if let Some(key) = crate::codegen::row::index_maintenance::index_sort_key(index) {
                open_instr.p4 = P4::SortKey(key);
            }
            if open_once {
                let opened = em.new_label();
                let once_addr = em.emit(Instruction::new(Opcode::Once, 0, 0, 0));
                em.patch_p2(once_addr, opened);
                em.emit(open_instr);
                em.place(opened);
            } else {
                em.emit(open_instr);
            }
            emit_bounded_index_walk(
                em,
                index_cursor,
                value_reg,
                value_reg,
                index
                    .columns
                    .first()
                    .map_or(Collation::Binary, |c| c.collation),
                miss,
                |em, row_skip| {
                    let rowid_reg = reg.alloc();
                    let rowid_addr = em.emit(Instruction::new(
                        Opcode::IdxRowid,
                        index_cursor,
                        rowid_reg,
                        0,
                    ));
                    let seek_addr =
                        em.emit(Instruction::new(Opcode::SeekRowid, cursor, 0, rowid_reg));
                    em.patch_p2(seek_addr, row_skip);
                    body(em, reg, row_skip)?;
                    let keys = key_positions(schema, index);
                    if read_from_index(em, seek_addr, cursor, index_cursor, &keys) {
                        em.erase(rowid_addr);
                        em.erase(seek_addr);
                    }
                    Ok(())
                },
            )
        }
    }
}

/// For each column of `schema`, where `index`'s entry holds it.
fn key_positions(schema: &TableSchema, index: &IndexSchema) -> Vec<Option<i32>> {
    let mut positions = vec![None; schema.columns.len()];
    for (at, key) in (0..).zip(&index.columns) {
        if let Some(slot) = column_index(schema, &key.name).and_then(|i| positions.get_mut(i)) {
            *slot = Some(at);
        }
    }
    positions
}

/// Redirects every read of `table_cursor` after `seek_addr` to
/// `index_cursor`, as sqlite3's `sqlite3WhereEnd` does, and says whether
/// it could: only when each use of the table cursor is a `Rowid`, or a
/// `Column` that `keys` places in the index entry. Otherwise nothing is
/// changed.
///
/// An opcode whose `P1` is a register that happens to equal the cursor
/// number is not in the list of cursor opcodes, so it is left alone.
fn read_from_index(
    em: &mut Emitter,
    seek_addr: usize,
    table_cursor: i32,
    index_cursor: i32,
    keys: &[Option<i32>],
) -> bool {
    let body = seek_addr.saturating_add(1);
    let position = |column: i32| {
        usize::try_from(column)
            .ok()
            .and_then(|i| keys.get(i).copied().flatten())
    };
    let every_use_is_covered = em.emitted_from(body).all(|(_, instr)| {
        if instr.opcode == Opcode::OpenDup && instr.p2 == table_cursor {
            return false;
        }
        if instr.p1 != table_cursor || !takes_cursor(instr.opcode) {
            return true;
        }
        match instr.opcode {
            Opcode::Rowid => true,
            Opcode::Column => position(instr.p2).is_some(),
            _ => false,
        }
    });
    if !every_use_is_covered {
        return false;
    }
    for (_, instr) in em.emitted_from(body) {
        if instr.p1 != table_cursor {
            continue;
        }
        match instr.opcode {
            Opcode::Rowid => {
                instr.opcode = Opcode::IdxRowid;
                instr.p1 = index_cursor;
            }
            Opcode::Column => {
                if let Some(at) = position(instr.p2) {
                    instr.p1 = index_cursor;
                    instr.p2 = at;
                }
            }
            _ => {}
        }
    }
    true
}

/// Whether `opcode`'s `P1` names a cursor.
fn takes_cursor(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::OpenRead
            | Opcode::OpenWrite
            | Opcode::OpenEphemeral
            | Opcode::OpenDup
            | Opcode::OpenPseudo
            | Opcode::Rewind
            | Opcode::Last
            | Opcode::Next
            | Opcode::Column
            | Opcode::Rowid
            | Opcode::SeekRowid
            | Opcode::NullRow
            | Opcode::Sequence
            | Opcode::Found
            | Opcode::NoConflict
            | Opcode::Delete
            | Opcode::Insert
            | Opcode::Update
            | Opcode::NewRowid
            | Opcode::Count
            | Opcode::IdxInsert
            | Opcode::IdxDelete
            | Opcode::IdxLE
            | Opcode::IdxRowid
            | Opcode::IdxCompareGT
            | Opcode::IdxCompareGE
            | Opcode::IdxRewind
            | Opcode::IdxLast
            | Opcode::IdxNext
            | Opcode::IdxPrev
            | Opcode::SeekIndexEq
            | Opcode::SeekIndexGE
    )
}

impl JoinAccess {
    /// The expression whose value is sought.
    pub(in crate::codegen::row) fn operand(&self) -> &Expr {
        match self {
            JoinAccess::Rowid(operand) | JoinAccess::IndexPrefix { operand, .. } => operand,
        }
    }
}

/// #545: a transient automatic index for a join level whose nested-loop
/// scan [`choose_join_access`] couldn't turn into a seek against a real
/// index — see [`choose_auto_index_probe`].
pub(in crate::codegen::row) struct AutoIndexProbe {
    /// The expression to seek the ephemeral index with, each time this
    /// level's join loop would otherwise start (`prior_bindings` only —
    /// see [`expr_is_safe_join_probe`]).
    pub(in crate::codegen::row) probe: Expr,
    /// `binding`'s own column the ephemeral index is built from (one
    /// `IdxInsert` per row, in a one-time pre-pass over `binding`'s
    /// cursor, keyed on this column plus the row's rowid).
    pub(in crate::codegen::row) key_column: usize,
}

/// Picks a transient automatic-index build for join level `binding`
/// (#545, sqlite.org/optoverview.html#autoindex) once
/// [`choose_join_access`] has already ruled out a structural seek
/// against a real index — same top-level-equality shape (a single
/// `binding.column = <safe probe>` `ON` clause) as that function,
/// additionally gated on
/// [`crate::codegen::row::planner::is_automatic_index_worthwhile`] judging `binding`'s
/// `ANALYZE` stats large enough that building the transient index once
/// beats repeatedly nested-loop-scanning the table — no stats at all,
/// or too few rows, and this returns `None` (same "stats-free database
/// is byte-for-byte unaffected" guarantee [`choose_join_access`] makes).
pub(in crate::codegen::row) fn choose_auto_index_probe(
    binding: &TableBinding,
    terms: &[&Expr],
    prior_bindings: &[TableBinding],
) -> Option<AutoIndexProbe> {
    if !crate::codegen::row::planner::is_automatic_index_worthwhile(&binding.stats) {
        return None;
    }
    terms.iter().find_map(|term| {
        let (this_side, other_side, collation) = seek_sides(binding, term, prior_bindings)?;
        let ExprKind::Column { name, .. } = &this_side.kind else {
            return None;
        };
        let key_column = column_index(&binding.schema, name)?;
        let (key, key_collation) = binding_column(&this_side, std::slice::from_ref(binding))?;
        // The ephemeral index is keyed under the column's own collation.
        let usable =
            collation == key_collation && probe_matches_key(&other_side, key, prior_bindings);
        usable.then_some(AutoIndexProbe {
            probe: other_side,
            key_column,
        })
    })
}

/// Projects `select`'s result columns against `scope` (a join-aware
/// counterpart to `emit_row_via_sink`/`compile_row_values`: `*`/
/// `table.*` expand across every binding in `scope`, in FROM order,
/// rather than a single schema's columns) into a contiguous register
/// run, then hands `(first, count)` to `sink`.
pub(super) fn emit_join_row<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    scope: &Scope,
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let mut regs = Vec::new();
    for col in &select.columns {
        match col {
            ResultColumn::Star => {
                for (i, binding) in scope.tables.iter().enumerate() {
                    let suppressed = scope.dedup_star.get(i);
                    for idx in 0..binding.schema.columns.len() {
                        let Some(name) = binding.schema.columns.get(idx) else {
                            continue;
                        };
                        if suppressed.is_some_and(|s| s.contains(&name.to_ascii_lowercase())) {
                            continue;
                        }
                        regs.push(emit_join_column(em, reg, binding, idx)?);
                    }
                }
            }
            ResultColumn::TableStar { table } => {
                let binding = scope
                    .tables
                    .iter()
                    .find(|b| b.matches_qualifier(table))
                    .ok_or_else(|| CodegenError::UnknownColumn {
                        name: format!("{table}.*"),
                    })?;
                for idx in 0..binding.schema.columns.len() {
                    regs.push(emit_join_column(em, reg, binding, idx)?);
                }
            }
            ResultColumn::Expr { expr, .. } => {
                regs.push(compile_value(em, reg, scope, expr)?);
            }
        }
    }
    let Some(&first) = regs.first() else {
        let r = reg.alloc();
        return sink(em, reg, r, 0);
    };
    let first = pack_contiguous(em, reg, first, &regs);
    sink(em, reg, first, i32::try_from(regs.len()).unwrap_or(0))
}

/// Reads one `*`/`table.*`-expanded column of a joined table: NULL
/// when that binding is null-extended (LEFT JOIN's no-match branch),
/// otherwise the same `emit_column_read` every other column read in
/// this crate goes through (rowid-alias-aware, etc.).
pub(super) fn emit_join_column(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    binding: &TableBinding,
    idx: usize,
) -> Result<i32, CodegenError> {
    let r = reg.alloc();
    if binding.forced_null {
        em.emit(Instruction::new(Opcode::Null, 0, r, 0));
    } else {
        emit_column_read(em, &binding.schema, binding.cursor, idx, r)?;
    }
    Ok(r)
}

/// The fields one table takes in the flat joined row: its columns, then
/// the rowid where no column holds it, at the index
/// [`virtual_rowid_index`](super::super::expr::cond::virtual_rowid_index)
/// gives a `rowid` reference.
pub(super) fn joined_width(schema: &TableSchema) -> usize {
    let columns = schema.columns.len();
    columns.saturating_add(usize::from(is_rowid_field(schema, columns)))
}

/// The absolute column offset of `scope.tables[binding_idx]`'s own
/// column block within the flat, all-tables-concatenated row
/// [`compile_joined_sorted_scan`]'s pass 1 buffers into the sorter (every
/// binding's *full* schema column set, in `scope.tables` order, `*`-dedup
/// notwithstanding — the sorter's row is the ORDER BY plan's raw
/// material, not the final projection).
pub(super) fn joined_column_offset(
    scope: &Scope,
    binding_idx: usize,
) -> Result<usize, CodegenError> {
    // `binding_idx == scope.tables.len()` is the total width; anything
    // past that is a planner bug, not an offset of 0 (db-core#232).
    let prior = scope
        .tables
        .get(..binding_idx)
        .ok_or_else(|| CodegenError::Internal {
            reason: format!(
                "binding {binding_idx} is outside the join scope of {} tables",
                scope.tables.len()
            ),
        })?;
    Ok(prior.iter().map(|b| joined_width(&b.schema)).sum())
}

/// Resolves `table`/`name` (a bare, possibly-qualified column reference)
/// to `(binding_idx, local_idx)` against `scope.tables` — delegates the
/// qualifier-match/ambiguity rule itself to
/// [`Scope::resolve_own_binding_index`] (the same logic
/// [`Scope::resolve`] uses), only adding the binding-local column index
/// [`Scope::resolve`] doesn't need (its `cursor`-based callers read
/// through a per-binding cursor instead of an absolute offset).
pub(super) fn resolve_scope_column(
    scope: &Scope,
    table: Option<&str>,
    name: &str,
) -> Result<(usize, usize), CodegenError> {
    let i = scope.resolve_own_binding_index(table, name)?;
    let idx = scope
        .tables
        .get(i)
        .and_then(|b| column_index(&b.schema, name))
        .ok_or_else(|| CodegenError::Internal {
            reason: format!("column {name} resolved to binding {i} but is not in its schema"),
        })?;
    Ok((i, idx))
}

/// Where a joined `ORDER BY` term's sort key comes from: a raw column
/// already present in the flat, all-bindings-concatenated row
/// [`compile_joined_sorted_scan`]'s pass 1 buffers (an absolute offset,
/// per [`joined_column_offset`]), or a genuine expression evaluated
/// against the *live* join scope during pass 1 and appended as a
/// trailing sort-only field — mirrors [`OrderByTarget`] for the
/// single-table case.
#[derive(Debug, Clone)]
pub(super) enum JoinOrderTarget {
    Offset(usize),
    Expr(Expr),
}

pub(super) struct JoinOrderPlan {
    target: JoinOrderTarget,
    descending: bool,
    collation: Collation,
    nulls_first: bool,
}

impl JoinOrderPlan {
    /// #333's `GROUP BY`+JOIN pass 1 needs to build a `JoinOrderPlan`
    /// list from scratch (a `GROUP BY` key sorted ascending, not an
    /// actual `ORDER BY` clause) to drive the shared
    /// [`compile_join_level_for_sort`] traversal — this constructor is
    /// that module's only way in, since the fields above stay private
    /// to keep [`resolve_join_order_by`] the sole source of truth for
    /// an actual `ORDER BY` clause's own plans.
    pub(super) fn ascending_offset(offset: usize, collation: Collation) -> Self {
        JoinOrderPlan {
            target: JoinOrderTarget::Offset(offset),
            descending: false,
            collation,
            nulls_first: true,
        }
    }

    /// [`Self::ascending_offset`] for a computed `GROUP BY` key (#610),
    /// evaluated against the join's cursors in pass 1.
    pub(super) fn ascending_expr(expr: Expr, collation: Collation) -> Self {
        JoinOrderPlan {
            target: JoinOrderTarget::Expr(expr),
            descending: false,
            collation,
            nulls_first: true,
        }
    }
}

/// [`resolve_order_by`]'s joined counterpart: resolves each `ORDER BY`
/// term against the full-join `scope` instead of a single schema. Only
/// a bare (optionally table-qualified) column or a result-column alias
/// resolves to [`JoinOrderTarget::Offset`]; anything else (including a
/// `SELECT *`-relative ordinal — not supported for the joined case,
/// narrower than the single-table path) becomes a computed
/// [`JoinOrderTarget::Expr`], evaluated once per candidate row during
/// pass 1.
pub(super) fn resolve_join_order_by(
    select: &Select,
    scope: &Scope,
) -> Result<Vec<JoinOrderPlan>, CodegenError> {
    let mut plans = Vec::with_capacity(select.order_by.len());
    for term in &select.order_by {
        let base_expr = strip_collate(&term.expr);
        // A position or alias sorts under the named column's collation.
        let (target, collation) = match named_result_column(base_expr, select, scope)? {
            Some(NamedColumn::Offset(abs, collation)) => (JoinOrderTarget::Offset(abs), collation),
            Some(NamedColumn::Expr(expr)) => (
                column_or_expr_target(strip_collate(&expr), scope)?,
                expr_collation(scope, &expr).unwrap_or(Collation::Binary),
            ),
            None => (
                column_or_expr_target(base_expr, scope)?,
                expr_collation(scope, base_expr).unwrap_or(Collation::Binary),
            ),
        };
        let descending = term.desc.unwrap_or(false);
        let nulls_first = term
            .nulls_last
            .map_or(!descending, |nulls_last| !nulls_last);
        plans.push(JoinOrderPlan {
            target,
            descending,
            collation: collation_of(&term.expr).unwrap_or(collation),
            nulls_first,
        });
    }
    Ok(plans)
}

/// The result column an ORDER BY term names over a join.
pub(super) enum NamedColumn {
    /// A `*`/`table.*` column: its offset in the joined row, and its
    /// declared collation.
    Offset(usize, Collation),
    /// A result-column expression.
    Expr(Expr),
}

/// The result column `expr` names, as sqlite3 resolves an ORDER BY term:
/// an integer is a 1-based position counting `*`/`table.*` expanded, an
/// unqualified name matching a result alias is that column (aliases win
/// over table columns). `None` when `expr` is neither.
pub(super) fn named_result_column(
    expr: &Expr,
    select: &Select,
    scope: &Scope,
) -> Result<Option<NamedColumn>, CodegenError> {
    match &expr.kind {
        ExprKind::Literal(Literal::Integer(n)) => {
            let columns = expanded_result_columns(select, scope)?;
            let count = columns.len();
            usize::try_from(*n)
                .ok()
                .and_then(|ordinal| ordinal.checked_sub(1))
                .and_then(|zero_based| columns.into_iter().nth(zero_based))
                .map(Some)
                .ok_or_else(|| CodegenError::Unsupported {
                    reason: format!(
                        "ORDER BY position {n} is out of range for a {count}-column result set"
                    ),
                })
        }
        ExprKind::Column {
            table: None, name, ..
        } => Ok(select.columns.iter().find_map(|c| match c {
            ResultColumn::Expr {
                expr,
                alias: Some(a),
            } if a == name => Some(NamedColumn::Expr(expr.clone())),
            _ => None,
        })),
        _ => Ok(None),
    }
}

/// `select`'s result columns with `*`/`table.*` expanded across
/// `scope.tables` in FROM order, skipping the NATURAL/USING columns
/// `scope.dedup_star` names, as [`emit_join_row`] projects them.
fn expanded_result_columns(
    select: &Select,
    scope: &Scope,
) -> Result<Vec<NamedColumn>, CodegenError> {
    let declared = |binding: &TableBinding, idx: usize| {
        binding
            .schema
            .column_collations
            .get(idx)
            .copied()
            .unwrap_or(Collation::Binary)
    };
    let mut out = Vec::new();
    for col in &select.columns {
        match col {
            ResultColumn::Star => {
                for (i, binding) in scope.tables.iter().enumerate() {
                    let suppressed = scope.dedup_star.get(i);
                    let base = joined_column_offset(scope, i)?;
                    for (idx, name) in binding.schema.columns.iter().enumerate() {
                        if !suppressed.is_some_and(|s| s.contains(&name.to_ascii_lowercase())) {
                            out.push(NamedColumn::Offset(
                                base.saturating_add(idx),
                                declared(binding, idx),
                            ));
                        }
                    }
                }
            }
            ResultColumn::TableStar { table } => {
                let i = scope
                    .tables
                    .iter()
                    .position(|b| b.matches_qualifier(table))
                    .ok_or_else(|| CodegenError::UnknownColumn {
                        name: format!("{table}.*"),
                    })?;
                let base = joined_column_offset(scope, i)?;
                if let Some(binding) = scope.tables.get(i) {
                    for idx in 0..binding.schema.columns.len() {
                        out.push(NamedColumn::Offset(
                            base.saturating_add(idx),
                            declared(binding, idx),
                        ));
                    }
                }
            }
            ResultColumn::Expr { expr, .. } => out.push(NamedColumn::Expr(expr.clone())),
        }
    }
    Ok(out)
}

/// A bare column sorts on its offset in the joined row; anything else is
/// evaluated as an expression.
fn column_or_expr_target(expr: &Expr, scope: &Scope) -> Result<JoinOrderTarget, CodegenError> {
    match &expr.kind {
        ExprKind::Column { table, name, .. } => {
            let (binding_idx, local_idx) = resolve_scope_column(scope, table.as_deref(), name)?;
            Ok(JoinOrderTarget::Offset(
                joined_column_offset(scope, binding_idx)?.saturating_add(local_idx),
            ))
        }
        _ => Ok(JoinOrderTarget::Expr(expr.clone())),
    }
}

/// Which columns of the flat joined row the sorted pass 2 reads: the bare
/// result columns and the `ORDER BY` offsets. `None` for `*`/`table.*`,
/// which read whole tables. Computed values are not listed: pass 1
/// evaluates them against the joined row itself.
fn sorted_columns_read(
    select: &Select,
    scope: &Scope,
    order_by_plans: &[JoinOrderPlan],
) -> Result<Option<Vec<bool>>, CodegenError> {
    let mut read = vec![false; joined_column_offset(scope, scope.tables.len())?];
    let mut offsets = Vec::new();
    for col in &select.columns {
        let ResultColumn::Expr { expr, .. } = col else {
            return Ok(None);
        };
        if let ExprKind::Column { table, name, .. } = &strip_collate(expr).kind {
            let (binding_idx, local_idx) = resolve_scope_column(scope, table.as_deref(), name)?;
            offsets.push(joined_column_offset(scope, binding_idx)?.saturating_add(local_idx));
        }
    }
    offsets.extend(order_by_plans.iter().filter_map(|plan| match plan.target {
        JoinOrderTarget::Offset(offset) => Some(offset),
        JoinOrderTarget::Expr(_) => None,
    }));
    for offset in offsets {
        if let Some(slot) = read.get_mut(offset) {
            *slot = true;
        }
    }
    Ok(Some(read))
}

/// Reads every column of every `scope.tables` binding (in order,
/// `*`-dedup notwithstanding) into a contiguous register run — the flat
/// row [`compile_joined_sorted_scan`]'s pass 1 buffers into the sorter.
/// Returns `None` (no registers allocated) only when `scope` has no
/// tables at all — not reachable from a real `FROM` clause, but kept
/// total rather than panicking. A column `read` says nobody reads is a
/// `NULL`, so the others keep their offsets and an index holding the
/// columns read covers its table ([`read_from_index`]).
pub(super) fn emit_full_joined_row(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    scope: &Scope,
    read: Option<&[bool]>,
) -> Result<Option<i32>, CodegenError> {
    let mut first: Option<i32> = None;
    let mut offset = 0_usize;
    for binding in &scope.tables {
        for idx in 0..joined_width(&binding.schema) {
            let wanted = read.is_none_or(|read| read.get(offset).copied().unwrap_or(true));
            offset = offset.saturating_add(1);
            let r = if wanted {
                emit_join_column(em, reg, binding, idx)?
            } else {
                let r = reg.alloc();
                em.emit(Instruction::new(Opcode::Null, 0, r, 0));
                r
            };
            if first.is_none() {
                first = Some(r);
            }
        }
    }
    Ok(first)
}

/// Reconstructs `select`'s result-column projection from the flat,
/// all-bindings-concatenated pseudo record `compile_joined_sorted_scan`'s
/// pass 2 re-opens after sorting — the joined counterpart to
/// `emit_row_via_sink`/`compile_row_values`'s pseudo-cursor mode.
/// A computed result column is not re-evaluated here: pass 1 evaluated
/// it against the joined row and appended it to the record (see
/// [`compile_joined_computed_results`]), and `computed` holds each such
/// column's offset, in `select.columns` order.
pub(super) fn emit_joined_pseudo_projection(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    scope: &Scope,
    pseudo_cursor: i32,
    computed: &[usize],
) -> Result<(i32, usize), CodegenError> {
    let mut regs = Vec::new();
    let mut computed = computed.iter();
    let read_offset = |em: &mut Emitter, reg: &mut RegAlloc, abs: usize| -> i32 {
        let r = reg.alloc();
        em.emit(Instruction::new(
            Opcode::Column,
            pseudo_cursor,
            i32::try_from(abs).unwrap_or(0),
            r,
        ));
        r
    };
    for col in &select.columns {
        match col {
            ResultColumn::Star => {
                for (i, binding) in scope.tables.iter().enumerate() {
                    let suppressed = scope.dedup_star.get(i);
                    let base = joined_column_offset(scope, i)?;
                    for idx in 0..binding.schema.columns.len() {
                        let Some(name) = binding.schema.columns.get(idx) else {
                            continue;
                        };
                        if suppressed.is_some_and(|s| s.contains(&name.to_ascii_lowercase())) {
                            continue;
                        }
                        regs.push(read_offset(em, reg, base.saturating_add(idx)));
                    }
                }
            }
            ResultColumn::TableStar { table } => {
                let i = scope
                    .tables
                    .iter()
                    .position(|b| b.matches_qualifier(table))
                    .ok_or_else(|| CodegenError::UnknownColumn {
                        name: format!("{table}.*"),
                    })?;
                let base = joined_column_offset(scope, i)?;
                // `i` was just found by name in `scope.tables`, so this
                // lookup cannot miss; an empty expansion would be a bug.
                let count = scope
                    .tables
                    .get(i)
                    .map(|b| b.schema.columns.len())
                    .ok_or_else(|| CodegenError::Internal {
                        reason: format!("binding {i} for {table}.* vanished from scope"),
                    })?;
                for idx in 0..count {
                    regs.push(read_offset(em, reg, base.saturating_add(idx)));
                }
            }
            // A `COLLATE`d column (#613) projects the column's value; the
            // collation only matters to DISTINCT and ORDER BY.
            ResultColumn::Expr { expr, .. }
                if matches!(strip_collate(expr).kind, ExprKind::Column { .. }) =>
            {
                let ExprKind::Column { table, name, .. } = &strip_collate(expr).kind else {
                    continue;
                };
                let (binding_idx, local_idx) = resolve_scope_column(scope, table.as_deref(), name)?;
                let abs = joined_column_offset(scope, binding_idx)?.saturating_add(local_idx);
                regs.push(read_offset(em, reg, abs));
            }
            ResultColumn::Expr { .. } => {
                let &abs = computed.next().ok_or_else(|| CodegenError::Internal {
                    reason: "a computed result column has no offset in the sorted join record"
                        .to_string(),
                })?;
                regs.push(read_offset(em, reg, abs));
            }
        }
    }
    let Some(&first) = regs.first() else {
        return Ok((reg.alloc(), 0));
    };
    let first = pack_contiguous(em, reg, first, &regs);
    Ok((first, regs.len()))
}

/// #250: `ORDER BY` combined with a JOIN — the joined counterpart to
/// [`compile_sorted_scan`]. Pass 1 drives the same nested-loop join as
/// the unsorted path (via [`compile_join_level_for_sort`], a variant of
/// [`compile_join_level`] whose innermost emission buffers the full
/// joined row — every binding's every column, plus a trailing register
/// per computed `ORDER BY` expression — into the sorter instead of
/// emitting `ResultRow`), `WHERE`-filtered but pre-LIMIT (LIMIT applies
/// to the sorted output). Pass 2 walks the sorted buffer via an
/// `OpenPseudo` cursor over the flat record and re-projects `select`'s
/// result columns from it (see [`emit_joined_pseudo_projection`]'s
/// scope restriction), applying LIMIT/OFFSET exactly as the single-table
/// sorted path does. `DISTINCT` combined with `ORDER BY` on a joined
/// `SELECT` is rejected by the caller before this function is ever
/// reached.
#[allow(clippy::too_many_arguments)]
pub(super) fn compile_joined_sorted_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    exec_bindings: &[TableBinding],
    orig_bindings: &[TableBinding],
    pos_of: &[usize],
    levels: &[LevelPlan],
    dedup_star: &[std::collections::HashSet<String>],
    catalog: &[TableSchema],
    full_scope: &Scope,
    order_by_plans: &[JoinOrderPlan],
    sort_cursor: i32,
    pseudo_cursor: i32,
    end_label: Label,
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let sorter_open_addr = em.emit(Instruction::with_p4(
        Opcode::SorterOpen,
        sort_cursor,
        0,
        0,
        P4::None,
    ));

    let mut null_mask = vec![false; exec_bindings.len()];
    let mut matched_regs: Vec<Option<i32>> = vec![None; exec_bindings.len()];
    let mut computed = None;
    let read = sorted_columns_read(select, full_scope, order_by_plans)?;
    compile_join_level_for_sort(
        em,
        reg,
        select,
        exec_bindings,
        orig_bindings,
        pos_of,
        levels,
        dedup_star,
        &mut null_mask,
        &mut matched_regs,
        0,
        catalog,
        order_by_plans,
        sort_cursor,
        sorter_open_addr,
        read.as_deref(),
        Some(&mut computed),
    )?;

    let sort_addr = em.emit(Instruction::new(Opcode::SorterSort, sort_cursor, 0, 0));
    em.patch_p2(sort_addr, end_label);

    let limit = compile_limit_setup(em, reg, full_scope, select)?;
    let distinct_cursor = matches!(select.distinct, Some(Distinctness::Distinct)).then(|| {
        let cursor = pseudo_cursor.saturating_add(1);
        em.emit(Instruction::new(Opcode::OpenEphemeral, cursor, 0, 0));
        cursor
    });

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
    // The pseudo scope's own bindings' cursor numbers don't matter for
    // `emit_joined_pseudo_projection` (it always reads `pseudo_cursor`
    // directly at an absolute offset) — `full_scope` is passed through
    // purely for its `tables`/`dedup_star` structure.
    let (first, count) = emit_joined_pseudo_projection(
        em,
        reg,
        select,
        full_scope,
        pseudo_cursor,
        computed.as_deref().unwrap_or_default(),
    )?;
    // db-core#219 (carried over from db-core#208): `DISTINCT` combined
    // with `ORDER BY` dedups the *sorted* output on its projected result
    // columns, ahead of `LIMIT`/`OFFSET` so a suppressed duplicate never
    // counts against them -- the ephemeral index lives one cursor past
    // the sorter's pseudo cursor.
    if let Some(distinct_cursor) = distinct_cursor {
        // #613: each column under its collation.
        let collations = joined_result_collations(select, full_scope, &full_scope.dedup_star);
        emit_dedup_check(em, distinct_cursor, first, collations, row_skip);
    }
    if let Some(limit) = &limit {
        emit_offset_guard(em, limit, row_skip);
    }
    if let Some(limit) = &limit {
        emit_limit_guard(em, limit, end_label);
    }
    sink(em, reg, first, i32::try_from(count).unwrap_or(0))?;

    em.place(row_skip);
    let sorted_next = em.emit(Instruction::new(Opcode::SorterNext, sort_cursor, 0, 0));
    em.patch_p2(sorted_next, sorted_loop);
    Ok(())
}

/// Builds the [`SortKeyColumn`] list for one buffered joined row: a
/// bare-column `ORDER BY` term reads its offset straight from
/// `plan.target`, while a genuine expression is computed into its own
/// trailing register (relative to `first`, the row's leading register)
/// via [`compile_value`]. Shared by [`compile_join_level_for_sort`] (the
/// ordinary join tree's `ORDER BY` pass) and #288's
/// `compile_full_join_two_table` sorter-buffering emission points, so
/// both stay byte-for-byte identical in how a sort key is derived.
pub(super) fn compile_join_order_by_sort_keys(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    scope: &Scope,
    order_by_plans: &[JoinOrderPlan],
    first: i32,
) -> Result<Vec<SortKeyColumn>, CodegenError> {
    let mut sort_keys = Vec::with_capacity(order_by_plans.len());
    for plan in order_by_plans {
        let index = match &plan.target {
            JoinOrderTarget::Offset(off) => *off,
            JoinOrderTarget::Expr(expr) => {
                let hoisting = em.set_const_hoisting(false);
                let r = compile_value(em, reg, scope, expr);
                em.set_const_hoisting(hoisting);
                key_index(r?, first)?
            }
        };
        sort_keys.push(SortKeyColumn {
            index,
            descending: plan.descending,
            collation: plan.collation,
            nulls_first: plan.nulls_first,
        });
    }
    Ok(sort_keys)
}

/// #937: evaluates each computed result column (anything but `*`,
/// `table.*` or a bare column) against the joined row being buffered,
/// as sqlite3 does, so it lands in the sorter record past the row's
/// columns. Returns each one's offset from `first`, in `select.columns`
/// order, for [`emit_joined_pseudo_projection`] to read back after the
/// sort.
pub(super) fn compile_joined_computed_results(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    scope: &Scope,
    select: &Select,
    first: i32,
) -> Result<Vec<usize>, CodegenError> {
    let mut offsets = Vec::new();
    for col in &select.columns {
        let ResultColumn::Expr { expr, .. } = col else {
            continue;
        };
        if matches!(strip_collate(expr).kind, ExprKind::Column { .. }) {
            continue;
        }
        // Offsets are measured from `first`, so every emission point must
        // allocate the same registers: no shared (hoisted) constants.
        let hoisting = em.set_const_hoisting(false);
        let r = compile_value(em, reg, scope, expr);
        em.set_const_hoisting(hoisting);
        offsets.push(key_index(r?, first)?);
    }
    Ok(offsets)
}

/// Records the computed-result offsets one emission point produced; every
/// emission point buffers the same layout, so a second one that differs is
/// a planner bug, not a row to mis-project.
pub(super) fn record_computed_offsets(
    seen: &mut Option<Vec<usize>>,
    offsets: Vec<usize>,
) -> Result<(), CodegenError> {
    match seen {
        Some(prev) if *prev != offsets => Err(CodegenError::Internal {
            reason: format!(
                "sorted join emission points disagree on computed result offsets: \
                 {prev:?} vs {offsets:?}"
            ),
        }),
        Some(_) => Ok(()),
        None => {
            *seen = Some(offsets);
            Ok(())
        }
    }
}

/// [`compile_join_level`]'s variant for the `ORDER BY`+JOIN sorted path
/// (#250): shares the exact same traversal — including the #243
/// single-check-access seek optimization, which this variant used to miss
/// entirely back when it was a hand-forked copy of `compile_join_level`
/// (see [`super::joins::compile_join_level_traverse`]) — but the innermost
/// level buffers the full joined row plus `ORDER BY` sort keys into
/// `sort_cursor` (see [`emit_full_joined_row`]) instead of applying `LIMIT`
/// and projecting `select.columns` via [`emit_join_row`]. Only `WHERE`
/// still applies at this innermost point — `LIMIT`/`DISTINCT` apply to the
/// sorted output in [`compile_joined_sorted_scan`]'s pass 2 instead.
#[allow(clippy::too_many_arguments)]
pub(super) fn compile_join_level_for_sort(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    exec_bindings: &[TableBinding],
    orig_bindings: &[TableBinding],
    pos_of: &[usize],
    levels: &[LevelPlan],
    dedup_star: &[std::collections::HashSet<String>],
    null_mask: &mut Vec<bool>,
    matched_regs: &mut Vec<Option<i32>>,
    level: usize,
    catalog: &[TableSchema],
    order_by_plans: &[JoinOrderPlan],
    sort_cursor: i32,
    sorter_open_addr: usize,
    read: Option<&[bool]>,
    mut computed: Option<&mut Option<Vec<usize>>>,
) -> Result<(), CodegenError> {
    super::joins::compile_join_level_traverse(
        em,
        reg,
        exec_bindings,
        orig_bindings,
        pos_of,
        levels,
        dedup_star,
        null_mask,
        matched_regs,
        level,
        catalog,
        &mut |em, reg, scope| {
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
            let Some(first) = emit_full_joined_row(em, reg, scope, read)? else {
                em.place(row_skip);
                return Ok(());
            };
            let sort_keys = compile_join_order_by_sort_keys(em, reg, scope, order_by_plans, first)?;
            em.patch_p4(sorter_open_addr, P4::SortKey(sort_keys));
            // The grouped path (`None`) projects from its aggregates
            // after grouping, never per buffered row.
            if let Some(computed) = computed.as_deref_mut() {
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
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::row::planner::Stats;
    use crate::codegen::row::{IndexSchema, IndexedColumn};
    use crate::parser::ast::BinaryOp;
    use crate::parser::Span;

    fn span() -> Span {
        Span {
            line: 0,
            column: 0,
            offset: 0,
            len: 0,
        }
    }

    fn col(table: Option<&str>, name: &str) -> Expr {
        Expr {
            kind: ExprKind::Column {
                table: table.map(str::to_string),
                catalog: None,
                name: name.to_string(),
            },
            span: span(),
        }
    }

    fn lit_int(n: i64) -> Expr {
        Expr {
            kind: ExprKind::Literal(crate::parser::ast::Literal::Integer(n)),
            span: span(),
        }
    }

    fn eq(lhs: Expr, rhs: Expr) -> Expr {
        Expr {
            kind: ExprKind::Binary {
                op: BinaryOp::Eq,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            span: span(),
        }
    }

    fn schema(name: &str, columns: &[&str], indexes: Vec<IndexSchema>) -> TableSchema {
        TableSchema {
            name: name.to_string(),
            database: 0,
            root_page: 0,
            columns: columns.iter().map(|c| (*c).to_string()).collect(),
            column_types: vec![String::new(); columns.len()],
            column_collations: vec![],
            without_rowid: false,
            strict: false,
            is_virtual: false,
            sql: String::new(),
            indexes,
            partial_indexes: Vec::new(),
            rowid_alias: None,
        }
    }

    fn binding(schema: TableSchema, alias: Option<&str>) -> TableBinding {
        TableBinding {
            alias: alias.map(str::to_string),
            name: schema.name.clone(),
            schema: std::rc::Rc::new(schema),
            cursor: 0,
            forced_null: false,
            stats: Stats::default(),
        }
    }

    fn unique_index(name: &str, col: &str) -> IndexSchema {
        IndexSchema {
            name: name.to_string(),
            unique: true,
            columns: vec![IndexedColumn {
                name: col.to_string(),
                desc: false,
                collation: crate::value::Collation::Binary,
            }],
            root_page: 0,
        }
    }

    #[test]
    fn column_belongs_to_binding_qualifier_mismatch() {
        let b = binding(schema("t", &["a"], vec![]), Some("alias"));
        assert!(!column_belongs_to_binding(&b, Some("other"), "a"));
    }

    #[test]
    fn column_belongs_to_binding_no_qualifier_checks_schema() {
        let b = binding(schema("t", &["a"], vec![]), None);
        assert!(column_belongs_to_binding(&b, None, "a"));
        assert!(!column_belongs_to_binding(&b, None, "missing"));
    }

    #[test]
    fn expr_is_safe_join_probe_literal_and_param() {
        let priors: Vec<TableBinding> = vec![];
        assert!(expr_is_safe_join_probe(&lit_int(1), &priors));
        let param = Expr {
            kind: ExprKind::Param(crate::parser::ast::ParamKind::Numbered(1)),
            span: span(),
        };
        assert!(expr_is_safe_join_probe(&param, &priors));
    }

    #[test]
    fn expr_is_safe_join_probe_rejects_unknown_column() {
        let priors = vec![binding(schema("t0", &["id"], vec![]), None)];
        assert!(!expr_is_safe_join_probe(
            &col(Some("t0"), "missing"),
            &priors
        ));
    }

    #[test]
    fn expr_is_safe_join_probe_rejects_other_expr_kinds() {
        let priors: Vec<TableBinding> = vec![];
        // A binary expression is neither Literal/Param/Column.
        let expr = eq(lit_int(1), lit_int(2));
        assert!(!expr_is_safe_join_probe(&expr, &priors));
    }

    #[test]
    fn choose_join_access_rowid_seek() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        // `rowid` the keyword, on a real table (a column named `rowid`
        // would shadow it, #605).
        let t1 = TableSchema {
            root_page: 2,
            ..schema("t1", &["name"], vec![])
        };
        let t1b = binding(t1, None);
        let on_expr = eq(col(Some("t1"), "rowid"), col(Some("t0"), "id"));
        let result = choose_join_access(&t1b, &[&on_expr], &[t0]);
        assert!(matches!(result, Some(JoinAccess::Rowid(_))));
    }

    #[test]
    fn choose_join_access_none_when_not_equality() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let t1b = binding(schema("t1", &["id"], vec![]), None);
        let on_expr = col(Some("t1"), "id");
        assert!(choose_join_access(&t1b, &[&on_expr], &[t0]).is_none());
    }

    #[test]
    fn choose_join_access_none_when_neither_side_belongs() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let t1b = binding(schema("t1", &["id"], vec![]), None);
        let on_expr = eq(col(Some("other"), "x"), col(Some("t0"), "id"));
        assert!(choose_join_access(&t1b, &[&on_expr], &[t0]).is_none());
    }

    #[test]
    fn choose_join_access_none_when_probe_unsafe() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let t1b = binding(schema("t1", &["id"], vec![]), None);
        // Other side references t1 itself (not-yet-bound), unsafe.
        let on_expr = eq(col(Some("t1"), "id"), col(Some("t1"), "id"));
        assert!(choose_join_access(&t1b, &[&on_expr], &[t0]).is_none());
    }

    #[test]
    fn choose_join_access_none_when_no_matching_index() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let t1b = binding(schema("t1", &["other"], vec![]), None);
        let on_expr = eq(col(Some("t1"), "other"), col(Some("t0"), "id"));
        assert!(choose_join_access(&t1b, &[&on_expr], &[t0]).is_none());
    }

    #[test]
    fn choose_join_access_unique_index_pick() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let idx = unique_index("idx_key", "key");
        let t1b = binding(schema("t1", &["id", "key"], vec![idx]), None);
        let on_expr = eq(col(Some("t1"), "key"), col(Some("t0"), "id"));
        let result = choose_join_access(&t1b, &[&on_expr], &[t0]);
        assert!(matches!(result, Some(JoinAccess::IndexPrefix { .. })));
    }

    #[test]
    fn choose_join_access_vetoed_by_expensive_index_stats() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let idx = unique_index("idx_key", "key");
        let mut t1_schema = schema("t1", &["id", "key"], vec![idx]);
        t1_schema.name = "t1".to_string();
        let stats = Stats::from_stat1_rows(vec![
            (None, "10".to_string()),
            (Some("idx_key".to_string()), "1000 1000".to_string()),
        ]);
        let mut t1b = binding(t1_schema, None);
        t1b.stats = stats;
        let on_expr = eq(col(Some("t1"), "key"), col(Some("t0"), "id"));
        assert!(choose_join_access(&t1b, &[&on_expr], &[t0]).is_none());
    }

    #[test]
    fn choose_join_access_rhs_belongs_to_binding() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let t1b = binding(
            TableSchema {
                root_page: 2,
                ..schema("t1", &["name"], vec![])
            },
            None,
        );
        // lhs belongs to prior t0, rhs belongs to t1 -> swapped branch.
        let on_expr = eq(col(Some("t0"), "id"), col(Some("t1"), "rowid"));
        let result = choose_join_access(&t1b, &[&on_expr], &[t0]);
        assert!(matches!(result, Some(JoinAccess::Rowid(_))));
    }

    #[test]
    fn choose_auto_index_probe_requires_worthwhile_stats() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let t1b = binding(schema("t1", &["key"], vec![]), None);
        let on_expr = eq(col(Some("t1"), "key"), col(Some("t0"), "id"));
        // No stats at all -> not worthwhile.
        assert!(choose_auto_index_probe(&t1b, &[&on_expr], &[t0]).is_none());
    }

    #[test]
    fn choose_auto_index_probe_picks_when_worthwhile() {
        let t0 = binding(schema("t0", &["id"], vec![]), None);
        let stats = Stats::from_stat1_rows(vec![(None, "10000".to_string())]);
        let mut t1b = binding(schema("t1", &["id", "key"], vec![]), None);
        t1b.stats = stats;
        let on_expr = eq(col(Some("t1"), "key"), col(Some("t0"), "id"));
        let probe = choose_auto_index_probe(&t1b, &[&on_expr], &[t0]);
        assert!(probe.is_some());
        assert_eq!(probe.unwrap().key_column, 1);
    }

    #[test]
    fn choose_auto_index_probe_none_when_equality_fails() {
        let stats = Stats::from_stat1_rows(vec![(None, "10000".to_string())]);
        let mut t1b = binding(schema("t1", &["id"], vec![]), None);
        t1b.stats = stats;
        let on_expr = col(Some("t1"), "id");
        assert!(choose_auto_index_probe(&t1b, &[&on_expr], &[]).is_none());
    }

    #[test]
    fn choose_auto_index_probe_none_when_neither_side_belongs() {
        let stats = Stats::from_stat1_rows(vec![(None, "10000".to_string())]);
        let mut t1b = binding(schema("t1", &["id"], vec![]), None);
        t1b.stats = stats;
        let on_expr = eq(col(Some("other"), "x"), col(Some("other2"), "y"));
        assert!(choose_auto_index_probe(&t1b, &[&on_expr], &[]).is_none());
    }

    #[test]
    fn choose_auto_index_probe_none_when_probe_unsafe() {
        let stats = Stats::from_stat1_rows(vec![(None, "10000".to_string())]);
        let mut t1b = binding(schema("t1", &["id"], vec![]), None);
        t1b.stats = stats;
        let on_expr = eq(col(Some("t1"), "id"), col(Some("t1"), "id"));
        assert!(choose_auto_index_probe(&t1b, &[&on_expr], &[]).is_none());
    }

    #[test]
    fn joined_column_offset_sums_prior_bindings() {
        let scope = Scope {
            tables: vec![
                binding(schema("t0", &["a", "b"], vec![]), None),
                binding(schema("t1", &["c"], vec![]), None),
            ],
            ..Scope::default()
        };
        assert_eq!(joined_column_offset(&scope, 0).unwrap(), 0);
        assert_eq!(joined_column_offset(&scope, 1).unwrap(), 2);
        assert_eq!(joined_column_offset(&scope, 2).unwrap(), 3);
    }

    #[test]
    fn resolve_scope_column_finds_binding_and_local_index() {
        let scope = Scope {
            tables: vec![
                binding(schema("t0", &["a", "b"], vec![]), None),
                binding(schema("t1", &["c"], vec![]), None),
            ],
            ..Scope::default()
        };
        let (binding_idx, local_idx) = resolve_scope_column(&scope, Some("t1"), "c").unwrap();
        assert_eq!(binding_idx, 1);
        assert_eq!(local_idx, 0);
    }

    #[test]
    fn resolve_scope_column_unknown_errors() {
        let scope = Scope {
            tables: vec![binding(schema("t0", &["a"], vec![]), None)],
            ..Scope::default()
        };
        assert!(resolve_scope_column(&scope, None, "missing").is_err());
    }

    #[test]
    fn join_order_plan_ascending_offset_defaults() {
        let plan = JoinOrderPlan::ascending_offset(3, Collation::Binary);
        assert!(matches!(plan.target, JoinOrderTarget::Offset(3)));
        assert!(!plan.descending);
        assert!(plan.nulls_first);
    }

    fn empty_select(columns: Vec<ResultColumn>) -> Select {
        Select {
            with_clause: None,
            distinct: None,
            columns,
            from: None,
            where_clause: None,
            group_by: vec![],
            having: None,
            compound: vec![],
            order_by: vec![],
            limit: None,
            scope: None,
            recursion: None,
            span: span(),
        }
    }

    /// The sort target `resolve_join_order_by` gives one ORDER BY term.
    fn resolve_join_order_by_target(
        expr: &Expr,
        select: &Select,
        scope: &Scope,
    ) -> Result<JoinOrderTarget, CodegenError> {
        match named_result_column(expr, select, scope)? {
            Some(NamedColumn::Offset(abs, _)) => Ok(JoinOrderTarget::Offset(abs)),
            Some(NamedColumn::Expr(named)) => column_or_expr_target(strip_collate(&named), scope),
            None => column_or_expr_target(expr, scope),
        }
    }

    #[test]
    fn resolve_join_order_by_target_prefers_alias() {
        let select = empty_select(vec![ResultColumn::Expr {
            expr: col(Some("t0"), "a"),
            alias: Some("aliased".to_string()),
        }]);
        let scope = Scope {
            tables: vec![binding(schema("t0", &["a"], vec![]), None)],
            ..Scope::default()
        };
        let target = resolve_join_order_by_target(&col(None, "aliased"), &select, &scope).unwrap();
        assert!(matches!(target, JoinOrderTarget::Offset(0)));
    }

    #[test]
    fn resolve_join_order_by_target_non_column_becomes_expr() {
        let select = empty_select(vec![]);
        let scope = Scope::default();
        let expr = Expr {
            kind: ExprKind::Literal(crate::parser::ast::Literal::Str("k".to_string())),
            span: span(),
        };
        let target = resolve_join_order_by_target(&expr, &select, &scope).unwrap();
        assert!(matches!(target, JoinOrderTarget::Expr(_)));
    }

    #[test]
    fn resolve_join_order_by_target_reads_a_position() {
        let select = empty_select(vec![
            ResultColumn::Star,
            ResultColumn::Expr {
                expr: col(Some("t0"), "a"),
                alias: None,
            },
        ]);
        let scope = Scope {
            tables: vec![binding(schema("t0", &["a", "b"], vec![]), None)],
            ..Scope::default()
        };
        let target = resolve_join_order_by_target(&lit_int(2), &select, &scope).unwrap();
        assert!(matches!(target, JoinOrderTarget::Offset(1)));
        let target = resolve_join_order_by_target(&lit_int(3), &select, &scope).unwrap();
        assert!(matches!(target, JoinOrderTarget::Offset(0)));
        assert!(resolve_join_order_by_target(&lit_int(4), &select, &scope).is_err());
        assert!(resolve_join_order_by_target(&lit_int(0), &select, &scope).is_err());
    }

    #[test]
    fn computed_offsets_first_emission_point_sets_the_layout() {
        let mut seen = None;
        record_computed_offsets(&mut seen, vec![7, 9]).unwrap();
        record_computed_offsets(&mut seen, vec![7, 9]).unwrap();
        assert_eq!(seen, Some(vec![7, 9]));
    }

    #[test]
    fn computed_offsets_that_disagree_are_an_internal_error() {
        let mut seen = Some(vec![7, 9]);
        let err = record_computed_offsets(&mut seen, vec![7, 10]).unwrap_err();
        assert!(matches!(err, CodegenError::Internal { reason } if reason.contains("disagree")));
    }
}
