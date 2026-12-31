// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
use super::order_by::{OrderByPlan, OrderByTarget};
use super::projection::{
    compile_row_values, emit_distinct_guard, emit_row_via_sink, ResultColumnPlan,
};
use super::*;
use crate::codegen::row::planner::{is_skip_scan_worthwhile, Stats};
use crate::codegen::row::{key_index, record_width};
use std::rc::Rc;
/// LIMIT/OFFSET counters, set up once before the scan loop starts.
pub(in crate::codegen::row) struct LimitState {
    offset_reg: Option<i32>,
    limit_reg: Option<i32>,
}

pub(in crate::codegen::row) fn compile_limit_setup(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    scope: &Scope,
    select: &Select,
) -> Result<Option<LimitState>, CodegenError> {
    let Some(limit) = &select.limit else {
        return Ok(None);
    };
    let limit_reg = compile_value(em, reg, scope, &limit.limit)?;
    let offset_reg = match &limit.offset {
        Some(offset_expr) => Some(compile_value(em, reg, scope, offset_expr)?),
        None => None,
    };
    Ok(Some(LimitState {
        offset_reg,
        limit_reg: Some(limit_reg),
    }))
}

/// Emits the OFFSET skip-guard (jumping to `row_skip` while
/// `offset_reg` still has rows to skip) — call once per scanned row,
/// before deciding whether to emit it.
pub(in crate::codegen::row) fn emit_offset_guard(
    em: &mut Emitter,
    limit: &LimitState,
    row_skip: Label,
) {
    if let Some(offset_reg) = limit.offset_reg {
        let addr = em.emit(Instruction::new(Opcode::IfPos, offset_reg, 0, 1));
        em.patch_p2(addr, row_skip);
    }
}

/// Emits the LIMIT stop-guard: call once per row *before* emitting it
/// (mirroring `emit_offset_guard`'s check-before-act shape, not
/// `emit_row_via_sink`'s old post-emit position). `IfNotZero` decrements
/// `limit_reg` only while it's positive and jumps whenever it's
/// nonzero — a negative `LIMIT` (SQLite's "no limit" convention) never
/// reaches zero and always falls into that jump, staying unbounded —
/// then a `Goto` reached only when `limit_reg` has hit exactly zero
/// stops the scan before this row is ever emitted.
///
/// This ordering matters for `LIMIT 0`: the old post-emit
/// `DecrJumpZero` never got a chance to run before the *first* row was
/// already emitted, so `LIMIT 0` emitted every row instead of none
/// (#129's benchmarking incidentally caught this pre-existing bug).
pub(in crate::codegen::row) fn emit_limit_guard(
    em: &mut Emitter,
    limit: &LimitState,
    end_label: Label,
) {
    if let Some(limit_reg) = limit.limit_reg {
        let has_budget_addr = em.emit(Instruction::new(Opcode::IfNotZero, limit_reg, 0, 0));
        let stop_addr = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
        em.patch_p2(stop_addr, end_label);
        let continue_label = em.new_label();
        em.patch_p2(has_budget_addr, continue_label);
        em.place(continue_label);
    }
}

/// Call once per row *after* emitting it: stops as soon as it was the
/// last one `LIMIT` allows, as sqlite3's `DecrJumpZero` does.
/// [`emit_limit_guard`] alone only stops when a further row arrives,
/// which an endless recursive CTE may never produce.
pub(in crate::codegen::row) fn emit_limit_exit(
    em: &mut Emitter,
    limit: &LimitState,
    end_label: Label,
) {
    if let Some(limit_reg) = limit.limit_reg {
        let stop_addr = em.emit(Instruction::new(Opcode::IfNot, limit_reg, 0, 0));
        em.patch_p2(stop_addr, end_label);
    }
}

/// The two sides of a top-level `=` expression, or `None` for any other
/// shape. Used by [`try_compile_rowid_seek`] to recognize `WHERE rowid =
/// <int literal>` / `WHERE rowid = ?` (#137).
///
/// Single input reference, so lifetime elision ties both tuple elements
/// to it without an explicit `<'a>` annotation — the qualified subset
/// (`make check-mvl-limit`) forbids explicit lifetimes, and a helper taking
/// both `schema` and `expr` by reference while returning a borrow of
/// `expr` alone would need one. The caller also needs `schema` (to pick
/// the non-rowid side via [`is_rowid_reference`]), so that step happens
/// in [`try_compile_rowid_seek`] itself, which already holds both.
pub(crate) fn top_level_equality_operands(expr: &Expr) -> Option<(&Expr, &Expr)> {
    let ExprKind::Binary {
        op: BinaryOp::Eq,
        lhs,
        rhs,
    } = &expr.kind
    else {
        return None;
    };
    Some((lhs, rhs))
}

pub(crate) fn is_rowid_reference(schema: &TableSchema, expr: &Expr) -> bool {
    let ExprKind::Column { name, .. } = &expr.kind else {
        return false;
    };
    is_rowid_reference_name(schema, name)
}

fn is_rowid_reference_name(schema: &TableSchema, name: &str) -> bool {
    // Resolved the way a read is (#605): a real column named `rowid`
    // shadows the keyword (it used to seek by rowid instead), and a
    // WITHOUT ROWID table has no rowid to seek.
    column_index(schema, name).is_some_and(|idx| is_rowid_field(schema, idx))
}

/// Whether `select`'s result columns or ORDER BY read the virtual rowid
/// of `schema` (#605), so a sort record must carry it. Unsure (an
/// expression shape the walker does not look into) counts as yes.
fn reads_rowid(select: &Select, schema: &TableSchema) -> bool {
    let mut names = std::collections::HashSet::new();
    let mut bail = false;
    for column in &select.columns {
        if let ResultColumn::Expr { expr, .. } = column {
            super::aggregate::walk_expr_for_column_refs(expr, &mut names, &mut bail);
        }
    }
    for term in &select.order_by {
        super::aggregate::walk_expr_for_column_refs(&term.expr, &mut names, &mut bail);
    }
    bail || names
        .iter()
        .any(|name| column_index(schema, name) == Some(virtual_rowid_index(schema)))
}

/// An operand `top_level_equality_operands` will
/// hand to a seek/probe fast path — an integer literal or a bind
/// parameter. Anything else (a string literal needing numeric-affinity
/// coercion, a sub-expression, a named parameter) is left for the
/// ordinary scan rather than risk miscompiling a case these paths
/// weren't built to handle.
fn is_supported_seek_operand(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Literal(Literal::Integer(_))
            | ExprKind::Param(ParamKind::Anonymous | ParamKind::Numbered(_))
    )
}

/// Flattens nested top-level `OR` conjuncts of `expr` into their leaf
/// disjuncts (in left-to-right order) — mirrors [`flatten_and_conjuncts`]
/// for `OR` instead of `AND`.
fn flatten_or_disjuncts(expr: &Expr) -> Vec<&Expr> {
    match &expr.kind {
        ExprKind::Binary {
            op: BinaryOp::Or,
            lhs,
            rhs,
        } => {
            let mut disjuncts = flatten_or_disjuncts(lhs);
            disjuncts.extend(flatten_or_disjuncts(rhs));
            disjuncts
        }
        _ => vec![expr],
    }
}

/// OR-to-IN conversion (#605): when `where_expr` is a top-level `OR`
/// chain of at least two equalities, all against the same column
/// (recognized via `column_matches`) and each against a supported
/// literal/bind-parameter operand, returns that operand list — letting a
/// seek-based fast path probe once per value instead of falling back to
/// a full scan. `x = 1 OR x = 2 OR x = 3` yields `[1, 2, 3]`; any
/// disjunct that isn't a pure equality against the same column (a
/// different column, a compound sub-condition, an unsupported operand)
/// disqualifies the whole chain, since a fast path can only skip rows
/// the WHERE clause would exclude anyway — it must never accept a
/// disjunct it can't also enforce.
fn or_chain_equality_operands<F>(expr: &Expr, column_matches: F) -> Option<Vec<&Expr>>
where
    F: Fn(&Expr) -> bool,
{
    let disjuncts = flatten_or_disjuncts(expr);
    if disjuncts.len() < 2 {
        return None;
    }
    let mut operands = Vec::with_capacity(disjuncts.len());
    for disjunct in disjuncts {
        let (lhs, rhs) = top_level_equality_operands(disjunct)?;
        let operand = if column_matches(lhs) {
            rhs
        } else if column_matches(rhs) {
            lhs
        } else {
            return None;
        };
        if !is_supported_seek_operand(operand) {
            return None;
        }
        operands.push(operand);
    }
    Some(operands)
}

/// `rowid IN (<integer literal or bind parameter>, ...)` as the operands a
/// `SeekRowid` probes, one per value (#915): sqlite3 plans it as one rowid
/// seek per list member. Literal duplicates collapse so no row is emitted
/// twice, and a list of literals only is probed in ascending order, which
/// is the order sqlite3's ephemeral-index walk returns rows in. `None` for
/// `NOT IN`, an empty list, a non-rowid left side or any other member.
pub(crate) fn rowid_in_list_operands(schema: &TableSchema, where_expr: &Expr) -> Option<Vec<Expr>> {
    let ExprKind::In {
        expr,
        list,
        negated: false,
    } = &where_expr.kind
    else {
        return None;
    };
    if list.is_empty()
        || !is_rowid_reference(schema, expr)
        || !list.iter().all(is_supported_seek_operand)
    {
        return None;
    }
    let mut operands: Vec<Expr> = Vec::with_capacity(list.len());
    for value in list {
        let duplicate = matches!(value.kind, ExprKind::Literal(_))
            && operands.iter().any(|seen| seen.kind == value.kind);
        if !duplicate {
            operands.push(value.clone());
        }
    }
    let literal = |e: &Expr| match &e.kind {
        ExprKind::Literal(Literal::Integer(n)) => Some(*n),
        _ => None,
    };
    if operands.iter().all(|e| literal(e).is_some()) {
        operands.sort_by_key(|e| literal(e));
    }
    Some(operands)
}

/// Emits `Integer`/`Variable` + `SeekRowid` in place of the
/// `Rewind`/`Next` scan loop when `select`'s `WHERE` clause is a single
/// top-level equality between a rowid reference (the `rowid`/`_rowid_`/
/// `oid` keywords, or the table's actual `INTEGER PRIMARY KEY` alias
/// column) and an integer literal or bind parameter — O(log n) point
/// lookup instead of O(n) full scan (#137). Returns `Ok(true)` when the
/// fast path was taken; `Ok(false)` leaves `em`/`reg` untouched so the
/// caller falls back to the ordinary scan. Deliberately narrow —
/// secondary-index columns, ranges, and compound conditions (`AND`/`OR`)
/// all fall through to the ordinary scan and stay in V4 per the issue's
/// bounded scope.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_rowid_seek<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    sink: &mut F,
) -> Result<bool, CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    if matches!(select.distinct, Some(Distinctness::Distinct)) {
        // A single-row result is already distinct — but keeping this
        // path free of the ephemeral-index bookkeeping means it can
        // stay a straight-line seek. Not worth special-casing; DISTINCT
        // falls back to the ordinary scan.
        return Ok(false);
    }
    let Some(where_expr) = &select.where_clause else {
        return Ok(false);
    };
    let terms = super::range_scan::conjuncts(where_expr);
    let direct = rowid_seek_term(schema, &terms);
    // The seek enforces one term; every other one filters the row found.
    let mut residual: Vec<&Expr> = Vec::new();
    // #605: OR-to-IN conversion (`rowid = 1 OR rowid = 2`) when the rowid
    // isn't equated to a supported operand by a term of its own.
    let operands: Vec<Expr> = if let Some((found, operand)) = direct {
        residual = terms.clone();
        if let Some(found) = found {
            residual.remove(found);
        }
        vec![operand]
    } else if let Some(list) = rowid_in_list_operands(schema, where_expr) {
        list
    } else {
        match or_chain_equality_operands(where_expr, |e| is_rowid_reference(schema, e)) {
            Some(or_operands) => or_operands.into_iter().cloned().collect(),
            None => return Ok(false),
        }
    };

    let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    let limit = compile_limit_setup(em, reg, &scope, select)?;
    let mut probed = Probed::new(&operands, Collation::Binary, Affinity::Integer);
    let mut operands = operands.into_iter().peekable();
    while let Some(operand) = operands.next() {
        let value_reg = compile_value(em, reg, &scope, &operand)?;
        let not_found = if operands.peek().is_some() {
            em.new_label()
        } else {
            end_label
        };
        probed.skip_repeat(em, value_reg, not_found);
        let seek_addr = em.emit(Instruction::new(
            Opcode::SeekRowid,
            cursors.table,
            0,
            value_reg,
        ));
        em.patch_p2(seek_addr, not_found);

        let row_skip = em.new_label();
        for term in &residual {
            compile_cond(
                em,
                reg,
                &scope,
                term,
                CondTargets::null_is_false(Target::Fallthrough, Target::Jump(row_skip)),
            )?;
        }
        if let Some(limit) = &limit {
            emit_offset_guard(em, limit, row_skip);
        }
        if let Some(limit) = &limit {
            emit_limit_guard(em, limit, end_label);
        }
        emit_row_via_sink(em, reg, select, schema, cursors.table, false, catalog, sink)?;
        em.place(row_skip);
        if not_found != end_label {
            em.place(not_found);
        }
    }
    Ok(true)
}

/// Resolves every `select`'s result column to a bare, unqualified
/// column *name* — `*`/`schema`-qualified `table.*` expand to `schema`'s
/// own column list (#535: this is a single-table scan, so `*` means
/// exactly those columns); `None` if a `table.*` names some other table,
/// or any result column is a non-bare-column expression. Used by
/// [`try_compile_covering_index_scan`] to check "does this SELECT only
/// ever need columns an index already carries" without pulling in the
/// general projection machinery, which doesn't (yet) know how to read a
/// computed expression off an index record.
fn bare_result_column_names(select: &Select, schema: &TableSchema) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(select.columns.len());
    for col in &select.columns {
        match col {
            ResultColumn::Star => out.extend(schema.columns.iter().cloned()),
            ResultColumn::TableStar { table } if table.eq_ignore_ascii_case(&schema.name) => {
                out.extend(schema.columns.iter().cloned());
            }
            ResultColumn::Expr {
                expr:
                    Expr {
                        kind: ExprKind::Column { name, .. },
                        ..
                    },
                ..
            } => out.push(name.clone()),
            _ => return None,
        }
    }
    Some(out)
}

/// What a rowid seek runs on: the operand the first of `terms` equates the
/// rowid to, with that term's index, or else the constant of a column the
/// rowid is equated to (`rowid = a AND a = 2`, #1116), with no index, as
/// every term still has to filter.
pub(super) fn rowid_seek_term(
    schema: &TableSchema,
    terms: &[&Expr],
) -> Option<(Option<usize>, Expr)> {
    let rowid_equals = |term: &&Expr| {
        let (lhs, rhs) = top_level_equality_operands(term)?;
        if is_rowid_reference(schema, lhs) {
            Some(rhs.clone())
        } else if is_rowid_reference(schema, rhs) {
            Some(lhs.clone())
        } else {
            None
        }
    };
    let direct = terms.iter().enumerate().find_map(|(i, term)| {
        let operand = rowid_equals(term)?;
        is_supported_seek_operand(&operand).then_some((Some(i), operand))
    });
    let (found, operand) = direct.or_else(|| {
        let operand = terms.iter().find_map(|term| {
            let other = rowid_equals(term)?;
            let column = where_col(&other)?;
            terms
                .iter()
                .find_map(|t| equality_operand(t, |name| name.eq_ignore_ascii_case(column)))
        })?;
        Some((None, operand.clone()))
    })?;
    // An anonymous `?` is numbered when compiled, so one filtering after
    // the seek's own operand would be renumbered.
    let renumbered = terms
        .iter()
        .enumerate()
        .any(|(i, term)| Some(i) != found && term.to_string().contains('?'));
    (!renumbered).then_some((found, operand))
}

/// The operand `where_expr` equates `column` to, when the whole clause is
/// that one equality.
fn equality_operand<F>(where_expr: &Expr, column_matches: F) -> Option<&Expr>
where
    F: Fn(&str) -> bool,
{
    let (lhs, rhs) = top_level_equality_operands(where_expr)?;
    let is_column = |e: &Expr| where_col(e).is_some_and(&column_matches);
    let operand = if is_column(lhs) {
        rhs
    } else if is_column(rhs) {
        lhs
    } else {
        return None;
    };
    is_supported_seek_operand(operand).then_some(operand)
}

/// The values an `OR`/`IN` probe list has already walked, so one that
/// repeats an earlier one (by case, trailing spaces or a bound parameter)
/// emits no row twice.
struct Probed {
    compare: Option<P4>,
    walked: Vec<i32>,
}

impl Probed {
    fn new(operands: &[Expr], collation: Collation, affinity: Affinity) -> Self {
        let written_apart = collation == Collation::Binary
            && operands.iter().enumerate().all(|(i, o)| {
                matches!(o.kind, ExprKind::Literal(_))
                    && !operands.iter().take(i).any(|seen| seen.kind == o.kind)
            });
        Probed {
            compare: (operands.len() > 1 && !written_apart)
                .then(|| p4_coll_seq(collation, affinity)),
            walked: Vec::new(),
        }
    }

    fn skip_repeat(&mut self, em: &mut Emitter, value_reg: i32, skip: Label) {
        let Some(compare) = &self.compare else {
            return;
        };
        for earlier in &self.walked {
            let addr = em.emit(Instruction::with_p4(
                Opcode::Eq,
                *earlier,
                0,
                value_reg,
                compare.clone(),
            ));
            em.patch_p2(addr, skip);
        }
        self.walked.push(value_reg);
    }
}

fn where_col(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Column { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

/// A [`find_covering_index`] match: which of `schema.indexes` was
/// matched (by position, not reference — see that function's doc for
/// why) plus a clone of the probe operand expression(s) — more than one
/// when an OR-chain of equalities (#605) resolved to the same leading
/// column.
pub(super) struct CoveringIndexMatch {
    pub(super) index_position: usize,
    pub(super) operands: Vec<Expr>,
}

/// Finds an index of `schema` usable as a covering-index scan (#444,
/// non-`UNIQUE` indexes per #450) for `select`: `select.where_clause`
/// must be a single
/// top-level equality between the index's leading column and a
/// literal/bind-parameter operand, and every `SELECT`-list column (bare
/// columns only — see [`bare_result_column_names`]) must itself be
/// carried by that index. Returns the matched index's position in
/// `schema.indexes` plus the probe operand expression (owned, not
/// borrowed: a function taking two independent `&` parameters can't
/// return a value borrowing from either one without a named lifetime
/// tying them together, which the qualified subset forbids — see
/// `tools/mvl-limit`). Shared by [`try_compile_covering_index_scan`]
/// (which actually emits the scan) and `eqp.rs` (which only reports it),
/// so the two can never drift apart.
pub(super) fn find_covering_index(
    schema: &TableSchema,
    select: &Select,
) -> Option<CoveringIndexMatch> {
    if matches!(select.distinct, Some(Distinctness::Distinct)) {
        return None;
    }
    let where_expr = select.where_clause.as_ref()?;
    // The scan reads the index alone, so the seek must be the whole
    // `WHERE`: no other `AND`-ed term can be checked here.
    // A non-`UNIQUE` index's leading column can match more than one row
    // (#450) — `try_compile_covering_index_scan` walks every duplicate
    // via `IdxNext` after the initial `SeekIndexEq`, so uniqueness is no
    // longer a precondition here, just the leading-column match.
    let direct = schema
        .indexes
        .iter()
        .enumerate()
        .find_map(|(index_position, idx)| {
            let leading = idx.columns.first()?;
            let operand = equality_operand(where_expr, |n| n.eq_ignore_ascii_case(&leading.name))?;
            super::range_scan::equality_seeks(schema, idx, 0, operand)
                .then(|| (index_position, vec![operand.clone()]))
        });
    // #605: OR-to-IN conversion — an OR-chain of equalities all against
    // the same leading column probes once per value instead of falling
    // back to a full scan.
    let (index_position, operands) = match direct {
        Some(found) => found,
        None => schema
            .indexes
            .iter()
            .enumerate()
            .find_map(|(index_position, idx)| {
                let leading = idx.columns.first()?;
                let matches =
                    |e: &Expr| where_col(e).is_some_and(|n| n.eq_ignore_ascii_case(&leading.name));
                let operands = or_chain_equality_operands(where_expr, matches)?;
                if !operands
                    .iter()
                    .all(|o| super::range_scan::equality_seeks(schema, idx, 0, o))
                {
                    return None;
                }
                Some((index_position, operands.into_iter().cloned().collect()))
            })?,
    };
    let index = schema.indexes.get(index_position)?;
    let result_names = bare_result_column_names(select, schema)?;
    // #535: the table's own `INTEGER PRIMARY KEY` alias column (when it
    // has one) is the rowid — every index leaf entry already carries it,
    // so it's covered by *any* index on this table, not just one that
    // happens to declare it as a column.
    let rowid_col = schema.rowid_alias.and_then(|idx| schema.columns.get(idx));
    let covers = |name: &str| {
        index
            .columns
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(name))
            || rowid_col.is_some_and(|rc| rc.eq_ignore_ascii_case(name))
    };
    if !result_names.iter().all(|n| covers(n)) {
        return None;
    }
    Some(CoveringIndexMatch {
        index_position,
        operands,
    })
}

/// Emits an index-only ("covering index") scan (#444) in place of
/// `SeekRowid` + full row decode, when [`find_covering_index`] finds an
/// index that carries every column this `SELECT` needs — `SeekIndexEq`
/// (the point probe) + `Column` reads straight out of the matched index
/// entry, never touching the table cursor at all. When the index isn't
/// `UNIQUE` (#450), the initial match may have duplicate-key siblings:
/// an `IdxNext` + leading-column-still-equal recheck loop walks and
/// emits each one, falling out (to `end_label`) the first time the
/// leading column no longer matches the probe (or the index is
/// exhausted) — a `UNIQUE` index's single match still falls out the same
/// way on its very first `IdxNext`, so this subsumes #444's original
/// single-probe behavior rather than branching around it.
///
/// Returns `Ok(true)` when this fast path was taken; `Ok(false)` leaves
/// `em`/`reg` untouched so the caller falls back to the ordinary scan
/// (or [`try_compile_rowid_seek`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_covering_index_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    sink: &mut F,
) -> Result<bool, CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let Some(CoveringIndexMatch {
        index_position,
        operands,
    }) = find_covering_index(schema, select)
    else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(index_position) else {
        return Ok(false);
    };
    // Re-derived rather than threaded through `find_covering_index`'s
    // return value: `bare_result_column_names` is infallible once
    // `find_covering_index` has already returned `Some`.
    let result_names = bare_result_column_names(select, schema).unwrap_or_default();

    let index_cursor = cursors.sort;
    let root_page = crate::codegen::row::index_maintenance::valid_index_root_page(index)?;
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
    let limit = compile_limit_setup(em, reg, &scope, select)?;
    let leading_collation = index
        .columns
        .first()
        .map_or(Collation::Binary, |c| c.collation);

    // #605: one probe per resolved operand — a single value in the
    // common case, or one per value of an OR-to-IN-converted chain.
    // `not_found` is where a mismatch/exhaustion for *this* operand
    // continues: the next operand's fresh `SeekIndexEq`, or `end_label`
    // once there are no more.
    let mut probed = Probed::new(&operands, leading_collation, Affinity::Blob);
    let mut operands = operands.into_iter().peekable();
    while let Some(operand) = operands.next() {
        let not_found = if operands.peek().is_some() {
            em.new_label()
        } else {
            end_label
        };

        let value_reg = compile_value(em, reg, &scope, &operand)?;
        probed.skip_repeat(em, value_reg, not_found);
        let seek_addr = em.emit(Instruction::with_p4(
            Opcode::SeekIndexEq,
            index_cursor,
            0,
            value_reg,
            P4::SeekKey(vec![leading_collation]),
        ));
        em.patch_p2(seek_addr, not_found);

        let loop_start = em.new_label();
        em.place(loop_start);

        let row_skip = em.new_label();
        if let Some(limit) = &limit {
            emit_offset_guard(em, limit, row_skip);
        }
        if let Some(limit) = &limit {
            emit_limit_guard(em, limit, end_label);
        }

        let mut regs = Vec::with_capacity(result_names.len());
        for name in &result_names {
            let r = reg.alloc();
            match index
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(name))
            {
                Some(col_idx) => em.emit(Instruction::new(
                    Opcode::Column,
                    index_cursor,
                    i32::try_from(col_idx).unwrap_or(0),
                    r,
                )),
                // #535: not one of the index's own columns — must be the
                // rowid-alias column `covers()` (in `find_covering_index`)
                // let through, retrievable from the index leaf's own rowid
                // rather than a declared column.
                None => em.emit(Instruction::new(Opcode::IdxRowid, index_cursor, r, 0)),
            };
            regs.push(r);
        }
        let (first, count) = match regs.first() {
            Some(&first) => (first, i32::try_from(regs.len()).unwrap_or(0)),
            None => (reg.alloc(), 0),
        };
        sink(em, reg, first, count)?;

        // A `UNIQUE` index's single match falls straight out here on the
        // very first `IdxNext` (nothing shares its key); a non-`UNIQUE`
        // index's duplicate-key siblings loop back to `loop_start` for as
        // long as the leading column keeps matching the probe (#450).
        // Exhausting the index entirely (`IdxNext` failing) is handled
        // the same as a leading-column mismatch (`not_found`): either
        // way, this operand's matches are done, but another OR-chain
        // operand may still have its own fresh seek to try.
        em.place(row_skip);
        let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
        let recheck = em.new_label();
        em.patch_p2(next_addr, recheck);
        let exhausted = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
        em.patch_p2(exhausted, not_found);

        em.place(recheck);
        let leading = reg.alloc();
        em.emit(Instruction::new(Opcode::Column, index_cursor, 0, leading));
        // Reuses `leading_collation` (#500) — the same declared `COLLATE`
        // `SeekIndexEq`'s own probe comparison just above already used, so
        // the recheck never disagrees with the seek that feeds it.
        let eq_addr = em.emit(Instruction::with_p4(
            Opcode::Eq,
            leading,
            0,
            value_reg,
            p4_coll_seq(leading_collation, Affinity::Blob),
        ));
        em.patch_p2(eq_addr, loop_start);
        // Eq's fallthrough (leading column no longer matches this
        // operand's value) needs an explicit jump to `not_found` — unlike
        // the single-operand original, more code may follow in program
        // order (the next operand's own seek), so this can no longer
        // rely on physically falling into `end_label`.
        let mismatch = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
        em.patch_p2(mismatch, not_found);

        if not_found != end_label {
            em.place(not_found);
        }
    }

    Ok(true)
}

/// A [`find_skip_scan_index`] match: which of `schema.indexes` was
/// matched, the matched column's position *within that index*
/// (guaranteed `> 0` — position `0` is the leading column, already
/// handled by [`find_covering_index`]/[`try_compile_rowid_seek`]), and
/// a clone of the probe operand expression.
pub(super) struct SkipScanMatch {
    pub(super) index_position: usize,
    pub(super) column_position: usize,
    pub(super) operand: Expr,
}

/// Finds an index usable for a skip-scan (#485) over `select`:
/// `select.where_clause` must be a single top-level equality between a
/// *non-leading* column of one of `schema.indexes` and a literal/bind-
/// parameter operand, and [`is_skip_scan_worthwhile`] must judge the
/// index's leading column low-cardinality enough (per `stats`) for
/// walking the whole index to beat a full table scan. Deliberately
/// narrow, mirroring [`find_covering_index`]'s scope: an integer
/// literal or bind-parameter operand only, no `DISTINCT`, no `WITHOUT
/// ROWID` table (this path leans on `SeekRowid` to fetch the full row
/// once the index entry matches, same as
/// [`super::index_scan::try_compile_index_ordered_scan`]).
pub(super) fn find_skip_scan_index(
    schema: &TableSchema,
    select: &Select,
    stats: &Stats,
) -> Option<SkipScanMatch> {
    if matches!(select.distinct, Some(Distinctness::Distinct)) {
        return None;
    }
    if schema.without_rowid {
        return None;
    }
    let where_expr = select.where_clause.as_ref()?;
    schema
        .indexes
        .iter()
        .enumerate()
        .find_map(|(index_position, index)| {
            let column_position = index.columns.iter().position(|c| {
                equality_operand(where_expr, |n| n.eq_ignore_ascii_case(&c.name)).is_some()
            })?;
            if column_position == 0 {
                // The leading column is a covering-index/rowid-seek match,
                // not a skip-scan one.
                return None;
            }
            if !is_skip_scan_worthwhile(&index.name, stats) {
                return None;
            }
            let matched_name = &index.columns.get(column_position)?.name;
            let operand = equality_operand(where_expr, |n| n.eq_ignore_ascii_case(matched_name))?;
            if !super::range_scan::equality_seeks(schema, index, column_position, operand) {
                return None;
            }
            let operand = operand.clone();
            Some(SkipScanMatch {
                index_position,
                column_position,
                operand,
            })
        })
}

/// Compiles a skip-scan (#485): a query filtering on a non-leading
/// column of a composite index, where [`find_skip_scan_index`] judges
/// the leading column's cardinality low enough that walking the whole
/// index (`IdxRewind`/`IdxNext`) — checking the matched column on each
/// narrower index entry, then `IdxRowid` + `SeekRowid` to fetch the
/// full row only for a match — beats a full `Rewind`/`Next` table scan
/// that decodes every column of every row. Unlike real SQLite's
/// skip-scan (a genuine per-distinct-leading-value binary seek),
/// `IndexCursor::seek` in this codebase is a documented Tier 0 linear
/// scan (`src/btree/index.rs`), so this walks every index entry rather
/// than truly skipping past a large group once it stops matching — the
/// win here comes from decoding narrower index rows and only touching
/// the table for genuine matches, not from sub-linear seeking.
///
/// Returns `Ok(true)` when this fast path was taken; `Ok(false)` leaves
/// `em`/`reg` untouched so the caller falls back to the ordinary scan.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_skip_scan_index<F>(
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
    let Some(SkipScanMatch {
        index_position,
        column_position,
        operand,
    }) = find_skip_scan_index(schema, select, stats)
    else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(index_position) else {
        return Ok(false);
    };

    // No dedicated cursor slot exists for this path's index cursor —
    // reuse the sort cursor number, mirroring
    // `try_compile_index_ordered_scan`/`try_compile_covering_index_scan`
    // (neither of `SorterOpen`/`SorterInsert` ever runs on this branch).
    let index_cursor = cursors.sort;
    let root_page = crate::codegen::row::index_maintenance::valid_index_root_page(index)?;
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
    let limit = compile_limit_setup(em, reg, &scope, select)?;
    let probe_reg = compile_value(em, reg, &scope, &operand)?;

    let rewind_addr = em.emit(Instruction::new(Opcode::IdxRewind, index_cursor, 0, 0));
    em.patch_p2(rewind_addr, end_label);
    let loop_start = em.new_label();
    em.place(loop_start);

    let row_skip = em.new_label();
    let col_reg = reg.alloc();
    em.emit(Instruction::new(
        Opcode::Column,
        index_cursor,
        i32::try_from(column_position).unwrap_or(0),
        col_reg,
    ));
    let collation = index
        .columns
        .get(column_position)
        .map_or(Collation::Binary, |c| c.collation);
    let eq_addr = em.emit(Instruction::with_p4(
        Opcode::Eq,
        col_reg,
        0,
        probe_reg,
        p4_coll_seq(collation, Affinity::Blob),
    ));
    let matched = em.new_label();
    em.patch_p2(eq_addr, matched);
    let mismatch_addr = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(mismatch_addr, row_skip);

    em.place(matched);
    let rowid_reg = reg.alloc();
    em.emit(Instruction::new(
        Opcode::IdxRowid,
        index_cursor,
        rowid_reg,
        0,
    ));
    let table_seek_addr = em.emit(Instruction::new(
        Opcode::SeekRowid,
        cursors.table,
        0,
        rowid_reg,
    ));
    em.patch_p2(table_seek_addr, row_skip);

    if let Some(limit) = &limit {
        emit_offset_guard(em, limit, row_skip);
    }
    if let Some(limit) = &limit {
        emit_limit_guard(em, limit, end_label);
    }
    emit_row_via_sink(em, reg, select, schema, cursors.table, false, catalog, sink)?;

    em.place(row_skip);
    let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compile_direct_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    stats: &Stats,
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    if try_compile_rowid_seek(em, reg, select, schema, cursors, end_label, catalog, sink)? {
        return Ok(());
    }
    if try_compile_covering_index_scan(em, reg, select, schema, cursors, end_label, catalog, sink)?
    {
        return Ok(());
    }
    if super::range_scan::try_compile_between_seek(
        em, reg, select, schema, cursors, end_label, catalog, stats, sink,
    )? {
        return Ok(());
    }
    if super::range_scan::try_compile_like_prefix_seek(
        em, reg, select, schema, cursors, end_label, catalog, sink,
    )? {
        return Ok(());
    }
    if super::range_scan::try_compile_in_list_seek(
        em, reg, select, schema, cursors, end_label, catalog, sink,
    )? {
        return Ok(());
    }
    if super::range_scan::try_compile_forward_comparison_seek(
        em, reg, select, schema, cursors, end_label, catalog, stats, sink,
    )? {
        return Ok(());
    }
    if super::range_scan::try_compile_conjunct_seek(
        em, reg, select, schema, cursors, end_label, catalog, stats, sink,
    )? {
        return Ok(());
    }
    if try_compile_skip_scan_index(
        em, reg, select, schema, cursors, end_label, catalog, stats, sink,
    )? {
        return Ok(());
    }
    if matches!(select.distinct, Some(Distinctness::Distinct)) {
        em.emit(Instruction::new(
            Opcode::OpenEphemeral,
            cursors.distinct,
            0,
            0,
        ));
    }
    let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    // #306: hoist any uncorrelated WHERE-clause IN/scalar subquery out
    // of the scan loop below, materializing it exactly once here rather
    // than on every outer row.
    let hoisted = match &select.where_clause {
        Some(where_expr) => crate::codegen::row::subquery::hoist_uncorrelated_where_subqueries(
            em, reg, &scope, where_expr,
        )?,
        None => std::collections::HashMap::new(),
    };
    let scope = scope.with_hoisted(std::rc::Rc::new(hoisted));
    // #314: memoize any correlated, single-outer-column WHERE-clause
    // scalar subquery against the scan's per-row correlated value,
    // instead of re-running it on every outer row.
    let memoized = match &select.where_clause {
        Some(where_expr) => crate::codegen::row::subquery::memoize_correlated_where_subqueries(
            em, reg, &scope, schema, where_expr,
        ),
        None => std::collections::HashMap::new(),
    };
    let scope = scope.with_memoized(std::rc::Rc::new(memoized));
    let limit = compile_limit_setup(em, reg, &scope, select)?;

    let rewind_addr = em.emit(Instruction::new(Opcode::Rewind, cursors.table, 0, 0));
    em.patch_p2(rewind_addr, end_label);
    let loop_start = em.new_label();
    em.place(loop_start);

    let row_skip = em.new_label();
    if let Some(where_expr) = &select.where_clause {
        compile_cond(
            em,
            reg,
            &scope,
            where_expr,
            // `WHERE` is the boundary where SQL's three-valued logic
            // collapses to two: a predicate whose truth is unknown
            // excludes the row exactly like a false one.
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(row_skip)),
        )?;
    }
    emit_distinct_guard(
        em,
        reg,
        select,
        schema,
        cursors.table,
        false,
        cursors.distinct,
        row_skip,
        catalog,
    )?;
    if let Some(limit) = &limit {
        emit_offset_guard(em, limit, row_skip);
    }
    if let Some(limit) = &limit {
        emit_limit_guard(em, limit, end_label);
    }
    emit_row_via_sink(em, reg, select, schema, cursors.table, false, catalog, sink)?;
    if let Some(limit) = &limit {
        emit_limit_exit(em, limit, end_label);
    }

    em.place(row_skip);
    let next_addr = em.emit(Instruction::new(Opcode::Next, cursors.table, 0, 0));
    em.patch_p2(next_addr, loop_start);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compile_sorted_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    order_by_plans: &[OrderByPlan],
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    if matches!(select.distinct, Some(Distinctness::Distinct)) {
        em.emit(Instruction::new(
            Opcode::OpenEphemeral,
            cursors.distinct,
            0,
            0,
        ));
    }

    let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    // #306: same hoist as `compile_direct_scan` — see its comment.
    let hoisted = match &select.where_clause {
        Some(where_expr) => crate::codegen::row::subquery::hoist_uncorrelated_where_subqueries(
            em, reg, &scope, where_expr,
        )?,
        None => std::collections::HashMap::new(),
    };
    let scope = scope.with_hoisted(std::rc::Rc::new(hoisted));
    // #314: same memoization as `compile_direct_scan` — see its comment.
    let memoized = match &select.where_clause {
        Some(where_expr) => crate::codegen::row::subquery::memoize_correlated_where_subqueries(
            em, reg, &scope, schema, where_expr,
        ),
        None => std::collections::HashMap::new(),
    };
    let scope = scope.with_memoized(std::rc::Rc::new(memoized));

    // LIMIT/OFFSET are set up here, before the sorter opens, rather than
    // just before pass 2 — so a combined bound register is ready in time
    // to cap the sorter's buffer to the top-K rows it actually needs
    // (#129: an unbounded sort was the dominant cost of `ORDER BY ...
    // LIMIT N` on large tables). Reuses `OffsetLimit` (already
    // implemented for #89, previously unused by codegen — see this
    // module's doc comment) for its `-1`-means-unbounded convention
    // (`LIMIT -1`/no `LIMIT`), so the sorter falls back to its old
    // unbounded behavior automatically whenever the bound can't be
    // known to be safe. Bounding is skipped for `DISTINCT`: it dedupes
    // *after* the sort, so a bound applied before dedup could evict a
    // row DISTINCT would have deduped away, undercounting the result.
    let limit = compile_limit_setup(em, reg, &scope, select)?;
    let bound_reg = match limit.as_ref() {
        Some(limit_state) if !matches!(select.distinct, Some(Distinctness::Distinct)) => {
            // No OFFSET clause -> offset 0 (SQL default).
            let offset_reg = limit_state.offset_reg.unwrap_or_else(|| {
                let zero = reg.alloc();
                em.emit(Instruction::new(Opcode::Integer, 0, zero, 0));
                zero
            });
            // The grammar only accepts OFFSET inside a LIMIT clause, so a
            // limit state without a limit register is a planner bug, not a
            // bound of "register 0" (db-core#232).
            let limit_reg = limit_state
                .limit_reg
                .ok_or_else(|| CodegenError::Internal {
                    reason: "LIMIT state has an OFFSET register but no LIMIT register".to_string(),
                })?;
            let combined = reg.alloc();
            em.emit(Instruction::new(
                Opcode::OffsetLimit,
                limit_reg,
                combined,
                offset_reg,
            ));
            Some(combined)
        }
        _ => None,
    };

    // The sort-key descriptor (which register each term reads) isn't
    // known until pass 1 below actually allocates the computed-expression
    // registers, so `SorterOpen` is emitted with a placeholder P4 and
    // patched once that layout is known — it must still precede the scan
    // loop in program order.
    let mut sorter_open = Instruction::with_p4(Opcode::SorterOpen, cursors.sort, 0, 0, P4::None);
    if let Some(bound_reg) = bound_reg {
        sorter_open.p2 = bound_reg;
        sorter_open.p5 = 1;
    }
    let sorter_open_addr = em.emit(sorter_open);

    // Pass 1: buffer every matching row's full column tuple — plus a
    // trailing register per computed ORDER BY expression — into the
    // sorter, WHERE-filtered but pre-DISTINCT/LIMIT (those apply on
    // the sorted output, matching SQLite's own ORDER BY pipeline
    // shape). The trailing expression registers are never read back by
    // `sink` (it only ever projects `select.columns`), so they exist
    // purely as sort keys.
    let scan_rewind = em.emit(Instruction::new(Opcode::Rewind, cursors.table, 0, 0));
    let sort_step = em.new_label();
    em.patch_p2(scan_rewind, sort_step);
    let scan_loop = em.new_label();
    em.place(scan_loop);

    let scan_skip = em.new_label();
    if let Some(where_expr) = &select.where_clause {
        compile_cond(
            em,
            reg,
            &scope,
            where_expr,
            // `WHERE` is the boundary where SQL's three-valued logic
            // collapses to two: a predicate whose truth is unknown
            // excludes the row exactly like a false one.
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(scan_skip)),
        )?;
    }
    let (first, _schema_count) = compile_row_values(
        em,
        reg,
        schema,
        &schema
            .columns
            .iter()
            .map(|c| ResultColumnPlan::Column(c.clone()))
            .collect::<Vec<_>>(),
        cursors.table,
        false,
        catalog,
    )?;
    // #605: a table without an INTEGER PRIMARY KEY keeps its rowid in
    // the b-tree key, not in a column, so pass 2 (reading the record
    // through a pseudo-cursor) could not get it back. Store it as one
    // more field, at its virtual column index.
    if has_rowid(schema) && schema.rowid_alias.is_none() && reads_rowid(select, schema) {
        let r = reg.alloc();
        if key_index(r, first)? != virtual_rowid_index(schema) {
            return Err(CodegenError::Internal {
                reason: "the sort record's rowid field is not next to its columns".to_string(),
            });
        }
        em.emit(Instruction::new(Opcode::Rowid, cursors.table, r, 0));
    }

    // Compute every genuine-expression sort key into its own register,
    // appended after the schema-column block. A key's final register
    // need not be the highest one its expression allocates (e.g. `CASE`
    // allocates its destination before its branches), so the record's
    // span is widened to `reg`'s post-compile watermark rather than
    // trusting the last returned register — any intervening temporary
    // just becomes an unread extra field.
    let mut sort_keys = Vec::with_capacity(order_by_plans.len());
    for plan in order_by_plans {
        let index = match &plan.target {
            OrderByTarget::Column(idx) => *idx,
            OrderByTarget::Expr(expr) => {
                let r = compile_value(em, reg, &scope, expr)?;
                key_index(r, first)?
            }
        };
        sort_keys.push(SortKeyColumn {
            index,
            descending: plan.descending,
            collation: plan.collation,
            nulls_first: plan.nulls_first,
        });
    }
    em.patch_p4(sorter_open_addr, P4::SortKey(sort_keys));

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
        cursors.sort,
        record_reg,
        0,
    ));

    em.place(scan_skip);
    let scan_next = em.emit(Instruction::new(Opcode::Next, cursors.table, 0, 0));
    em.patch_p2(scan_next, scan_loop);

    // Pass 2: iterate the sorted buffer, re-deriving the schema's full
    // column tuple from each sorted record via an `OpenPseudo` cursor,
    // then apply DISTINCT/LIMIT/OFFSET and emit result columns exactly
    // as the direct-scan path does, reading from `cursors.pseudo`
    // instead of `cursors.table`.
    em.place(sort_step);
    let sort_addr = em.emit(Instruction::new(Opcode::SorterSort, cursors.sort, 0, 0));
    em.patch_p2(sort_addr, end_label);

    let sorted_loop = em.new_label();
    em.place(sorted_loop);
    let sorter_data_reg = reg.alloc();
    em.emit(Instruction::new(
        Opcode::SorterData,
        cursors.sort,
        sorter_data_reg,
        0,
    ));
    // Re-opened every iteration rather than opened once before the loop
    // with `sorter_data_reg` merely updated: `cursor.rs`'s pseudo-cursor
    // is a cheap, idempotent register-pointer rebind (no allocation or
    // I/O), and this mirrors SQLite's own per-row `OpenPseudo` re-open
    // when the underlying data register changes each iteration.
    em.emit(Instruction::new(
        Opcode::OpenPseudo,
        cursors.pseudo,
        sorter_data_reg,
        0,
    ));

    let row_skip = em.new_label();
    emit_distinct_guard(
        em,
        reg,
        select,
        schema,
        cursors.pseudo,
        true,
        cursors.distinct,
        row_skip,
        catalog,
    )?;
    if let Some(limit) = &limit {
        emit_offset_guard(em, limit, row_skip);
    }
    if let Some(limit) = &limit {
        emit_limit_guard(em, limit, end_label);
    }
    emit_row_via_sink(em, reg, select, schema, cursors.pseudo, true, catalog, sink)?;

    em.place(row_skip);
    let sorted_next = em.emit(Instruction::new(Opcode::SorterNext, cursors.sort, 0, 0));
    em.patch_p2(sorted_next, sorted_loop);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ast::{BinaryOp, Literal};
    use crate::parser::Span;

    fn span() -> Span {
        Span {
            line: 0,
            column: 0,
            offset: 0,
            len: 0,
        }
    }

    fn col(name: &str) -> Expr {
        Expr {
            kind: ExprKind::Column {
                table: None,
                catalog: None,
                name: name.to_string(),
            },
            span: span(),
        }
    }

    fn lit_int(n: i64) -> Expr {
        Expr {
            kind: ExprKind::Literal(Literal::Integer(n)),
            span: span(),
        }
    }

    fn binary(op: BinaryOp, lhs: Expr, rhs: Expr) -> Expr {
        Expr {
            kind: ExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            span: span(),
        }
    }

    fn eq(lhs: Expr, rhs: Expr) -> Expr {
        binary(BinaryOp::Eq, lhs, rhs)
    }

    fn or(lhs: Expr, rhs: Expr) -> Expr {
        binary(BinaryOp::Or, lhs, rhs)
    }

    fn resolved_ints(operands: Vec<&Expr>) -> Vec<i64> {
        operands
            .into_iter()
            .map(|e| match e.kind {
                ExprKind::Literal(Literal::Integer(n)) => n,
                _ => panic!("expected integer literal, got {e:?}"),
            })
            .collect()
    }

    /// #605: `x = 1 OR x = 2 OR x = 3` converts to the operand list
    /// `[1, 2, 3]` for a fast path to probe once per value.
    #[test]
    fn or_chain_equality_operands_collects_same_column_chain() {
        let where_expr = or(
            or(eq(col("x"), lit_int(1)), eq(col("x"), lit_int(2))),
            eq(col("x"), lit_int(3)),
        );
        let operands =
            or_chain_equality_operands(&where_expr, |e| where_col(e) == Some("x")).unwrap();
        assert_eq!(resolved_ints(operands), vec![1, 2, 3]);
    }

    /// A disjunct against a *different* column disqualifies the whole
    /// chain — a fast path that only probes `x` can't also enforce `y`.
    #[test]
    fn or_chain_equality_operands_rejects_mixed_columns() {
        let where_expr = or(eq(col("x"), lit_int(1)), eq(col("y"), lit_int(2)));
        assert!(or_chain_equality_operands(&where_expr, |e| where_col(e) == Some("x")).is_none());
    }

    /// A single equality (no `OR` at all) is not an OR-chain — that
    /// shape is handled by the direct-equality path instead.
    #[test]
    fn or_chain_equality_operands_rejects_non_chain() {
        let where_expr = eq(col("x"), lit_int(1));
        assert!(or_chain_equality_operands(&where_expr, |e| where_col(e) == Some("x")).is_none());
    }

    /// A non-equality disjunct (`x < 5`) disqualifies the whole chain —
    /// a fast path built only for point probes can't also enforce it.
    #[test]
    fn or_chain_equality_operands_rejects_non_equality_disjunct() {
        let where_expr = or(
            eq(col("x"), lit_int(1)),
            binary(BinaryOp::Lt, col("x"), lit_int(5)),
        );
        assert!(or_chain_equality_operands(&where_expr, |e| where_col(e) == Some("x")).is_none());
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::select::is_rowid_reference;
    use crate::codegen::row::{IndexSchema, IndexedColumn, TableSchema};
    use crate::parser::ast::{Expr, ExprKind};
    use crate::parser::Span;
    use crate::value::Collation;

    fn column_expr(name: &str) -> Expr {
        Expr {
            kind: ExprKind::Column {
                table: None,
                catalog: None,
                name: name.to_string(),
            },
            span: Span {
                line: 0,
                column: 0,
                offset: 0,
                len: 0,
            },
        }
    }

    /// Table `t(a <a_type>, b TEXT)` rooted at page 2, with one index `idx`
    /// on `a` (root page 3) when `indexed`, and `a` as the rowid alias when
    /// `alias`.
    fn schema(a_type: &str, indexed: bool, alias: bool) -> TableSchema {
        let indexes = if indexed {
            vec![IndexSchema {
                name: "idx".to_string(),
                unique: false,
                columns: vec![IndexedColumn {
                    name: "a".to_string(),
                    desc: false,
                    collation: Collation::Binary,
                }],
                root_page: 3,
            }]
        } else {
            vec![]
        };
        TableSchema {
            name: "t".to_string(),
            root_page: 2,
            columns: vec!["a".to_string(), "b".to_string()],
            column_types: vec![a_type.to_string(), "TEXT".to_string()],
            column_collations: vec![Collation::Binary, Collation::Binary],
            sql: format!("CREATE TABLE t (a {a_type}, b TEXT)"),
            indexes,
            partial_indexes: Vec::new(),
            rowid_alias: if alias { Some(0) } else { None },
            ..Default::default()
        }
    }

    // --- limit_scan_101: rowid / _rowid_ / oid ----------------------------
    #[test]
    fn rowid_reference_name_rowid_is_a_rowid_reference() {
        assert!(is_rowid_reference(
            &schema("INTEGER", false, false),
            &column_expr("ROWID")
        ));
    }

    #[test]
    fn rowid_reference_name_underscore_rowid_is_a_rowid_reference() {
        assert!(is_rowid_reference(
            &schema("INTEGER", false, false),
            &column_expr("_rowid_")
        ));
    }

    #[test]
    fn rowid_reference_name_oid_is_a_rowid_reference() {
        assert!(is_rowid_reference(
            &schema("INTEGER", false, false),
            &column_expr("oid")
        ));
    }

    #[test]
    fn rowid_reference_name_ordinary_column_without_alias_is_not() {
        assert!(!is_rowid_reference(
            &schema("INTEGER", false, false),
            &column_expr("b")
        ));
    }
    // limit_scan rowid_in_list_operands: `list.is_empty() || !is_rowid_reference(..)
    // || !list.iter().all(is_supported_seek_operand)` (#915).
    fn in_list_where(sql: &str) -> Expr {
        match crate::parser::row::parse_select(sql) {
            crate::parser::row::ParseOutcome::Accepted(select) => {
                select.where_clause.expect("a WHERE clause")
            }
            other => panic!("{sql:?} must parse, got {other:?}"),
        }
    }

    #[test]
    fn mcdc__codegen_row_select_limit_scan_rowid_in_list_operands_b5c2c7fa__v1_rowid_with_integer_members_is_probed_in_order(
    ) {
        let w = in_list_where("SELECT a FROM t WHERE rowid IN (3, 1, 3)");
        let ops = super::rowid_in_list_operands(&schema("INTEGER", false, false), &w).unwrap();
        assert_eq!(ops.len(), 2);
    }

    #[test]
    fn mcdc__codegen_row_select_limit_scan_rowid_in_list_operands_b5c2c7fa__v2_an_empty_list_is_not_planned(
    ) {
        let mut w = in_list_where("SELECT a FROM t WHERE rowid IN (3)");
        if let ExprKind::In { list, .. } = &mut w.kind {
            list.clear();
        }
        assert!(super::rowid_in_list_operands(&schema("INTEGER", false, false), &w).is_none());
    }

    #[test]
    fn mcdc__codegen_row_select_limit_scan_rowid_in_list_operands_b5c2c7fa__v3_a_non_rowid_column_is_not_planned(
    ) {
        let w = in_list_where("SELECT a FROM t WHERE b IN (3, 4)");
        assert!(super::rowid_in_list_operands(&schema("INTEGER", false, false), &w).is_none());
    }

    #[test]
    fn mcdc__codegen_row_select_limit_scan_rowid_in_list_operands_b5c2c7fa__v4_a_text_member_is_not_planned(
    ) {
        let w = in_list_where("SELECT a FROM t WHERE rowid IN (3, 'x')");
        assert!(super::rowid_in_list_operands(&schema("INTEGER", false, false), &w).is_none());
    }
}
