// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Real-index range-seek fast paths (#606, ADR-0034): `col BETWEEN lo AND
//! hi`, `col LIKE 'prefix%'`/`col GLOB 'prefix*'`, and `col IN (v1, ...)`
//! against a single-column-indexed `WHERE` clause each get an
//! index-b-tree seek in place of a full `Rewind`/`Next` scan +
//! per-row filter. Each fast path is narrowly pattern-matched, mirroring
//! `limit_scan.rs`'s `try_compile_rowid_seek`/
//! `try_compile_covering_index_scan` — anything outside the recognized
//! shape returns `Ok(false)` and leaves `em`/`reg` untouched, so the
//! caller falls back to the ordinary scan and the existing `BETWEEN`/
//! `IN`/`LIKE` filter lowering in `src/codegen/expr/cond.rs` is used
//! unchanged.
//!
//! `BETWEEN`/`IN` walk `[lo, hi]`/`{v1, v2, ...}` using the new
//! `SeekIndexGE`/`IdxCompareGT` opcodes (see ADR-0034): `SeekIndexGE`
//! seeks to the range floor, then an `IdxNext` loop guarded by
//! `IdxCompareGT` (checked at the top of each iteration) stops once the
//! walk passes the upper bound.
//!
//! `LIKE 'prefix%'` reuses the same `SeekIndexGE`/`IdxCompareGT` pair
//! rather than a dedicated prefix-compare opcode: the seek floor is the
//! prefix itself, and the upper bound is `prefix` with the maximum
//! Unicode scalar value (`char::MAX`, U+10FFFF) appended. Any string
//! that starts with `prefix` followed by further characters sorts
//! strictly below `prefix + char::MAX` (its first extra character can
//! only be `char::MAX` itself in the same, practically nonexistent,
//! edge case that would also confuse SQLite's own byte-increment
//! upper-bound trick), and `prefix` itself (no suffix, matching `LIKE
//! 'prefix%'` per its trailing `%` matching zero characters) sorts
//! below `prefix + char::MAX` as a strict prefix always sorts before a
//! longer string sharing that prefix. This keeps the upper-bound
//! representation a plain `Value::Text` usable with the same
//! `IdxCompareGT` opcode BETWEEN already needs, rather than a second
//! bespoke byte-prefix-compare primitive.
use super::limit_scan::{compile_limit_setup, emit_limit_guard, emit_offset_guard};
use super::projection::emit_row_via_sink;
use super::*;
use crate::codegen::row::planner::{range_seek_beats_scan, RangeBound, Stats};
use crate::parser::ast::{BinaryOp, UnaryOp};
use crate::parser::Span;
use crate::value::Value;
use crate::vm::row::{affinity_of, apply_affinity, Affinity};
use std::rc::Rc;

fn dummy_span() -> Span {
    Span {
        line: 0,
        column: 0,
        offset: 0,
        len: 0,
    }
}

fn literal_expr(lit: Literal) -> Expr {
    Expr {
        kind: ExprKind::Literal(lit),
        span: dummy_span(),
    }
}

pub(super) fn where_col(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Column { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

/// The `name` text of the index key column that `expr` is the expression
/// of (#945): an index on `lower(a)` serves `WHERE lower(a) = ?`. The
/// match is structural (both sides parsed and printed), never by raw text,
/// so `lower( a )` matches and `lower(b)` does not. Only a leading key
/// column that is no table column is an expression.
fn expression_index_key(schema: &TableSchema, expr: &Expr) -> Option<String> {
    use crate::parser::row::error::ParseOutcome;
    if matches!(
        expr.kind,
        ExprKind::Column { .. } | ExprKind::Literal(_) | ExprKind::Param(_)
    ) {
        return None;
    }
    let wanted = expr.to_string();
    schema.indexes.iter().find_map(|index| {
        let col = index.columns.first()?;
        if col.name.is_empty()
            || schema
                .columns
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&col.name))
        {
            return None;
        }
        let ParseOutcome::Accepted(select) =
            crate::parser::row::parse_select(&format!("SELECT {}", col.name))
        else {
            return None;
        };
        match select.columns.first()? {
            crate::parser::ast::ResultColumn::Expr { expr: key, .. }
                if key.to_string() == wanted =>
            {
                Some(col.name.clone())
            }
            _ => None,
        }
    })
}

/// The index-lookup key of a `WHERE` operand: a plain column's name, or
/// the text of the index expression it equals ([`expression_index_key`]).
fn where_key(schema: &TableSchema, expr: &Expr) -> Option<String> {
    where_col(expr)
        .map(str::to_string)
        .or_else(|| expression_index_key(schema, expr))
}

/// What `EXPLAIN QUERY PLAN` calls the key term: the column, or sqlite3's
/// `<expr>` for an expression.
fn eqp_term(col: &Expr, key: &str) -> String {
    if where_col(col).is_some() {
        key.to_string()
    } else {
        "<expr>".to_string()
    }
}

/// Same operand restriction as `limit_scan.rs`'s fast paths: a literal
/// (int/float/string — string included here since `BETWEEN`/`IN` over a
/// text column is common, unlike the rowid-seek path's integer-only
/// scope) or a bind parameter. Anything else (a sub-expression, a named
/// parameter) falls back to the ordinary scan.
///
/// Does NOT by itself guarantee the literal is safe to seek with — a
/// seek builds a raw probe key compared byte-for-byte against what's
/// already stored in the index (itself built with the indexed column's
/// declared affinity applied at `INSERT` time), unlike the ordinary
/// filter path's `Eq`/`Ge`/`Le` opcodes, which apply *comparison*
/// affinity dynamically at compare time from both operands' types. A
/// literal whose storage class doesn't already match the column's
/// affinity (e.g. the string `'10'` against an `INTEGER`-affinity
/// column) would silently seek to the wrong place — SQLite's own
/// affinity-coercion rules (well-formed numeric text only) aren't
/// reproduced here. [`operand_matches_column_affinity`] is the
/// additional check every fast path in this file layers on top of this
/// one before trusting an operand.
pub(super) fn is_supported_operand(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Literal(
            Literal::Integer(_) | Literal::Float(..) | Literal::Str(_) | Literal::Blob(_)
        ) | ExprKind::Param(ParamKind::Anonymous | ParamKind::Numbered(_))
    )
}

/// #280's widened bound eligibility: anything [`is_supported_operand`]
/// already accepts, plus anything "constant for the duration of the
/// scan" — an uncorrelated scalar subquery (no reference to `scope`'s
/// own table or anything outside its own `FROM`, checked by
/// [`subquery_hoistable`]), or an expression built purely out of such
/// constants (`CAST`, unary `-`/`+`, `COLLATE`, parens, and binary
/// arithmetic). A correlated subquery is *not* loop-constant (its value
/// can differ per outer row, which a seek computed once before the loop
/// can't account for), so it's rejected same as any other unsupported
/// shape — matching this file's existing "return `Ok(false)`, fall back
/// to the ordinary scan" convention for anything it doesn't recognize.
pub(super) fn is_constant_operand(expr: &Expr, scope: &Scope) -> bool {
    match &expr.kind {
        ExprKind::Subquery(subquery) => {
            crate::codegen::row::subquery::subquery_hoistable(subquery, scope)
        }
        ExprKind::Unary { expr: e, .. } | ExprKind::Cast { expr: e, .. } | ExprKind::Paren(e) => {
            is_constant_operand(e, scope)
        }
        // Any other collation changes what compares equal, so the
        // `BINARY` index cannot answer it.
        ExprKind::Collate { expr: e, collation } => {
            collation.eq_ignore_ascii_case("BINARY") && is_constant_operand(e, scope)
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            is_constant_operand(lhs, scope) && is_constant_operand(rhs, scope)
        }
        _ => is_supported_operand(expr),
    }
}

/// Whether `operand`'s literal storage class already matches
/// `column_affinity` closely enough that building a raw seek probe from
/// it — with no affinity coercion applied — compares correctly against
/// what's actually stored in the index. A bind parameter is passed
/// through uncheckable at compile time (same accepted risk every other
/// equality fast path in `limit_scan.rs` already takes for `Param`
/// operands); only a `Literal` operand is actually constrained here.
/// See [`is_supported_operand`]'s doc for why this check exists.
pub(super) fn operand_matches_column_affinity(expr: &Expr, column_affinity: Affinity) -> bool {
    match &expr.kind {
        ExprKind::Literal(Literal::Integer(_) | Literal::Float(..)) => matches!(
            column_affinity,
            Affinity::Integer | Affinity::Real | Affinity::Numeric
        ),
        ExprKind::Literal(Literal::Str(_)) => matches!(column_affinity, Affinity::Text),
        // #695: no affinity ever converts a BLOB operand, on either side
        // of the comparison, so its raw bytes already compare correctly
        // (memcmp, after every other storage class) against whatever the
        // index holds.
        ExprKind::Literal(Literal::Blob(_)) => true,
        // #280: a bind parameter's storage class is genuinely unknowable
        // here, so it's passed through uncheckable, same accepted risk
        // as `Param` above. A subquery/arithmetic-composed constant
        // operand (only reachable via `is_constant_operand`, never
        // `is_supported_operand` alone) is the same kind of unknowable
        // at compile time -- its runtime value's storage class isn't
        // fixed by its shape the way a literal's is -- so it gets the
        // same pass-through rather than a coercion this file doesn't
        // implement yet (no VM opcode applies column affinity to an
        // already-computed register; see #280's follow-up).
        ExprKind::Param(_)
        | ExprKind::Subquery(_)
        | ExprKind::Unary { .. }
        | ExprKind::Cast { .. }
        | ExprKind::Collate { .. }
        | ExprKind::Paren(_)
        | ExprKind::Binary { .. } => true,
        _ => false,
    }
}

/// [`affinity_of`] for `col_name`'s declared type in `schema`, defaulting
/// to [`Affinity::Blob`] (SQLite's own default for a column with no
/// declared type) if the name can't be resolved — callers only reach
/// this after [`find_leading_index`] already confirmed the column
/// exists, so an unresolved name here would be a schema/index
/// inconsistency, not a normal fallback path; defaulting to `Blob`
/// (never matches a `Literal` operand in
/// [`operand_matches_column_affinity`]) just means such an
/// inconsistency falls back to the ordinary scan rather than panicking.
fn column_affinity(schema: &TableSchema, col_name: &str) -> Affinity {
    schema
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(col_name))
        .and_then(|i| schema.column_types.get(i))
        .map_or(Affinity::Blob, |ty| affinity_of(ty))
}

/// Finds the position (into `schema.indexes`) of an index whose
/// *leading* column matches `col_name` — mirrors
/// `limit_scan.rs::find_covering_index`'s index lookup. Only the
/// leading column of the match is ever probed/compared by the opcodes
/// these fast paths emit, so a multi-column index still works (just as
/// a leading-column-only lookup). Returns a position rather than a
/// borrowed `&IndexSchema` (an explicit lifetime parameter would be
/// needed to return one, past this codebase's qualified-language-subset
/// limit, `tools/mvl-limit`) — every caller already re-fetches via
/// `schema.indexes.get(position)` right after.
///
/// Only a `BINARY`-collated leading column qualifies (#298): the index
/// b-tree is stored and searched in BINARY order (`storage::row::btree::
/// index`, Tier 0), so a `SeekIndexGE`/`IdxCompareGT` walk keyed on a
/// `NOCASE`/`RTRIM` column would descend to the wrong leaf and stop at the
/// wrong entry -- `WHERE name = 'alice'` on a `NOCASE` index returned zero
/// rows for `Alice`/`alice`/`ALICE`. Such indexes fall back to the
/// ordinary scan (whose `Eq` filter applies the collation), same as an
/// unindexed column would.
pub(super) fn find_leading_index(
    schema: &TableSchema,
    col_name: &str,
    collation: Collation,
) -> Option<usize> {
    schema.indexes.iter().position(|idx| {
        !idx.columns.iter().any(|c| c.desc)
            && idx
                .columns
                .first()
                .is_some_and(|c| c.name.eq_ignore_ascii_case(col_name) && c.collation == collation)
    })
}

/// Whether an equality with `operand` may seek column `position` of
/// `index` comparing raw values: the key is in the column's own collation,
/// and no `TEXT` affinity has to convert a literal first. `DESC` indexes
/// are not seeked.
pub(super) fn equality_seeks(
    schema: &TableSchema,
    index: &IndexSchema,
    position: usize,
    operand: &Expr,
) -> bool {
    !index.columns.iter().any(|c| c.desc)
        && index.columns.get(position).is_some_and(|c| {
            c.collation == column_collation(schema, &c.name)
                && !(matches!(operand.kind, ExprKind::Literal(_))
                    && column_affinity(schema, &c.name) == Affinity::Text)
        })
}

/// The declared collation of `col_name`, `BINARY` for an index expression.
fn column_collation(schema: &TableSchema, col_name: &str) -> Collation {
    schema
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(col_name))
        .and_then(|i| schema.column_collations.get(i))
        .copied()
        .unwrap_or_default()
}

/// The collation `cmp`, a comparison on the column `col_name`, compares by:
/// an explicit `COLLATE` (left operand first), else the column's own. `IN`
/// takes the left operand's; `LIKE`/`GLOB` always compare bytes. `None`
/// when the two bounds of a `BETWEEN` disagree. A seek answers `cmp` only
/// through an index ordered by this collation.
fn comparison_collation(schema: &TableSchema, col_name: &str, cmp: &Expr) -> Option<Collation> {
    let declared = column_collation(schema, col_name);
    match &cmp.kind {
        ExprKind::Binary { lhs, rhs, .. } => Some(
            collation_of(lhs)
                .or_else(|| collation_of(rhs))
                .unwrap_or(declared),
        ),
        ExprKind::Between { expr, lo, hi, .. } => {
            let bound = |b: &Expr| {
                collation_of(expr)
                    .or_else(|| collation_of(b))
                    .unwrap_or(declared)
            };
            (bound(lo) == bound(hi)).then(|| bound(lo))
        }
        ExprKind::Like { .. } => Some(Collation::Binary),
        _ => Some(declared),
    }
}

/// `expr` without its `COLLATE` wrappers, which [`comparison_collation`]
/// has already accounted for.
fn uncollate(expr: &Expr) -> &Expr {
    match &expr.kind {
        ExprKind::Collate { expr: inner, .. } => uncollate(inner),
        ExprKind::Paren(inner) if collation_of(expr).is_some() => uncollate(inner),
        _ => expr,
    }
}

/// Opens `index` on `cursors.sort` (reused across every fast path in
/// this file, mirroring `limit_scan.rs`/`index_scan.rs`'s own reuse of
/// that cursor slot — none of these paths ever run alongside a sort),
/// in `database` (the indexed table's [`TableSchema::database_p3`]).
fn open_index_cursor(
    em: &mut Emitter,
    index: &IndexSchema,
    index_cursor: i32,
    database: i32,
) -> Result<(), CodegenError> {
    let root_page = crate::codegen::row::index_maintenance::valid_index_root_page(index)?;
    let mut open_instr = Instruction::new(Opcode::OpenRead, index_cursor, root_page, database);
    open_instr.p5 = 1;
    if let Some(key) = crate::codegen::row::index_maintenance::index_sort_key(index) {
        open_instr.p4 = P4::SortKey(key);
    }
    em.emit(open_instr);
    Ok(())
}

/// Every select-list column, when it's a bare unqualified column
/// reference (`ResultColumn::Expr` wrapping `ExprKind::Column{table:
/// None, catalog: None, ..}`) — the shape every fast path in this file
/// is profiled against (`SELECT id, n, x, ... FROM t WHERE ...`), and
/// the only shape [`emit_matched_row`]'s indexed-column substitution
/// (#664) knows how to recognize. `None` for `*`/`tbl.*`, a qualified
/// reference, or any computed expression — [`emit_matched_row`] falls
/// back to the ordinary full-row read via [`emit_row_via_sink`] for
/// those, exactly as before this optimization existed.
fn bare_column_names(select: &Select) -> Option<Vec<&str>> {
    select
        .columns
        .iter()
        .map(|col| match col {
            ResultColumn::Expr {
                expr:
                    Expr {
                        kind:
                            ExprKind::Column {
                                table: None,
                                catalog: None,
                                name,
                            },
                        ..
                    },
                ..
            } => Some(name.as_str()),
            _ => None,
        })
        .collect()
}

/// Reads `idx`'s value from `index_cursor`'s own leading key column
/// (position 0) into `dest`, instead of [`emit_column_read`]'s ordinary
/// read off the table cursor (#664) — every fast path in this file
/// positions its index cursor on an entry whose key already carries the
/// one column the seek matched against, so re-reading that same column
/// a moment later off the table row `IdxRowid`+`SeekRowid` just fetched
/// is a wholly redundant round trip (the table lookup itself still
/// stands: every *other* selected column still only lives in the table
/// row). Mirrors `emit_column_read`'s REAL-affinity fixup (#143) since
/// this is still logically that same schema column, just sourced from a
/// different cursor; the rowid-alias case never arises here — a
/// rowid-alias column is never itself indexed as an ordinary index
/// column, so [`emit_matched_row`] never requests it.
fn emit_indexed_column_read(
    em: &mut Emitter,
    schema: &TableSchema,
    index_cursor: i32,
    idx: usize,
    dest: i32,
) {
    em.emit(Instruction::new(Opcode::Column, index_cursor, 0, dest));
    if schema
        .column_types
        .get(idx)
        .is_some_and(|t| affinity_of(t) == Affinity::Real)
    {
        em.emit(Instruction::new(Opcode::RealAffinity, dest, 0, 0));
    }
}

/// Emits the shared "fetch the full row and hand it to `sink`" tail
/// every fast path in this file uses once the index cursor is
/// positioned on a matching entry: `IdxRowid` + `SeekRowid` (jumping to
/// `row_skip` if the table row is somehow missing), then LIMIT/OFFSET
/// guards, then the row projection. `indexed_col_name` is the column
/// this fast path's seek matched against (already sitting in
/// `index_cursor`'s key) — when every select-list column is a bare
/// reference ([`bare_column_names`]), that one column is read straight
/// from the index cursor instead of the table row (#664); any other
/// select-list shape falls back to [`emit_row_via_sink`]'s ordinary
/// full-row read, unchanged from before this optimization existed.
#[allow(clippy::too_many_arguments)]
fn emit_matched_row<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    index_cursor: i32,
    indexed_col_name: &str,
    limit: &Option<super::limit_scan::LimitState>,
    row_skip: Label,
    end_label: Label,
    catalog: &[TableSchema],
    residual: &[&Expr],
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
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

    // #695: terms of a conjunction the index walk did not enforce.
    if !residual.is_empty() {
        let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
        for term in residual {
            compile_cond(
                em,
                reg,
                &scope,
                term,
                CondTargets::null_is_false(Target::Fallthrough, Target::Jump(row_skip)),
            )?;
        }
    }

    if let Some(limit) = limit {
        emit_offset_guard(em, limit, row_skip);
    }
    if let Some(limit) = limit {
        emit_limit_guard(em, limit, end_label);
    }

    if let Some(names) = bare_column_names(select) {
        let mut first = None;
        for name in &names {
            let idx = column_index(schema, name).ok_or_else(|| CodegenError::UnknownColumn {
                name: (*name).to_string(),
            })?;
            let r = reg.alloc();
            if name.eq_ignore_ascii_case(indexed_col_name) && schema.rowid_alias != Some(idx) {
                emit_indexed_column_read(em, schema, index_cursor, idx, r);
            } else {
                emit_column_read(em, schema, cursors.table, idx, r)?;
            }
            first.get_or_insert(r);
        }
        let first = first.unwrap_or_else(|| reg.alloc());
        return sink(em, reg, first, i32::try_from(names.len()).unwrap_or(0));
    }
    emit_row_via_sink(em, reg, select, schema, cursors.table, false, catalog, sink)
}

/// Compiles `WHERE col BETWEEN lo AND hi` (`col` a plain column with a
/// matching index, `lo`/`hi` literals or bind parameters) as a
/// `SeekIndexGE(lo)` + `IdxCompareGT(hi)`-guarded `IdxNext` walk, in
/// place of the ordinary `Rewind`/`Next` scan + `compile_cond`'s
/// `Ge`/`Le` filter (`src/codegen/expr/cond.rs`, untouched, still used
/// for every other shape). Returns `Ok(false)` — `em`/`reg` untouched —
/// for `NOT BETWEEN`, a non-column `expr`, an unindexed column, an
/// unsupported operand, `DISTINCT`, or any WHERE clause that isn't a
/// single top-level `BETWEEN`.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_between_seek<F>(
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
    if matches!(select.distinct, Some(Distinctness::Distinct)) {
        return Ok(false);
    }
    let Some(where_expr) = &select.where_clause else {
        return Ok(false);
    };
    let Some((col, lo, hi, equality)) = as_bounds_with(where_expr, expr_sides(schema, where_expr))
    else {
        return Ok(false);
    };
    let Some(col_name) = where_key(schema, col) else {
        return Ok(false);
    };
    let col_name = col_name.as_str();
    let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    if !is_constant_operand(lo, &scope) || !is_constant_operand(hi, &scope) {
        return Ok(false);
    }
    let Some(collation) = comparison_collation(schema, col_name, where_expr) else {
        return Ok(false);
    };
    if !equality && collation != Collation::Binary {
        return Ok(false);
    }
    let Some(index_position) = find_leading_index(schema, col_name, collation) else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(index_position) else {
        return Ok(false);
    };
    let affinity = column_affinity(schema, col_name);
    // An index expression has no affinity: its operand compares raw.
    // (Kept nested, not collapsed: the inner `||` is an MC/DC obligation whose
    // tagged vectors name it.)
    #[allow(clippy::collapsible_if)]
    if where_col(col).is_some() {
        if !operand_matches_column_affinity(lo, affinity)
            || !operand_matches_column_affinity(hi, affinity)
        {
            return Ok(false);
        }
    }
    // #498: an equality probe is never demoted; a closed range is, when
    // the histogram says it covers most of the table.
    if !equality
        && !range_seek_wins(
            schema,
            index_position,
            Some((lo, true)),
            Some((hi, true)),
            false,
            stats,
        )
    {
        return Ok(false);
    }
    let leading_collation = index
        .columns
        .first()
        .map_or(Collation::Binary, |c| c.collation);

    let index_cursor = cursors.sort;
    open_index_cursor(em, index, index_cursor, schema.database_p3())?;

    let limit = compile_limit_setup(em, reg, &scope, select)?;
    let lo_reg = compile_value(em, reg, &scope, lo)?;
    // `col = lit` (#298): one bound, evaluated once.
    let hi_reg = if std::ptr::eq(lo, hi) {
        lo_reg
    } else {
        compile_value(em, reg, &scope, hi)?
    };
    emit_bounded_index_walk(
        em,
        index_cursor,
        lo_reg,
        hi_reg,
        leading_collation,
        end_label,
        |em, row_skip| {
            emit_matched_row(
                em,
                reg,
                select,
                schema,
                cursors,
                index_cursor,
                col_name,
                &limit,
                row_skip,
                end_label,
                catalog,
                &[],
                sink,
            )
        },
    )?;
    Ok(true)
}

/// #666: `UPDATE`/`DELETE`'s row-scan equivalent of
/// [`try_compile_forward_comparison_seek`]/[`try_compile_between_seek`],
/// stripped of `SELECT`-only concerns (`DISTINCT`, LIMIT/OFFSET,
/// projection) — recognizes the same two WHERE shapes (`col >/>=/</<=
/// lit` and `col BETWEEN lo AND hi` against a leading-indexed column)
/// and emits the same `SeekIndexGE`/`IdxCompareGT`/`IdxNext` walk, but
/// calls `sink` once per matching *index* entry instead of fetching the
/// full table row itself — `sink` is responsible for turning that into
/// a table-row action (typically `IdxRowid` + `SeekRowid` onto
/// `row_skip` on a miss, then the caller's own per-row body). Returns
/// `Ok(false)` — `em`/`reg` untouched — for any unrecognized shape,
/// exactly like its `SELECT` counterparts.
/// Which index [`try_compile_range_row_seek`] would walk for `where_expr`
/// (position in `schema.indexes`), or `None` when it returns `Ok(false)`
/// -- the eligibility half of that row seek, shared with
/// [`super::eqp::explain_query_plan`] (#282) so an aggregate/`GROUP BY`
/// plan reports `SEARCH` exactly when #279's seek compiles. Narrower than
/// [`range_seek_index_position`] on purpose: the row seek recognizes only
/// `BETWEEN` and a forward comparison, not `LIKE`-prefix or `IN`.
pub(super) fn range_row_seek_index_position(
    where_expr: &Expr,
    schema: &TableSchema,
    catalog: &[TableSchema],
    stats: &Stats,
    covering: bool,
) -> Option<usize> {
    let scope = Scope::single(schema, 0).with_catalog(catalog);
    let recognized = as_bounds_with(where_expr, expr_sides(schema, where_expr)).is_some()
        || as_forward_comparison(where_expr).is_some()
        || plan_exact_conjunct_seek(where_expr, schema, &scope, stats, covering).is_some();
    if recognized {
        range_seek_index_position_with(where_expr, schema, catalog, stats, covering)
    } else {
        None
    }
}

/// [`range_row_seek_index_position`] before #498's seek-versus-scan
/// gate: the index the row seek *would* walk if it walks one. The
/// aggregate path needs this first to decide whether that walk is
/// covering (`aggregate::covering_range_index`), which in turn feeds the
/// gate.
pub(super) fn range_row_seek_candidate(
    where_expr: &Expr,
    schema: &TableSchema,
    catalog: &[TableSchema],
) -> Option<usize> {
    range_row_seek_index_position(where_expr, schema, catalog, &Stats::default(), false)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_compile_range_row_seek<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    where_expr: &Expr,
    schema: &TableSchema,
    scope: &Scope,
    index_cursor: i32,
    end_label: Label,
    stats: &Stats,
    covering: bool,
    sink: &mut F,
) -> Result<bool, CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, Label) -> Result<(), CodegenError>,
{
    if let Some(plan) = plan_exact_conjunct_seek(where_expr, schema, scope, stats, covering) {
        let Some(index) = schema.indexes.get(plan.index_position) else {
            return Ok(false);
        };
        open_index_cursor(em, index, index_cursor, schema.database_p3())?;
        let keys = compile_conjunct_keys(em, reg, scope, where_expr, &plan, end_label)?;
        emit_conjunct_index_walk(
            em,
            &plan,
            &keys,
            &collations(index),
            index_cursor,
            end_label,
            |em, row_skip| sink(em, reg, index_cursor, row_skip),
        )?;
        return Ok(true);
    }
    if let Some((col, lo, hi, equality)) =
        as_bounds_with(where_expr, expr_sides(schema, where_expr))
    {
        let Some(col_name) = where_key(schema, col) else {
            return Ok(false);
        };
        let col_name = col_name.as_str();
        if !is_constant_operand(lo, scope) || !is_constant_operand(hi, scope) {
            return Ok(false);
        }
        let Some(collation) = comparison_collation(schema, col_name, where_expr) else {
            return Ok(false);
        };
        if !equality && collation != Collation::Binary {
            return Ok(false);
        }
        let Some(index_position) = find_leading_index(schema, col_name, collation) else {
            return Ok(false);
        };
        let Some(index) = schema.indexes.get(index_position) else {
            return Ok(false);
        };
        let affinity = column_affinity(schema, col_name);
        // An index expression has no affinity: its operand compares raw.
        // (Kept nested, not collapsed: the inner `||` is an MC/DC obligation whose
        // tagged vectors name it.)
        #[allow(clippy::collapsible_if)]
        if where_col(col).is_some() {
            if !operand_matches_column_affinity(lo, affinity)
                || !operand_matches_column_affinity(hi, affinity)
            {
                return Ok(false);
            }
        }
        if !equality
            && !range_seek_wins(
                schema,
                index_position,
                Some((lo, true)),
                Some((hi, true)),
                covering,
                stats,
            )
        {
            return Ok(false);
        }
        let leading_collation = index
            .columns
            .first()
            .map_or(Collation::Binary, |c| c.collation);
        open_index_cursor(em, index, index_cursor, schema.database_p3())?;
        let lo_reg = compile_value(em, reg, scope, lo)?;
        let hi_reg = if std::ptr::eq(lo, hi) {
            lo_reg
        } else {
            compile_value(em, reg, scope, hi)?
        };
        emit_bounded_index_walk(
            em,
            index_cursor,
            lo_reg,
            hi_reg,
            leading_collation,
            end_label,
            |em, row_skip| sink(em, reg, index_cursor, row_skip),
        )?;
        return Ok(true);
    }

    let Some((col_name, operand, inclusive, is_lower)) = as_forward_comparison(where_expr) else {
        return Ok(false);
    };
    if comparison_collation(schema, col_name, where_expr) != Some(Collation::Binary) {
        return Ok(false);
    }
    if !is_constant_operand(operand, scope) {
        return Ok(false);
    }
    let Some(index_position) = find_leading_index(schema, col_name, Collation::Binary) else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(index_position) else {
        return Ok(false);
    };
    let affinity = column_affinity(schema, col_name);
    if !operand_matches_column_affinity(operand, affinity) {
        return Ok(false);
    }
    if !forward_seek_wins(
        schema,
        index_position,
        operand,
        inclusive,
        is_lower,
        covering,
        stats,
    ) {
        return Ok(false);
    }
    let leading_collation = index
        .columns
        .first()
        .map_or(Collation::Binary, |c| c.collation);

    open_index_cursor(em, index, index_cursor, schema.database_p3())?;
    let bound_reg = compile_value(em, reg, scope, operand)?;

    if !is_lower {
        emit_upper_bound_index_walk(
            em,
            index_cursor,
            (bound_reg, reg.alloc()),
            inclusive,
            leading_collation,
            end_label,
            |em, row_skip| sink(em, reg, index_cursor, row_skip),
        )?;
        return Ok(true);
    }

    // #280: see `try_compile_between_seek`'s identical comment.
    let bound_null_addr = em.emit(Instruction::new(Opcode::IsNull, bound_reg, 0, 0));
    em.patch_p2(bound_null_addr, end_label);

    let seek_addr = em.emit(Instruction::with_p4(
        Opcode::SeekIndexGE,
        index_cursor,
        0,
        bound_reg,
        P4::SeekKey(vec![leading_collation]),
    ));
    em.patch_p2(seek_addr, end_label);

    if !inclusive {
        let skip_start = em.new_label();
        em.place(skip_start);
        let past_bound = em.new_label();
        let gt_addr = em.emit(Instruction::with_p4(
            Opcode::IdxCompareGT,
            index_cursor,
            0,
            bound_reg,
            P4::SeekKey(vec![leading_collation]),
        ));
        em.patch_p2(gt_addr, past_bound);
        let skip_next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
        em.patch_p2(skip_next_addr, skip_start);
        let exhausted_addr = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
        em.patch_p2(exhausted_addr, end_label);
        em.place(past_bound);
    }

    let loop_start = em.new_label();
    em.place(loop_start);
    let row_skip = em.new_label();
    sink(em, reg, index_cursor, row_skip)?;
    em.place(row_skip);
    let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    Ok(true)
}

/// The maximum Unicode scalar value, `char::MAX` (U+10FFFF) — see this
/// module's doc comment for why appending it to a literal prefix gives a
/// safe strict upper bound for `LIKE 'prefix%'`/`GLOB 'prefix*'`.
fn prefix_upper_bound(prefix: &str) -> String {
    let mut s = String::with_capacity(prefix.len().saturating_add(4));
    s.push_str(prefix);
    s.push(char::MAX);
    s
}

/// Extracts the literal, non-wildcard prefix of a `LIKE`/`GLOB` pattern
/// string, requiring exactly one trailing wildcard (`%`/`*`) and nothing
/// else wildcard-ish anywhere — see this module's doc and #606's bail-out
/// list. Returns `None` for any pattern shape outside that.
pub(super) fn like_literal_prefix(pattern: &str, glob: bool) -> Option<String> {
    let wildcard = if glob { '*' } else { '%' };
    let single = if glob { '?' } else { '_' };
    if pattern.is_empty() {
        return None;
    }
    let prefix = pattern.strip_suffix(wildcard)?;
    if prefix.is_empty() {
        // Empty prefix (leading wildcard, or the pattern is just "%")
        // matches everything — no seek floor to compute.
        return None;
    }
    if prefix.contains(wildcard) || prefix.contains(single) {
        return None;
    }
    if !glob && prefix.contains('\\') {
        // Conservative: an ESCAPE clause changes how backslashes (or
        // whatever escape char is named) are interpreted — bail rather
        // than risk misreading an escaped wildcard as literal.
        return None;
    }
    if prefix.ends_with('\u{10FFFF}') {
        // The one prefix value `prefix_upper_bound` can't safely
        // represent an exclusive-enough bound for — bail per #606.
        return None;
    }
    Some(prefix.to_string())
}

/// Compiles `WHERE col LIKE 'prefix%'` / `WHERE col GLOB 'prefix*'`
/// (`col` a plain column with a matching index, pattern a string
/// literal with exactly one non-empty literal prefix followed by a
/// single trailing wildcard) as a `SeekIndexGE`/`IdxCompareGE` range
/// walk — see this module's doc comment for the upper-bound
/// construction. Returns `Ok(false)` for `NOT LIKE`/`NOT GLOB`, an
/// `ESCAPE` clause, a non-literal pattern, any other pattern shape (see
/// [`like_literal_prefix`]), an unindexed column, `DISTINCT`, or any
/// `WHERE` clause that isn't a single top-level `LIKE`/`GLOB` — falling
/// back to the ordinary scan and the existing `like()`/`glob()`
/// function-call filter (`src/codegen/expr/cond.rs`,
/// `src/codegen/expr/value.rs`, untouched).
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_like_prefix_seek<F>(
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
        return Ok(false);
    }
    let Some(where_expr) = &select.where_clause else {
        return Ok(false);
    };
    let ExprKind::Like {
        expr,
        pattern,
        glob,
        negated: false,
        escape: None,
    } = &where_expr.kind
    else {
        return Ok(false);
    };
    let Some(col_name) = where_col(expr) else {
        return Ok(false);
    };
    let ExprKind::Literal(Literal::Str(pattern_str)) = &pattern.kind else {
        return Ok(false);
    };
    let Some(prefix) = like_literal_prefix(pattern_str, *glob) else {
        return Ok(false);
    };
    // The walk is the whole filter. `LIKE` ignores ASCII case, which the
    // `BINARY` indexes seeked here do not.
    if !*glob {
        return Ok(false);
    }
    let Some(index_position) = find_leading_index(schema, col_name, Collation::Binary) else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(index_position) else {
        return Ok(false);
    };
    // A prefix seek only compares correctly against what's actually
    // stored in the index if the column keeps text as text — a
    // numeric-affinity column's index entries are the coerced numbers,
    // not the original text, so a text probe would sort into the wrong
    // place (see `is_supported_operand`'s doc for the general hazard).
    if column_affinity(schema, col_name) != Affinity::Text {
        return Ok(false);
    }
    let leading_collation = index
        .columns
        .first()
        .map_or(Collation::Binary, |c| c.collation);
    let upper = prefix_upper_bound(&prefix);

    let index_cursor = cursors.sort;
    open_index_cursor(em, index, index_cursor, schema.database_p3())?;

    let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    let limit = compile_limit_setup(em, reg, &scope, select)?;
    let lo_reg = compile_value(em, reg, &scope, &literal_expr(Literal::Str(prefix.clone())))?;
    let hi_reg = compile_value(em, reg, &scope, &literal_expr(Literal::Str(upper)))?;

    let seek_addr = em.emit(Instruction::with_p4(
        Opcode::SeekIndexGE,
        index_cursor,
        0,
        lo_reg,
        P4::SeekKey(vec![leading_collation]),
    ));
    em.patch_p2(seek_addr, end_label);

    let loop_start = em.new_label();
    em.place(loop_start);

    let stop_addr = em.emit(Instruction::with_p4(
        Opcode::IdxCompareGE,
        index_cursor,
        0,
        hi_reg,
        P4::SeekKey(vec![leading_collation]),
    ));
    em.patch_p2(stop_addr, end_label);

    let row_skip = em.new_label();
    emit_matched_row(
        em,
        reg,
        select,
        schema,
        cursors,
        index_cursor,
        col_name,
        &limit,
        row_skip,
        end_label,
        catalog,
        &[],
        sink,
    )?;

    em.place(row_skip);
    let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    Ok(true)
}

/// Compiles `WHERE col IN (v1, v2, ..., vN)` (`col` a plain column with a
/// matching index, every `vI` a literal or bind parameter) as a sequence
/// of `SeekIndexEq` point lookups — one per distinct value — each
/// chaining `IdxRowid` + `SeekRowid` to fetch the full row on a hit and
/// simply skipping to the next value on a miss (unlike the single
/// `end_label`-jumping shape of a point-lookup fast path: a miss on
/// value `vI` must still try `v(I+1)`, only reaching `end_label` once
/// every value has been tried). Duplicate literal values are compiled
/// once, so no row is ever emitted twice. Returns `Ok(false)` for `NOT
/// IN`, an empty list, any non-literal/non-param member, a non-column
/// `expr`, an unindexed column, `DISTINCT`, or any `WHERE` clause that
/// isn't a single top-level `IN (...)` — falling back to the ordinary
/// scan and the existing per-value `Eq`-loop filter
/// (`src/codegen/expr/cond.rs`, untouched).
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_in_list_seek<F>(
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
        return Ok(false);
    }
    let Some(where_expr) = &select.where_clause else {
        return Ok(false);
    };
    let ExprKind::In {
        expr,
        list,
        negated: false,
    } = &where_expr.kind
    else {
        return Ok(false);
    };
    if list.is_empty() {
        return Ok(false);
    }
    let Some(col_name) = where_col(expr) else {
        return Ok(false);
    };
    if !list.iter().all(is_supported_operand) {
        return Ok(false);
    }
    let Some(index_position) =
        find_leading_index(schema, col_name, column_collation(schema, col_name))
    else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(index_position) else {
        return Ok(false);
    };
    let affinity = column_affinity(schema, col_name);
    if !list
        .iter()
        .all(|v| operand_matches_column_affinity(v, affinity))
    {
        return Ok(false);
    }
    let leading_collation = index
        .columns
        .first()
        .map_or(Collation::Binary, |c| c.collation);

    // Dedup identical literal values at compile time (#606) so no row is
    // ever emitted twice; bind parameters are never considered equal to
    // each other or to a literal here (their runtime value is unknown at
    // compile time), so only exact `Literal` duplicates are collapsed.
    let mut seen_literals: Vec<&Literal> = Vec::new();
    let mut operands: Vec<&Expr> = Vec::new();
    for value in list {
        if let ExprKind::Literal(lit) = &value.kind {
            if seen_literals.contains(&lit) {
                continue;
            }
            seen_literals.push(lit);
        }
        operands.push(value);
    }

    let index_cursor = cursors.sort;
    open_index_cursor(em, index, index_cursor, schema.database_p3())?;

    let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    let limit = compile_limit_setup(em, reg, &scope, select)?;

    // Values that differ as written can still be equal to the index (case,
    // trailing spaces, bound parameters): skip one an earlier walk covered.
    let collation = column_collation(schema, col_name);
    let compare = crate::codegen::row::p4_coll_seq(collation, affinity);
    // (Literal duplicates are already gone; `1` and `1.0` are still two.)
    let all = |want: fn(&ExprKind) -> bool| operands.iter().all(|o| want(&o.kind));
    let runtime_dedup = collation != Collation::Binary
        || !(all(|k| matches!(k, ExprKind::Literal(Literal::Str(_))))
            || all(|k| matches!(k, ExprKind::Literal(Literal::Integer(_)))));
    let mut walked: Vec<i32> = Vec::new();
    for operand in operands {
        let value_reg = compile_value(em, reg, &scope, operand)?;
        let next_value = em.new_label();
        if runtime_dedup {
            for earlier in &walked {
                let addr = em.emit(Instruction::with_p4(
                    Opcode::Eq,
                    *earlier,
                    0,
                    value_reg,
                    compare.clone(),
                ));
                em.patch_p2(addr, next_value);
            }
            walked.push(value_reg);
        }
        // #298: a bounded walk with `lo = hi = value`, not a single
        // `SeekIndexEq` -- a non-unique index can hold several entries
        // equal to `value`, and every one of them is a match.
        emit_bounded_index_walk(
            em,
            index_cursor,
            value_reg,
            value_reg,
            leading_collation,
            next_value,
            |em, row_skip| {
                emit_matched_row(
                    em,
                    reg,
                    select,
                    schema,
                    cursors,
                    index_cursor,
                    col_name,
                    &limit,
                    row_skip,
                    end_label,
                    catalog,
                    &[],
                    sink,
                )
            },
        )?;
        em.place(next_value);
    }
    let done_addr = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(done_addr, end_label);
    Ok(true)
}

/// Normalizes a single top-level comparison `WHERE` clause to
/// `(col_name, operand, inclusive, operand_is_lower_bound)` when one
/// side is a plain column and the operator is `<`/`<=`/`>`/`>=`. The
/// operand is a *lower* bound for `col > lit`/`col >= lit`/`lit < col`/
/// `lit <= col` (seek to the first entry past `lit`, walk forward with
/// no upper bound) and an *upper* bound for `col < lit`/`col <= lit`/
/// `lit > col`/`lit >= col` (walk forward from the index's first entry,
/// stop at the first entry past `lit`, #508). The last flag also feeds
/// #498's selectivity estimate, which needs to know which side of the
/// column the operand sits on.
fn as_forward_comparison(expr: &Expr) -> Option<(&str, &Expr, bool, bool)> {
    let ExprKind::Binary { op, lhs, rhs } = &expr.kind else {
        return None;
    };
    let inclusive = matches!(op, BinaryOp::Ge | BinaryOp::Le);
    // `col > lit` / `col >= lit`: the operand is below the column.
    let column_is_greater = matches!(op, BinaryOp::Gt | BinaryOp::Ge);
    match op {
        BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le => {}
        _ => return None,
    }
    if let Some(col_name) = where_col(lhs) {
        return Some((col_name, rhs.as_ref(), inclusive, column_is_greater));
    }
    // Mirrored spelling, `lit OP col`: the operand's side flips.
    Some((where_col(rhs)?, lhs.as_ref(), inclusive, !column_is_greater))
}

/// A range bound's literal value coerced to the indexed column's
/// affinity, as sqlite3's `sqlite3Stat4ProbeSetValue` does before
/// probing the `stat4` histogram (#498). `None` for anything the planner
/// cannot evaluate at compile time (a parameter, a subquery, arithmetic)
/// -- sqlite3 falls back to its fixed range default for those too -- and
/// for a `NULL` literal, whose range is empty whatever the estimate says.
fn bound_value(expr: &Expr, affinity: Affinity) -> Option<Value> {
    let mut value = match &expr.kind {
        ExprKind::Literal(Literal::Integer(i)) => Value::Integer(*i),
        ExprKind::Literal(Literal::Float(f, _)) => Value::Real(*f),
        ExprKind::Literal(Literal::Str(s)) => Value::Text(s.as_str().into()),
        ExprKind::Literal(Literal::Blob(b)) => Value::Blob(b.as_slice().into()),
        ExprKind::Paren(inner) => return bound_value(inner, affinity),
        ExprKind::Unary {
            op: UnaryOp::Minus,
            expr: inner,
        } => match &inner.kind {
            ExprKind::Literal(Literal::Integer(i)) => Value::Integer(i.checked_neg()?),
            ExprKind::Literal(Literal::Float(f, _)) => Value::Real(-f),
            _ => return None,
        },
        _ => return None,
    };
    apply_affinity(&mut value, affinity);
    Some(value)
}

/// #498: whether the range seek every fast path in this file would
/// compile for `schema.indexes[index_position]` is also the plan sqlite3
/// picks over a table scan, given `stats`. Wraps
/// [`range_seek_beats_scan`] with this module's bound shapes: each side
/// is `(operand, inclusive)`. `true` when there are no statistics (the
/// pre-#498 behaviour).
fn range_seek_wins(
    schema: &TableSchema,
    index_position: usize,
    lower: Option<(&Expr, bool)>,
    upper: Option<(&Expr, bool)>,
    covering: bool,
    stats: &Stats,
) -> bool {
    let Some(index) = schema.indexes.get(index_position) else {
        return true;
    };
    let affinity = index
        .columns
        .first()
        .map_or(Affinity::Blob, |c| column_affinity(schema, &c.name));
    let lo_val = lower.and_then(|(e, _)| bound_value(e, affinity));
    let hi_val = upper.and_then(|(e, _)| bound_value(e, affinity));
    let lo = lower.map(|(_, inclusive)| RangeBound {
        value: lo_val,
        inclusive,
    });
    let hi = upper.map(|(_, inclusive)| RangeBound {
        value: hi_val,
        inclusive,
    });
    range_seek_beats_scan(schema, index, lo, hi, covering, stats)
}

/// [`range_seek_wins`] for a single forward comparison: `operand` is
/// the lower bound when `is_lower`, the upper bound otherwise.
fn forward_seek_wins(
    schema: &TableSchema,
    index_position: usize,
    operand: &Expr,
    inclusive: bool,
    is_lower: bool,
    covering: bool,
    stats: &Stats,
) -> bool {
    let bound = Some((operand, inclusive));
    if is_lower {
        range_seek_wins(schema, index_position, bound, None, covering, stats)
    } else {
        range_seek_wins(schema, index_position, None, bound, covering, stats)
    }
}

/// Compiles `WHERE col > lit`/`col >= lit`/`lit < col`/`lit <= col` (`col`
/// a plain column with a matching index) as a `SeekIndexGE(lit)` walk
/// with no upper bound — `col >= lit`/`lit <= col` (`inclusive`) process
/// every entry the seek lands on and after; the exclusive `>`/`<` shapes
/// additionally skip a leading run of entries equal to `lit` (duplicate
/// keys) before processing, since `SeekIndexGE`'s floor is inclusive.
/// Real sqlite3's own `EXPLAIN QUERY PLAN` collapses inclusive and
/// exclusive into the same `(col>?)` wording (confirmed empirically,
/// sqlite3 3.53.4) — [`find_range_seek_detail`] mirrors that, not a
/// `>=`-specific spelling. Returns `Ok(false)` — `em`/`reg` untouched —
/// for any shape [`as_forward_comparison`] doesn't recognize, an
/// unsupported/mismatched-affinity operand, an unindexed column, or
/// `DISTINCT`.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_forward_comparison_seek<F>(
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
    if matches!(select.distinct, Some(Distinctness::Distinct)) {
        return Ok(false);
    }
    let Some(where_expr) = &select.where_clause else {
        return Ok(false);
    };
    let Some((col_name, operand, inclusive, is_lower)) = as_forward_comparison(where_expr) else {
        return Ok(false);
    };
    if comparison_collation(schema, col_name, where_expr) != Some(Collation::Binary) {
        return Ok(false);
    }
    let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    if !is_constant_operand(operand, &scope) {
        return Ok(false);
    }
    let Some(index_position) = find_leading_index(schema, col_name, Collation::Binary) else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(index_position) else {
        return Ok(false);
    };
    let affinity = column_affinity(schema, col_name);
    if !operand_matches_column_affinity(operand, affinity) {
        return Ok(false);
    }
    if !forward_seek_wins(
        schema,
        index_position,
        operand,
        inclusive,
        is_lower,
        false,
        stats,
    ) {
        return Ok(false);
    }
    let leading_collation = index
        .columns
        .first()
        .map_or(Collation::Binary, |c| c.collation);

    let index_cursor = cursors.sort;
    open_index_cursor(em, index, index_cursor, schema.database_p3())?;

    let limit = compile_limit_setup(em, reg, &scope, select)?;
    let bound_reg = compile_value(em, reg, &scope, operand)?;

    if !is_lower {
        emit_upper_bound_index_walk(
            em,
            index_cursor,
            (bound_reg, reg.alloc()),
            inclusive,
            leading_collation,
            end_label,
            |em, row_skip| {
                emit_matched_row(
                    em,
                    reg,
                    select,
                    schema,
                    cursors,
                    index_cursor,
                    col_name,
                    &limit,
                    row_skip,
                    end_label,
                    catalog,
                    &[],
                    sink,
                )
            },
        )?;
        return Ok(true);
    }

    // #280: see `try_compile_between_seek`'s identical comment.
    let bound_null_addr = em.emit(Instruction::new(Opcode::IsNull, bound_reg, 0, 0));
    em.patch_p2(bound_null_addr, end_label);

    let seek_addr = em.emit(Instruction::with_p4(
        Opcode::SeekIndexGE,
        index_cursor,
        0,
        bound_reg,
        P4::SeekKey(vec![leading_collation]),
    ));
    em.patch_p2(seek_addr, end_label);

    if !inclusive {
        // The seek floor is inclusive, so a run of entries equal to
        // `bound_reg` (duplicate keys) needs skipping before the walk
        // below can treat "landed here" as "strictly past the bound".
        let skip_start = em.new_label();
        em.place(skip_start);
        let past_bound = em.new_label();
        let gt_addr = em.emit(Instruction::with_p4(
            Opcode::IdxCompareGT,
            index_cursor,
            0,
            bound_reg,
            P4::SeekKey(vec![leading_collation]),
        ));
        em.patch_p2(gt_addr, past_bound);
        let skip_next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
        em.patch_p2(skip_next_addr, skip_start);
        let exhausted_addr = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
        em.patch_p2(exhausted_addr, end_label);
        em.place(past_bound);
    }

    let loop_start = em.new_label();
    em.place(loop_start);
    let row_skip = em.new_label();
    emit_matched_row(
        em,
        reg,
        select,
        schema,
        cursors,
        index_cursor,
        col_name,
        &limit,
        row_skip,
        end_label,
        catalog,
        &[],
        sink,
    )?;
    em.place(row_skip);
    let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    Ok(true)
}

/// The `schema.indexes` position of the index a range-seek fast path in
/// this file would pick for `where_expr`, or `None` if `where_expr`
/// doesn't match any of the recognized shapes (`BETWEEN`, `LIKE`/`GLOB`
/// prefix, `IN`, or a forward comparison) — the same
/// shape-recognition/affinity checks `try_compile_range_row_seek` itself
/// applies, factored out so a caller can inspect *which* index would be
/// scanned without actually emitting anything (`update.rs`'s #675 fix
/// uses this to decide whether the `SET` clause touches that index and a
/// two-pass ephemeral-rowid plan is still required).
pub(crate) fn range_seek_index_position(
    where_expr: &Expr,
    schema: &TableSchema,
    catalog: &[TableSchema],
    stats: &Stats,
) -> Option<usize> {
    range_seek_index_position_with(where_expr, schema, catalog, stats, false)
}

/// [`range_seek_index_position`] with #498's seek-versus-scan gate
/// evaluated for a `covering` walk (one that never fetches the table
/// row, so its cost has no per-row lookup term).
fn range_seek_index_position_with(
    where_expr: &Expr,
    schema: &TableSchema,
    catalog: &[TableSchema],
    stats: &Stats,
    covering: bool,
) -> Option<usize> {
    // #280: only the cursor id matters for `is_constant_operand`'s own
    // purposes not at all -- it never emits anything, only resolves a
    // `Subquery` operand's own `FROM` against `catalog` -- so `0` here
    // is a placeholder, never an actual cursor this function opens.
    let scope = Scope::single(schema, 0).with_catalog(catalog);
    if let Some(plan) = plan_exact_conjunct_seek(where_expr, schema, &scope, stats, covering) {
        return Some(plan.index_position);
    }
    if let Some((col, lo, hi, equality)) =
        as_bounds_with(where_expr, expr_sides(schema, where_expr))
    {
        let col_name = where_key(schema, col)?;
        let col_name = col_name.as_str();
        if !is_constant_operand(lo, &scope) || !is_constant_operand(hi, &scope) {
            return None;
        }
        let collation = comparison_collation(schema, col_name, where_expr)?;
        if !equality && collation != Collation::Binary {
            return None;
        }
        let index_position = find_leading_index(schema, col_name, collation)?;
        let affinity = column_affinity(schema, col_name);
        // An index expression has no affinity: its operand compares raw.
        // (Kept nested, not collapsed: the inner `||` is an MC/DC obligation whose
        // tagged vectors name it.)
        #[allow(clippy::collapsible_if)]
        if where_col(col).is_some() {
            if !operand_matches_column_affinity(lo, affinity)
                || !operand_matches_column_affinity(hi, affinity)
            {
                return None;
            }
        }
        if !equality
            && !range_seek_wins(
                schema,
                index_position,
                Some((lo, true)),
                Some((hi, true)),
                covering,
                stats,
            )
        {
            return None;
        }
        return Some(index_position);
    }
    match &where_expr.kind {
        ExprKind::Like {
            expr,
            pattern,
            glob,
            negated: false,
            escape: None,
        } => {
            let col_name = where_col(expr)?;
            let ExprKind::Literal(Literal::Str(pattern_str)) = &pattern.kind else {
                return None;
            };
            like_literal_prefix(pattern_str, *glob)?;
            let index_position = find_leading_index(schema, col_name, Collation::Binary)?;
            if column_affinity(schema, col_name) != Affinity::Text {
                return None;
            }
            Some(index_position)
        }
        ExprKind::In {
            expr,
            list,
            negated: false,
        } => {
            if list.is_empty() || !list.iter().all(is_supported_operand) {
                return None;
            }
            let col_name = where_col(expr)?;
            let index_position =
                find_leading_index(schema, col_name, column_collation(schema, col_name))?;
            let affinity = column_affinity(schema, col_name);
            if !list
                .iter()
                .all(|v| operand_matches_column_affinity(v, affinity))
            {
                return None;
            }
            Some(index_position)
        }
        _ => as_forward_comparison(where_expr).and_then(
            |(col_name, operand, inclusive, is_lower)| {
                if !is_constant_operand(operand, &scope) {
                    return None;
                }
                if comparison_collation(schema, col_name, where_expr) != Some(Collation::Binary) {
                    return None;
                }
                let index_position = find_leading_index(schema, col_name, Collation::Binary)?;
                let affinity = column_affinity(schema, col_name);
                if !operand_matches_column_affinity(operand, affinity) {
                    return None;
                }
                if !forward_seek_wins(
                    schema,
                    index_position,
                    operand,
                    inclusive,
                    is_lower,
                    covering,
                    stats,
                ) {
                    return None;
                }
                Some(index_position)
            },
        ),
    }
}

/// `EXPLAIN QUERY PLAN` reporting for this file's fast paths (#606's
/// acceptance criteria: `EXPLAIN QUERY PLAN` must show index usage for
/// these query shapes) — reuses the exact same shape-recognition
/// helpers (`where_col`/`is_supported_operand`/`find_leading_index`/
/// `like_literal_prefix`) the actual codegen functions above use, so
/// this report can never drift from what `compile_direct_scan` really
/// takes. `table_display` is the already-resolved display name for the
/// table (`eqp_display_name` in `eqp.rs`) — this function only ever
/// needs it for formatting.
pub(super) fn find_range_seek_detail(
    schema: &TableSchema,
    select: &Select,
    table_display: &str,
    catalog: &[TableSchema],
    stats: &Stats,
    covering: bool,
) -> Option<String> {
    // #280: see `range_seek_index_position`'s identical comment -- `0`
    // is a placeholder cursor id, never opened.
    let scope = Scope::single(schema, 0).with_catalog(catalog);
    let where_expr = select.where_clause.as_ref()?;
    if !matches!(select.distinct, Some(Distinctness::Distinct)) {
        if let Some(plan) = plan_conjunct_seek(where_expr, schema, &scope, stats, covering) {
            return conjunct_seek_detail(&plan, schema, table_display);
        }
    }
    if let Some((col, lo, hi, equality)) =
        as_bounds_with(where_expr, expr_sides(schema, where_expr))
    {
        let col_name = where_key(schema, col)?;
        let col_name = col_name.as_str();
        let term = eqp_term(col, col_name);
        if !is_constant_operand(lo, &scope) || !is_constant_operand(hi, &scope) {
            return None;
        }
        let collation = comparison_collation(schema, col_name, where_expr)?;
        if !equality && collation != Collation::Binary {
            return None;
        }
        let index_position = find_leading_index(schema, col_name, collation)?;
        let index = schema.indexes.get(index_position)?;
        let affinity = column_affinity(schema, col_name);
        // An index expression has no affinity: its operand compares raw.
        // (Kept nested, not collapsed: the inner `||` is an MC/DC obligation whose
        // tagged vectors name it.)
        #[allow(clippy::collapsible_if)]
        if where_col(col).is_some() {
            if !operand_matches_column_affinity(lo, affinity)
                || !operand_matches_column_affinity(hi, affinity)
            {
                return None;
            }
        }
        if !equality
            && !range_seek_wins(
                schema,
                index_position,
                Some((lo, true)),
                Some((hi, true)),
                covering,
                stats,
            )
        {
            return None;
        }
        // sqlite3's wording: `(col=?)` for equality, `(col>? AND col<?)`
        // for BETWEEN (inclusive bounds notwithstanding -- confirmed
        // empirically, sqlite3 3.53.4).
        return Some(if equality {
            format!(
                "SEARCH {table_display} USING INDEX {} ({term}=?)",
                index.name
            )
        } else {
            format!(
                "SEARCH {table_display} USING INDEX {} ({term}>? AND {term}<?)",
                index.name
            )
        });
    }
    match &where_expr.kind {
        ExprKind::Like {
            expr,
            pattern,
            glob,
            negated: false,
            escape: None,
        } => {
            let col_name = where_col(expr)?;
            let ExprKind::Literal(Literal::Str(pattern_str)) = &pattern.kind else {
                return None;
            };
            like_literal_prefix(pattern_str, *glob)?;
            let index_position = find_leading_index(schema, col_name, Collation::Binary)?;
            let index = schema.indexes.get(index_position)?;
            if column_affinity(schema, col_name) != Affinity::Text {
                return None;
            }
            Some(format!(
                "SEARCH {table_display} USING INDEX {} ({col_name}>? AND {col_name}<?)",
                index.name
            ))
        }
        ExprKind::In {
            expr,
            list,
            negated: false,
        } => {
            if list.is_empty() || !list.iter().all(is_supported_operand) {
                return None;
            }
            let col_name = where_col(expr)?;
            let index_position =
                find_leading_index(schema, col_name, column_collation(schema, col_name))?;
            let index = schema.indexes.get(index_position)?;
            let affinity = column_affinity(schema, col_name);
            if !list
                .iter()
                .all(|v| operand_matches_column_affinity(v, affinity))
            {
                return None;
            }
            Some(format!(
                "SEARCH {table_display} USING INDEX {} ({col_name}=?)",
                index.name
            ))
        }
        _ => as_forward_comparison(where_expr).and_then(
            |(col_name, operand, inclusive, is_lower)| {
                if !is_constant_operand(operand, &scope) {
                    return None;
                }
                if comparison_collation(schema, col_name, where_expr) != Some(Collation::Binary) {
                    return None;
                }
                let index_position = find_leading_index(schema, col_name, Collation::Binary)?;
                let index = schema.indexes.get(index_position)?;
                let affinity = column_affinity(schema, col_name);
                if !operand_matches_column_affinity(operand, affinity) {
                    return None;
                }
                if !forward_seek_wins(
                    schema,
                    index_position,
                    operand,
                    inclusive,
                    is_lower,
                    covering,
                    stats,
                ) {
                    return None;
                }
                // Real sqlite3 collapses inclusive and exclusive into the
                // same `(col>?)` / `(col<?)` wording (see
                // `try_compile_forward_comparison_seek`'s doc) --
                // `inclusive` only matters to the compiled walk's
                // dup-skip / stop check, not to this report.
                let op = if is_lower { '>' } else { '<' };
                Some(format!(
                    "SEARCH {table_display} USING INDEX {} ({col_name}{op}?)",
                    index.name
                ))
            },
        ),
    }
}

/// A `WHERE` clause that bounds one indexed column from both sides:
/// `col BETWEEN lo AND hi`, or (#298) an equality `col = lit` / `lit =
/// col`, which is the same walk with `lo` and `hi` the *same* expression.
/// Returns `(col, lo, hi, equality)` -- `equality` records which spelling
/// it was, for `EXPLAIN QUERY PLAN`'s wording. `None` for every other
/// shape. (A tuple rather than a struct: the qualified subset,
/// `make check-mvl-limit`, admits no explicit lifetime parameters.)
fn as_bounds(where_expr: &Expr) -> Option<(&Expr, &Expr, &Expr, bool)> {
    match &where_expr.kind {
        ExprKind::Between {
            expr,
            lo,
            hi,
            negated: false,
        } => Some((expr, lo, hi, false)),
        ExprKind::Binary {
            op: BinaryOp::Eq,
            lhs,
            rhs,
        } => {
            let (lhs, rhs) = (uncollate(lhs), uncollate(rhs));
            let (col, lit) = if where_col(lhs).is_some() {
                (lhs, rhs)
            } else if where_col(rhs).is_some() {
                (rhs, lhs)
            } else {
                return None;
            };
            Some((col, lit, lit, true))
        }
        _ => None,
    }
}

/// Which sides of an `=` are an index expression (#945): `(lhs, rhs)`.
fn expr_sides(schema: &TableSchema, where_expr: &Expr) -> (bool, bool) {
    match &where_expr.kind {
        ExprKind::Binary {
            op: BinaryOp::Eq,
            lhs,
            rhs,
        } => (
            expression_index_key(schema, lhs).is_some(),
            expression_index_key(schema, rhs).is_some(),
        ),
        _ => (false, false),
    }
}

/// [`as_bounds`] that also recognizes `<index expression> = lit`, `sides`
/// being [`expr_sides`] of the same expression (#945). (Passed rather than
/// computed here: the qualified subset admits only one borrowed input to a
/// function returning borrows.)
fn as_bounds_with(where_expr: &Expr, sides: (bool, bool)) -> Option<(&Expr, &Expr, &Expr, bool)> {
    if let Some(bounds) = as_bounds(where_expr) {
        return Some(bounds);
    }
    let ExprKind::Binary {
        op: BinaryOp::Eq,
        lhs,
        rhs,
    } = &where_expr.kind
    else {
        return None;
    };
    let (col, lit) = match sides {
        (true, _) => (lhs.as_ref(), rhs.as_ref()),
        (false, true) => (rhs.as_ref(), lhs.as_ref()),
        (false, false) => return None,
    };
    Some((col, lit, lit, true))
}

/// One indexable comparison of a column against a constant operand,
/// pulled out of a top-level `AND` chain (#695).
#[derive(Clone, Copy, PartialEq)]
enum Term {
    Eq,
    /// The operand bounds the column from below; the flag is inclusivity.
    Lower(bool),
    /// The operand bounds the column from above; the flag is inclusivity.
    Upper(bool),
}

/// An index access path for a `WHERE` that is an `AND` of several terms
/// (#695, sqlite3's `whereLoopAddBtreeIndex`): equality on a prefix of
/// the index's columns, then optionally a range on the next column.
/// `eq`/`lower`/`upper` index into [`conjunct_terms`]; `residual` lists
/// the [`conjuncts`] the seek does not enforce, to be evaluated as a
/// per-row filter.
struct ConjunctSeek {
    index_position: usize,
    eq: Vec<usize>,
    lower: Option<(usize, bool)>,
    upper: Option<(usize, bool)>,
    residual: Vec<usize>,
}

/// The operands of a top-level `AND` chain, left to right.
pub(in crate::codegen::row) fn conjuncts(expr: &Expr) -> Vec<&Expr> {
    match &expr.kind {
        ExprKind::Binary {
            op: BinaryOp::And,
            lhs,
            rhs,
        } => {
            let mut all = conjuncts(lhs);
            all.extend(conjuncts(rhs));
            all
        }
        _ => vec![expr],
    }
}

/// Every `column <op> operand` term in `where_expr`'s [`conjuncts`], as
/// `(conjunct position, column, operand, term)`, in source order (which
/// is also bind-parameter order). A `BETWEEN` yields two terms.
fn conjunct_terms(where_expr: &Expr) -> Vec<(usize, &str, &Expr, Term)> {
    let mut terms = Vec::new();
    for (i, conjunct) in conjuncts(where_expr).into_iter().enumerate() {
        if let ExprKind::Between {
            expr,
            lo,
            hi,
            negated: false,
        } = &conjunct.kind
        {
            if let Some(col) = where_col(expr) {
                terms.push((i, col, lo.as_ref(), Term::Lower(true)));
                terms.push((i, col, hi.as_ref(), Term::Upper(true)));
            }
        } else if let Some((col, operand, _, true)) = as_bounds(conjunct) {
            terms.push((i, where_col(col).unwrap_or_default(), operand, Term::Eq));
        } else if let Some((col, operand, inclusive, is_lower)) = as_forward_comparison(conjunct) {
            let term = if is_lower {
                Term::Lower(inclusive)
            } else {
                Term::Upper(inclusive)
            };
            terms.push((i, col, operand, term));
        }
    }
    terms
}

/// Picks the index (if any) that serves the most of `where_expr`'s
/// `AND`-ed terms (#695). Only `BINARY`-collated columns qualify, as in
/// [`find_leading_index`]. The seek only has to return a superset of the
/// matching rows: every term it does not consume is listed in
/// [`ConjunctSeek::residual`] and re-checked per row.
///
/// A residual term may not contain a bind parameter: an anonymous `?` is
/// numbered at the moment it is compiled, so evaluating it after the
/// seek's own operands would renumber it.
fn plan_conjunct_seek(
    where_expr: &Expr,
    schema: &TableSchema,
    scope: &Scope,
    stats: &Stats,
    covering: bool,
) -> Option<ConjunctSeek> {
    let all = conjuncts(where_expr);
    if all.len() < 2 {
        return None;
    }
    let terms = conjunct_terms(where_expr);
    let mut best: Option<(usize, bool, ConjunctSeek)> = None;
    for (index_position, index) in schema.indexes.iter().enumerate() {
        if index.columns.iter().any(|c| c.desc) {
            continue;
        }
        let mut eq = Vec::new();
        let mut lower = None;
        let mut upper = None;
        for col in &index.columns {
            let affinity = column_affinity(schema, &col.name);
            let find = |want: fn(Term) -> bool| {
                terms.iter().position(|(t_conjunct, name, operand, term)| {
                    name.eq_ignore_ascii_case(&col.name)
                        && want(*term)
                        && (*term == Term::Eq || col.collation == Collation::Binary)
                        && all.get(*t_conjunct).is_some_and(|cmp| {
                            comparison_collation(schema, name, cmp) == Some(col.collation)
                        })
                        && is_constant_operand(operand, scope)
                        && operand_matches_column_affinity(operand, affinity)
                })
            };
            if let Some(i) = find(|t| t == Term::Eq) {
                eq.push(i);
                continue;
            }
            lower = find(|t| matches!(t, Term::Lower(_))).map(|i| (i, bound_inclusive(&terms, i)));
            upper = find(|t| matches!(t, Term::Upper(_))).map(|i| (i, bound_inclusive(&terms, i)));
            break;
        }
        let used = eq
            .len()
            .saturating_add(usize::from(lower.is_some() || upper.is_some()));
        if used == 0 {
            continue;
        }
        let used_terms: Vec<usize> = eq
            .iter()
            .copied()
            .chain(lower.map(|(i, _)| i))
            .chain(upper.map(|(i, _)| i))
            .collect();
        let residual: Vec<usize> = (0..all.len())
            .filter(|c| {
                let mut own = terms
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.0 == *c)
                    .peekable();
                own.peek().is_none() || own.any(|(i, _)| !used_terms.contains(&i))
            })
            .collect();
        if residual
            .iter()
            .any(|c| all.get(*c).is_some_and(|e| e.to_string().contains('?')))
        {
            continue;
        }
        // Without an equality prefix only a closed range narrows enough to
        // beat the scan: a one-sided range walks about a quarter of the
        // index and fetches each row from the table.
        if eq.is_empty() {
            let (Some(_), Some(_)) = (lower, upper) else {
                continue;
            };
            let bound = |side: Option<(usize, bool)>| {
                side.and_then(|(i, inclusive)| terms.get(i).map(|t| (t.2, inclusive)))
            };
            if !range_seek_wins(
                schema,
                index_position,
                bound(lower),
                bound(upper),
                covering,
                stats,
            ) {
                continue;
            }
        }
        let better = best
            .as_ref()
            .is_none_or(|(n, unique, _)| (used, index.unique) > (*n, *unique));
        if better {
            best = Some((
                used,
                index.unique,
                ConjunctSeek {
                    index_position,
                    eq,
                    lower,
                    upper,
                    residual,
                },
            ));
        }
    }
    best.map(|(_, _, plan)| plan)
}

fn bound_inclusive(terms: &[(usize, &str, &Expr, Term)], i: usize) -> bool {
    match terms.get(i) {
        Some((_, _, _, Term::Lower(inclusive) | Term::Upper(inclusive))) => *inclusive,
        _ => true,
    }
}

/// `plan_conjunct_seek` restricted to plans that enforce the whole
/// `WHERE` themselves, for the `UPDATE`/aggregate row walks, which have
/// no per-row filter slot.
fn plan_exact_conjunct_seek(
    where_expr: &Expr,
    schema: &TableSchema,
    scope: &Scope,
    stats: &Stats,
    covering: bool,
) -> Option<ConjunctSeek> {
    plan_conjunct_seek(where_expr, schema, scope, stats, covering)
        .filter(|plan| plan.residual.is_empty())
}

/// sqlite3's `EXPLAIN QUERY PLAN` wording for `plan`:
/// `(a=? AND b=? AND n>? AND n<?)`.
fn conjunct_seek_detail(
    plan: &ConjunctSeek,
    schema: &TableSchema,
    table_display: &str,
) -> Option<String> {
    let index = schema.indexes.get(plan.index_position)?;
    let mut parts: Vec<String> = Vec::new();
    for col in index.columns.iter().take(plan.eq.len()) {
        parts.push(format!("{}=?", col.name));
    }
    let range_col = index.columns.get(plan.eq.len());
    if let (Some(col), Some(_)) = (range_col, plan.lower) {
        parts.push(format!("{}>?", col.name));
    }
    if let (Some(col), Some(_)) = (range_col, plan.upper) {
        parts.push(format!("{}<?", col.name));
    }
    Some(format!(
        "SEARCH {table_display} USING INDEX {} ({})",
        index.name,
        parts.join(" AND ")
    ))
}

/// Registers holding the `SeekIndexGE` key (`lo_*`) and the stop key
/// (`hi_*`) of a [`ConjunctSeek`] walk, plus a scratch register.
struct ConjunctKeys {
    lo_first: i32,
    lo_len: usize,
    hi_first: i32,
    hi_len: usize,
    scratch: i32,
}

/// Evaluates `plan`'s operands once (in source order, so anonymous bind
/// parameters keep their numbering) and lays them out as the two
/// contiguous key runs the walk compares against. A `NULL` operand
/// matches nothing: jump to `exit`.
fn compile_conjunct_keys(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    scope: &Scope,
    where_expr: &Expr,
    plan: &ConjunctSeek,
    exit: Label,
) -> Result<ConjunctKeys, CodegenError> {
    let terms = conjunct_terms(where_expr);
    let mut needed: Vec<usize> = plan
        .eq
        .iter()
        .copied()
        .chain(plan.lower.map(|(i, _)| i))
        .chain(plan.upper.map(|(i, _)| i))
        .collect();
    needed.sort_unstable();
    let mut value_regs: Vec<(usize, i32)> = Vec::new();
    for i in needed {
        let operand = terms
            .get(i)
            .map(|t| t.2)
            .ok_or_else(|| CodegenError::Unsupported {
                reason: "conjunct seek term out of range".to_string(),
            })?;
        let r = compile_value(em, reg, scope, operand)?;
        let null_addr = em.emit(Instruction::new(Opcode::IsNull, r, 0, 0));
        em.patch_p2(null_addr, exit);
        value_regs.push((i, r));
    }
    let reg_of = |i: usize| {
        value_regs
            .iter()
            .find(|(t, _)| *t == i)
            .map_or(0, |(_, r)| *r)
    };
    let mut run = |em: &mut Emitter, extra: Option<usize>| {
        let mut first = 0;
        let mut len: usize = 0;
        for src in plan.eq.iter().copied().chain(extra).map(reg_of) {
            let r = reg.alloc();
            if len == 0 {
                first = r;
            }
            em.emit(Instruction::new(Opcode::Copy, src, r, 0));
            len = len.saturating_add(1);
        }
        (first, len)
    };
    let (lo_first, lo_len) = run(em, plan.lower.map(|(i, _)| i));
    let (hi_first, hi_len) = run(em, plan.upper.map(|(i, _)| i));
    Ok(ConjunctKeys {
        lo_first,
        lo_len,
        hi_first,
        hi_len,
        scratch: reg.alloc(),
    })
}

fn collations(index: &IndexSchema) -> Vec<Collation> {
    index.columns.iter().map(|c| c.collation).collect()
}

/// The walk over `plan`'s index entries: `SeekIndexGE` to the lower key
/// (`IdxRewind` when there is none), skip entries equal to an exclusive
/// lower bound, then loop `IdxCompareGT`/`IdxCompareGE` against the
/// stop key, `body`, `IdxNext`. Without a lower bound the range column's
/// `NULL` entries sort first and are skipped, as `NULL < x` is never true.
fn emit_conjunct_index_walk<B>(
    em: &mut Emitter,
    plan: &ConjunctSeek,
    keys: &ConjunctKeys,
    collations: &[Collation],
    index_cursor: i32,
    exit: Label,
    body: B,
) -> Result<(), CodegenError>
where
    B: FnOnce(&mut Emitter, Label) -> Result<(), CodegenError>,
{
    let key = |len: usize| P4::SeekKey(collations.iter().copied().take(len).collect());
    let lo_key = || key(keys.lo_len);
    let hi_key = || key(keys.hi_len);
    if keys.lo_len == 0 {
        let rewind_addr = em.emit(Instruction::new(Opcode::IdxRewind, index_cursor, 0, 0));
        em.patch_p2(rewind_addr, exit);
    } else {
        let seek_addr = em.emit(Instruction::with_p4(
            Opcode::SeekIndexGE,
            index_cursor,
            0,
            keys.lo_first,
            lo_key(),
        ));
        em.patch_p2(seek_addr, exit);
    }
    if plan.lower.is_some_and(|(_, inclusive)| !inclusive) {
        let skip_start = em.new_label();
        em.place(skip_start);
        let past_bound = em.new_label();
        let gt_addr = em.emit(Instruction::with_p4(
            Opcode::IdxCompareGT,
            index_cursor,
            0,
            keys.lo_first,
            lo_key(),
        ));
        em.patch_p2(gt_addr, past_bound);
        let skip_next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
        em.patch_p2(skip_next_addr, skip_start);
        let exhausted_addr = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
        em.patch_p2(exhausted_addr, exit);
        em.place(past_bound);
    }
    let loop_start = em.new_label();
    em.place(loop_start);
    let row_skip = em.new_label();
    if keys.hi_len > 0 {
        let stop_opcode = if plan.upper.is_some_and(|(_, inclusive)| !inclusive) {
            Opcode::IdxCompareGE
        } else {
            Opcode::IdxCompareGT
        };
        let stop_addr = em.emit(Instruction::with_p4(
            stop_opcode,
            index_cursor,
            0,
            keys.hi_first,
            hi_key(),
        ));
        em.patch_p2(stop_addr, exit);
    }
    if let (Some(_), None) = (plan.upper, plan.lower) {
        let range_col = i32::try_from(plan.eq.len()).unwrap_or(0);
        em.emit(Instruction::new(
            Opcode::Column,
            index_cursor,
            range_col,
            keys.scratch,
        ));
        let null_addr = em.emit(Instruction::new(Opcode::IsNull, keys.scratch, 0, 0));
        em.patch_p2(null_addr, row_skip);
    }
    body(em, row_skip)?;
    em.place(row_skip);
    let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    Ok(())
}

/// #695: `WHERE a = ? AND b = ? [AND n >= ? AND n < ?] [AND other ...]`
/// as one composite index walk ([`plan_conjunct_seek`]); the terms the
/// walk does not enforce run as a per-row filter. Returns `Ok(false)` --
/// `em`/`reg` untouched -- when no index serves the `WHERE`, or for
/// `DISTINCT`.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_compile_conjunct_seek<F>(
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
    if matches!(select.distinct, Some(Distinctness::Distinct)) {
        return Ok(false);
    }
    let Some(where_expr) = &select.where_clause else {
        return Ok(false);
    };
    let scope = Scope::single_shared(schema, cursors.table).with_catalog(catalog);
    let Some(plan) = plan_conjunct_seek(where_expr, schema, &scope, stats, false) else {
        return Ok(false);
    };
    let Some(index) = schema.indexes.get(plan.index_position) else {
        return Ok(false);
    };
    let leading_name = index.columns.first().map_or("", |c| c.name.as_str());
    let index_cursor = cursors.sort;
    open_index_cursor(em, index, index_cursor, schema.database_p3())?;
    let keys = compile_conjunct_keys(em, reg, &scope, where_expr, &plan, end_label)?;
    let limit = compile_limit_setup(em, reg, &scope, select)?;
    let all = conjuncts(where_expr);
    let residual: Vec<&Expr> = plan
        .residual
        .iter()
        .filter_map(|c| all.get(*c).copied())
        .collect();
    emit_conjunct_index_walk(
        em,
        &plan,
        &keys,
        &collations(index),
        index_cursor,
        end_label,
        |em, row_skip| {
            emit_matched_row(
                em,
                reg,
                select,
                schema,
                cursors,
                index_cursor,
                leading_name,
                &limit,
                row_skip,
                end_label,
                catalog,
                &residual,
                sink,
            )
        },
    )?;
    Ok(true)
}

/// The one correct "every index entry with `lo <= key <= hi`" walk, shared
/// by `BETWEEN`, `=` and each `IN (...)` value (#298): a `NULL` bound
/// matches nothing (jump to `exit`); `SeekIndexGE(lo)` positions on the
/// first candidate (none: `exit`); then loop -- `IdxCompareGT(hi)` exits
/// once past the upper bound, `body` handles the positioned entry (it
/// receives `row_skip` to jump to on a missing table row), `IdxNext`
/// advances and re-enters the loop. A single `SeekIndexEq` is *not* a
/// substitute: it lands on one entry, and a non-unique index may hold many
/// equal to `lo`.
pub(super) fn emit_bounded_index_walk<B>(
    em: &mut Emitter,
    index_cursor: i32,
    lo_reg: i32,
    hi_reg: i32,
    leading_collation: Collation,
    exit: Label,
    body: B,
) -> Result<(), CodegenError>
where
    B: FnOnce(&mut Emitter, Label) -> Result<(), CodegenError>,
{
    let lo_null_addr = em.emit(Instruction::new(Opcode::IsNull, lo_reg, 0, 0));
    em.patch_p2(lo_null_addr, exit);
    if hi_reg != lo_reg {
        let hi_null_addr = em.emit(Instruction::new(Opcode::IsNull, hi_reg, 0, 0));
        em.patch_p2(hi_null_addr, exit);
    }
    let seek_addr = em.emit(Instruction::with_p4(
        Opcode::SeekIndexGE,
        index_cursor,
        0,
        lo_reg,
        P4::SeekKey(vec![leading_collation]),
    ));
    em.patch_p2(seek_addr, exit);
    let loop_start = em.new_label();
    em.place(loop_start);
    let stop_addr = em.emit(Instruction::with_p4(
        Opcode::IdxCompareGT,
        index_cursor,
        0,
        hi_reg,
        P4::SeekKey(vec![leading_collation]),
    ));
    em.patch_p2(stop_addr, exit);
    let row_skip = em.new_label();
    body(em, row_skip)?;
    em.place(row_skip);
    let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    Ok(())
}

/// Emits the upper-bound-only index walk `col < hi` / `col <= hi`
/// (#508): a `NULL` bound matches nothing (jump to `exit`);
/// `IdxRewind` positions on the index's first entry (empty: `exit`);
/// then loop -- `IdxCompareGT(hi)` (inclusive) or `IdxCompareGE(hi)`
/// (exclusive) exits once past the bound, `body` handles the positioned
/// entry (it receives `row_skip` to jump to on a missing table row),
/// `IdxNext` advances and re-enters the loop. The mirror image of the
/// lower-bound-only `SeekIndexGE` walk in
/// [`try_compile_forward_comparison_seek`].
fn emit_upper_bound_index_walk<B>(
    em: &mut Emitter,
    index_cursor: i32,
    (hi_reg, scratch): (i32, i32),
    inclusive: bool,
    leading_collation: Collation,
    exit: Label,
    body: B,
) -> Result<(), CodegenError>
where
    B: FnOnce(&mut Emitter, Label) -> Result<(), CodegenError>,
{
    let hi_null_addr = em.emit(Instruction::new(Opcode::IsNull, hi_reg, 0, 0));
    em.patch_p2(hi_null_addr, exit);
    let rewind_addr = em.emit(Instruction::new(Opcode::IdxRewind, index_cursor, 0, 0));
    em.patch_p2(rewind_addr, exit);
    let loop_start = em.new_label();
    em.place(loop_start);
    let stop_opcode = if inclusive {
        Opcode::IdxCompareGT
    } else {
        Opcode::IdxCompareGE
    };
    let stop_addr = em.emit(Instruction::with_p4(
        stop_opcode,
        index_cursor,
        0,
        hi_reg,
        P4::SeekKey(vec![leading_collation]),
    ));
    em.patch_p2(stop_addr, exit);
    let row_skip = em.new_label();
    // NULL keys sort first and satisfy no comparison.
    em.emit(Instruction::new(Opcode::Column, index_cursor, 0, scratch));
    let null_addr = em.emit(Instruction::new(Opcode::IsNull, scratch, 0, 0));
    em.patch_p2(null_addr, row_skip);
    body(em, row_skip)?;
    em.place(row_skip);
    let next_addr = em.emit(Instruction::new(Opcode::IdxNext, index_cursor, 0, 0));
    em.patch_p2(next_addr, loop_start);
    Ok(())
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use super::as_forward_comparison;
    use crate::codegen::row::compile_select_with_catalog_and_stats;
    use crate::codegen::row::explain_query_plan;
    use crate::codegen::row::planner::Stats;
    use crate::codegen::row::select::range_seek_index_position;
    use crate::codegen::row::{
        compile_select_with_catalog, compile_update, IndexSchema, IndexedColumn, TableSchema,
    };
    use crate::parser::ast::{Expr, ExprKind, Select, Update};
    use crate::parser::row::error::{parse_select, parse_update, ParseOutcome};
    use crate::parser::Span;
    use crate::value::Collation;
    use crate::value::Value;
    use crate::vm::row::{Opcode, Program};
    use std::collections::HashMap;

    const INDEX_ROOT: i32 = 3;

    fn select(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(s) => *s,
            other => panic!("expected {sql:?} to parse as a SELECT, got {other:?}"),
        }
    }

    fn update(sql: &str) -> Update {
        match parse_update(sql) {
            ParseOutcome::Accepted(u) => *u,
            other => panic!("expected {sql:?} to parse as an UPDATE, got {other:?}"),
        }
    }

    fn where_of(sql: &str) -> Expr {
        select(sql).where_clause.expect("WHERE clause")
    }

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

    /// `schema(..)` with its one index keyed on `key` (a column name or the
    /// text of an expression).
    fn keyed_on(key: &str) -> TableSchema {
        let mut schema = schema("TEXT", true, false);
        schema.indexes[0].columns[0].name = key.to_string();
        schema
    }

    // #945 `expression_index_key`'s decision `col.name.is_empty() ||
    // <names a table column>`: both false -> the key is parsed and compared.
    #[test]
    fn mcdc__codegen_row_select_range_scan_expression_index_key_265206ea__v1_an_expression_key_matches(
    ) {
        let wanted = where_of("SELECT 1 FROM t WHERE lower(b) = 'x'");
        let ExprKind::Binary { lhs, .. } = &wanted.kind else {
            panic!("equality");
        };
        assert_eq!(
            super::expression_index_key(&keyed_on("lower(b)"), lhs).as_deref(),
            Some("lower(b)")
        );
    }

    // First leaf true: an empty key text names no expression.
    #[test]
    fn mcdc__codegen_row_select_range_scan_expression_index_key_265206ea__v2_an_empty_key_never_matches(
    ) {
        let wanted = where_of("SELECT 1 FROM t WHERE lower(b) = 'x'");
        let ExprKind::Binary { lhs, .. } = &wanted.kind else {
            panic!("equality");
        };
        assert_eq!(super::expression_index_key(&keyed_on(""), lhs), None);
    }

    // Second leaf true: a key that is a table column is a plain column.
    #[test]
    fn mcdc__codegen_row_select_range_scan_expression_index_key_265206ea__v3_a_column_key_is_not_an_expression(
    ) {
        let wanted = where_of("SELECT 1 FROM t WHERE lower(b) = 'x'");
        let ExprKind::Binary { lhs, .. } = &wanted.kind else {
            panic!("equality");
        };
        assert_eq!(super::expression_index_key(&keyed_on("b"), lhs), None);
    }

    fn compile(sql: &str, schema: &TableSchema) -> Program {
        compile_select_with_catalog(&select(sql), schema, std::slice::from_ref(schema))
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn compile_upd(sql: &str, schema: &TableSchema) -> Program {
        compile_update(&update(sql), schema).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn has(program: &Program, opcode: Opcode) -> bool {
        program.instructions.iter().any(|i| i.opcode == opcode)
    }

    fn seeks(program: &Program) -> bool {
        has(program, Opcode::SeekIndexGE)
    }

    /// The cursor slot `OpenRead` bound to the index root page, if any.
    fn index_cursor(program: &Program) -> Option<i32> {
        program
            .instructions
            .iter()
            .find(|i| i.opcode == Opcode::OpenRead && i.p2 == INDEX_ROOT)
            .map(|i| i.p1)
    }

    fn reads_column_from_index(program: &Program) -> bool {
        let Some(cursor) = index_cursor(program) else {
            return false;
        };
        program
            .instructions
            .iter()
            .any(|i| i.opcode == Opcode::Column && i.p1 == cursor)
    }

    fn eqp_detail(sql: &str, schema: &TableSchema) -> String {
        let rows = explain_query_plan(
            &select(sql),
            std::slice::from_ref(schema),
            &HashMap::new(),
            std::slice::from_ref(schema),
        )
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        rows.first().map(|r| r.detail.clone()).unwrap_or_default()
    }

    // --- range_scan_327: `name == indexed_col && rowid_alias != idx` -------
    #[test]
    fn mcdc__codegen_row_select_range_scan_emit_matched_row_79427c66__v1_indexed_non_alias_column_is_read_from_the_index_cursor(
    ) {
        let p = compile(
            "SELECT a, b FROM t WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
        assert!(reads_column_from_index(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_emit_matched_row_79427c66__v2_indexed_rowid_alias_column_is_read_via_rowid(
    ) {
        let p = compile(
            "SELECT a, b FROM t WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, true),
        );
        assert!(seeks(&p));
        assert!(has(&p, Opcode::Rowid));
        assert!(!reads_column_from_index(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_emit_matched_row_79427c66__v3_non_indexed_column_is_read_from_the_table_cursor(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
        assert!(!reads_column_from_index(&p));
    }

    // --- range_scan_382: BETWEEN operands supported -----------------------
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_3f07d1cf__v1_both_bounds_literal_seeks(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_3f07d1cf__v2_computed_lower_bound_seeks(
    ) {
        // #280: a constant-arithmetic bound is loop-constant, computed
        // once before the seek same as a bare literal.
        let p = compile(
            "SELECT b FROM t WHERE a BETWEEN 1 + 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_3f07d1cf__v3_computed_upper_bound_seeks(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 5 + 1",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    // --- range_scan_392: BETWEEN operands match column affinity ----------
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_3962915e__v1_both_bounds_match_integer_affinity_seeks(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_3962915e__v2_text_lower_bound_against_integer_column_scans(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a BETWEEN 'x' AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(!seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_3962915e__v3_text_upper_bound_against_integer_column_scans(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 'x'",
            &schema("INTEGER", true, false),
        );
        assert!(!seeks(&p));
    }

    // ---------------------------------------------------------------------
    // #280: an uncorrelated scalar subquery (or constant arithmetic
    // composed of one) as a range-seek bound is now loop-constant-eligible
    // -- computed once before the seek, same as a literal. A correlated
    // subquery bound, or a bare `NULL` bound, still isn't eligible/seeks
    // an empty range respectively.
    // ---------------------------------------------------------------------
    #[test]
    fn range_seek_280_uncorrelated_subquery_bound_seeks() {
        let p = compile(
            "SELECT b FROM t WHERE a > (SELECT avg(a) FROM t)",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    // #924 (ADR 0043): every cursor open on an attached table -- the
    // table itself and the index a seek probes -- carries the table's
    // database index in P3.
    #[test]
    fn attached_table_opens_carry_its_database_in_p3() {
        let attached = TableSchema {
            database: 2,
            ..schema("INTEGER", true, false)
        };
        let opens = |p: &Program, root: i32| {
            p.instructions
                .iter()
                .filter(|i| i.opcode == Opcode::OpenRead && i.p2 == root)
                .map(|i| i.p3)
                .collect::<Vec<_>>()
        };

        let scan = compile("SELECT b FROM t", &attached);
        assert_eq!(opens(&scan, 2), vec![2], "{scan:?}");

        for sql in ["SELECT b FROM t WHERE a = 5", "SELECT b FROM t WHERE a > 5"] {
            let seek = compile(sql, &attached);
            assert_eq!(opens(&seek, INDEX_ROOT), vec![2], "{sql}: {seek:?}");
            assert_eq!(opens(&seek, 2), vec![2], "{sql}: {seek:?}");
        }
    }

    #[test]
    fn range_seek_280_correlated_subquery_bound_falls_back_to_scan() {
        let s = TableSchema {
            name: "s".to_string(),
            root_page: 9,
            columns: vec!["y".to_string()],
            column_types: vec!["INTEGER".to_string()],
            column_collations: vec![Collation::Binary],
            sql: "CREATE TABLE s (y INTEGER)".to_string(),
            ..Default::default()
        };
        let t = schema("INTEGER", true, false);
        let p = compile_select_with_catalog(
            &select("SELECT b FROM t WHERE a > (SELECT avg(y) FROM s WHERE s.y = t.a)"),
            &t,
            &[t.clone(), s],
        )
        .expect("expected the query to compile");
        assert!(!seeks(&p));
        assert!(has(&p, Opcode::Rewind));
    }

    #[test]
    fn range_seek_280_null_bound_seeks_an_empty_range() {
        let p = compile(
            "SELECT b FROM t WHERE a > (SELECT avg(a) FROM t WHERE 0)",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
        assert!(has(&p, Opcode::IsNull));
    }

    // --- #508: upper-bound-only comparisons walk from IdxRewind ---------
    fn upper_walks(program: &Program, exclusive: bool) -> bool {
        has(program, Opcode::IdxRewind)
            && !has(program, Opcode::SeekIndexGE)
            && !has(program, Opcode::Rewind)
            && has(program, Opcode::IsNull)
            && has(
                program,
                if exclusive {
                    Opcode::IdxCompareGE
                } else {
                    Opcode::IdxCompareGT
                },
            )
    }

    #[test]
    fn range_seek_508_upper_bound_shapes_walk_from_the_index_start() {
        let s = schema("INTEGER", true, false);
        for (sql, exclusive) in [
            ("SELECT b FROM t WHERE a < 5", true),
            ("SELECT b FROM t WHERE a <= 5", false),
            ("SELECT b FROM t WHERE 5 > a", true),
            ("SELECT b FROM t WHERE 5 >= a", false),
        ] {
            let p = compile(sql, &s);
            assert!(upper_walks(&p, exclusive), "{sql}: {p:?}");
            assert_eq!(
                eqp_detail(sql, &s),
                "SEARCH t USING INDEX idx (a<?)",
                "{sql}"
            );
        }
        // The exclusive/inclusive distinction is the stop opcode only.
        assert!(!has(
            &compile("SELECT b FROM t WHERE a < 5", &s),
            Opcode::IdxCompareGT
        ));
        assert!(!has(
            &compile("SELECT b FROM t WHERE a <= 5", &s),
            Opcode::IdxCompareGE
        ));
    }

    #[test]
    fn range_seek_508_upper_bound_row_seek_for_update() {
        let s = schema("INTEGER", true, false);
        let p = compile_upd("UPDATE t SET b = 'z' WHERE a < 5", &s);
        assert!(upper_walks(&p, true), "{p:?}");
        let p = compile_upd("UPDATE t SET b = 'z' WHERE 5 >= a", &s);
        assert!(upper_walks(&p, false), "{p:?}");
    }

    /// `lit < col` is a *lower* bound (the column is the greater side):
    /// it seeks exactly like `col > lit` and reports `(a>?)`. Before #508
    /// this spelling was flagged as an upper bound for the #498 estimate
    /// while being compiled as a lower-bound seek.
    #[test]
    fn range_seek_508_mirrored_lower_bound_still_seeks_forward() {
        let s = schema("INTEGER", true, false);
        for sql in [
            "SELECT b FROM t WHERE 5 < a",
            "SELECT b FROM t WHERE 5 <= a",
            "SELECT b FROM t WHERE a > 5",
        ] {
            let p = compile(sql, &s);
            assert!(seeks(&p) && !has(&p, Opcode::IdxRewind), "{sql}: {p:?}");
            assert_eq!(
                eqp_detail(sql, &s),
                "SEARCH t USING INDEX idx (a>?)",
                "{sql}"
            );
        }
        assert_eq!(
            as_forward_comparison(
                &select("SELECT b FROM t WHERE 5 < a")
                    .where_clause
                    .expect("where")
            )
            .map(|(col, _, inclusive, is_lower)| (
                col.to_string(),
                inclusive,
                is_lower
            )),
            Some(("a".to_string(), false, true))
        );
        assert_eq!(
            as_forward_comparison(
                &select("SELECT b FROM t WHERE 5 >= a")
                    .where_clause
                    .expect("where")
            )
            .map(|(col, _, inclusive, is_lower)| (
                col.to_string(),
                inclusive,
                is_lower
            )),
            Some(("a".to_string(), true, false))
        );
    }

    #[test]
    fn range_seek_508_upper_bound_needs_an_index_and_matching_affinity() {
        // No index: plain scan.
        let p = compile(
            "SELECT b FROM t WHERE a < 5",
            &schema("INTEGER", false, false),
        );
        assert!(has(&p, Opcode::Rewind) && !has(&p, Opcode::IdxRewind));
        // Text bound against an INTEGER column: plain scan (same rule as `>`).
        let p = compile(
            "SELECT b FROM t WHERE a < 'x'",
            &schema("INTEGER", true, false),
        );
        assert!(has(&p, Opcode::Rewind) && !has(&p, Opcode::IdxRewind));
    }

    // --- range_scan_518: row-seek (UPDATE) BETWEEN operands supported -----
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_ab031ffa__v1_update_between_literals_seeks(
    ) {
        let p = compile_upd(
            "UPDATE t SET b = 'z' WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_ab031ffa__v2_update_computed_lower_bound_seeks(
    ) {
        // #280: see `mcdc__codegen_row_select_range_scan_try_compile_between_seek_3f07d1cf__v2`'s identical comment.
        let p = compile_upd(
            "UPDATE t SET b = 'z' WHERE a BETWEEN 1 + 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_ab031ffa__v3_update_computed_upper_bound_seeks(
    ) {
        let p = compile_upd(
            "UPDATE t SET b = 'z' WHERE a BETWEEN 1 AND 5 + 1",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    // --- range_scan_528: row-seek (UPDATE) BETWEEN affinity ---------------
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_3962915e__v1_update_bounds_match_affinity_seeks(
    ) {
        let p = compile_upd(
            "UPDATE t SET b = 'z' WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_3962915e__v2_update_text_lower_bound_scans(
    ) {
        let p = compile_upd(
            "UPDATE t SET b = 'z' WHERE a BETWEEN 'x' AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(!seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_3962915e__v3_update_text_upper_bound_scans(
    ) {
        let p = compile_upd(
            "UPDATE t SET b = 'z' WHERE a BETWEEN 1 AND 'x'",
            &schema("INTEGER", true, false),
        );
        assert!(!seeks(&p));
    }

    // --- codegen_row_select_range_scan_like_literal_prefix_e3457195: LIKE prefix contains wildcard / single-char ------
    #[test]
    fn mcdc__codegen_row_select_range_scan_like_literal_prefix_e3457195__v1_plain_prefix_seeks() {
        let p = compile(
            "SELECT b FROM t WHERE a GLOB 'ab*'",
            &schema("TEXT", true, false),
        );
        assert!(seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_like_literal_prefix_e3457195__v2_prefix_with_inner_percent_scans(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a LIKE 'a%b%'",
            &schema("TEXT", true, false),
        );
        assert!(!seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_like_literal_prefix_e3457195__v3_prefix_with_underscore_scans(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a LIKE 'a_b%'",
            &schema("TEXT", true, false),
        );
        assert!(!seeks(&p));
    }

    // --- range_scan_672: `!glob && prefix has backslash` ------------------
    #[test]
    fn mcdc__codegen_row_select_range_scan_like_literal_prefix_492d32fb__v1_like_with_backslash_in_prefix_scans(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a LIKE 'a\\b%'",
            &schema("TEXT", true, false),
        );
        assert!(!seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_like_literal_prefix_492d32fb__v2_glob_with_backslash_in_prefix_seeks(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a GLOB 'a\\b*'",
            &schema("TEXT", true, false),
        );
        assert!(seeks(&p));
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_like_literal_prefix_492d32fb__v3_like_without_backslash_seeks(
    ) {
        let p = compile(
            "SELECT b FROM t WHERE a GLOB 'ab*'",
            &schema("TEXT", true, false),
        );
        assert!(seeks(&p));
    }

    // --- range_scan_1109: range_seek_index_position BETWEEN operands ------
    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_3f07d1cf__v1_literal_bounds_pick_the_index(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT b FROM t WHERE a BETWEEN 1 AND 5");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            Some(0)
        );
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_3f07d1cf__v2_computed_lower_bound_picks_the_index(
    ) {
        // #280: a constant-arithmetic bound is loop-constant.
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT b FROM t WHERE a BETWEEN 1 + 1 AND 5");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            Some(0)
        );
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_3f07d1cf__v3_computed_upper_bound_picks_the_index(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT b FROM t WHERE a BETWEEN 1 AND 5 + 1");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            Some(0)
        );
    }

    // --- range_scan_1114: range_seek_index_position BETWEEN affinity ------
    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_3962915e__v1_matching_affinity_picks_the_index(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT b FROM t WHERE a BETWEEN 1 AND 5");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            Some(0)
        );
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_3962915e__v2_text_lower_bound_picks_no_index(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT b FROM t WHERE a BETWEEN 'x' AND 5");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            None
        );
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_3962915e__v3_text_upper_bound_picks_no_index(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT b FROM t WHERE a BETWEEN 1 AND 'x'");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            None
        );
    }

    // --- codegen_row_select_range_scan_find_range_seek_detail_3f07d1cf: range_seek_index_position IN list ---------------
    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_02599d5e__v1_non_empty_literal_list_picks_the_index(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT b FROM t WHERE a IN (1, 2)");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            Some(0)
        );
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_02599d5e__v2_empty_list_picks_no_index(
    ) {
        let s = schema("INTEGER", true, false);
        let w = Expr {
            kind: ExprKind::In {
                expr: Box::new(column_expr("a")),
                list: vec![],
                negated: false,
            },
            span: column_expr("a").span,
        };
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            None
        );
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_02599d5e__v3_computed_list_member_picks_no_index(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT b FROM t WHERE a IN (1, 1 + 1)");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &Stats::default()),
            None
        );
    }

    // --- codegen_row_select_range_scan_find_range_seek_detail_3f07d1cf: EQP BETWEEN/= operands loop-constant ------------------
    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_3f07d1cf__v1_eqp_reports_index_search_for_literal_bounds(
    ) {
        let d = eqp_detail(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(d.contains("USING INDEX idx"), "{d}");
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_3f07d1cf__v2_eqp_reports_index_search_for_computed_lower_bound(
    ) {
        // #280: a constant-arithmetic bound is loop-constant.
        let d = eqp_detail(
            "SELECT b FROM t WHERE a BETWEEN 1 + 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(d.contains("USING INDEX"), "{d}");
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_3f07d1cf__v3_eqp_reports_index_search_for_computed_upper_bound(
    ) {
        let d = eqp_detail(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 5 + 1",
            &schema("INTEGER", true, false),
        );
        assert!(d.contains("USING INDEX"), "{d}");
    }

    // --- range_scan_1205: EQP BETWEEN affinity ----------------------------
    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_3962915e__v1_eqp_reports_index_search_when_affinity_matches(
    ) {
        let d = eqp_detail(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(d.contains("USING INDEX idx"), "{d}");
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_3962915e__v2_eqp_reports_scan_for_text_lower_bound(
    ) {
        let d = eqp_detail(
            "SELECT b FROM t WHERE a BETWEEN 'x' AND 5",
            &schema("INTEGER", true, false),
        );
        assert!(!d.contains("USING INDEX"), "{d}");
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_3962915e__v3_eqp_reports_scan_for_text_upper_bound(
    ) {
        let d = eqp_detail(
            "SELECT b FROM t WHERE a BETWEEN 1 AND 'x'",
            &schema("INTEGER", true, false),
        );
        assert!(!d.contains("USING INDEX"), "{d}");
    }

    // --- range_scan_1242: EQP IN list -------------------------------------
    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_02599d5e__v1_eqp_reports_index_search_for_literal_list(
    ) {
        let d = eqp_detail(
            "SELECT b FROM t WHERE a IN (1, 2)",
            &schema("INTEGER", true, false),
        );
        assert!(d.contains("USING INDEX idx"), "{d}");
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_02599d5e__v2_eqp_reports_scan_for_empty_list(
    ) {
        let s = schema("INTEGER", true, false);
        let mut sel = select("SELECT b FROM t WHERE a IN (1)");
        sel.where_clause = Some(Expr {
            kind: ExprKind::In {
                expr: Box::new(column_expr("a")),
                list: vec![],
                negated: false,
            },
            span: column_expr("a").span,
        });
        let rows = explain_query_plan(
            &sel,
            std::slice::from_ref(&s),
            &HashMap::new(),
            std::slice::from_ref(&s),
        )
        .unwrap();
        let d = rows.first().map(|r| r.detail.clone()).unwrap_or_default();
        assert!(!d.contains("USING INDEX"), "{d}");
    }

    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_02599d5e__v3_eqp_reports_scan_for_computed_list_member(
    ) {
        let d = eqp_detail(
            "SELECT b FROM t WHERE a IN (1, 1 + 1)",
            &schema("INTEGER", true, false),
        );
        assert!(!d.contains("USING INDEX"), "{d}");
    }

    // -----------------------------------------------------------------
    // #498: `!equality && !range_seek_wins(..)` -- the seek-versus-scan
    // gate, in each of the four functions that carry it. `stat4_stats()`
    // mirrors `tests/fixtures/btrees/stat4_range.db`'s histogram (4096
    // rows, 24 samples) on this module's `t(a, b)` / `idx(a)` schema:
    // `a BETWEEN 10 AND 3900` is a scan, `a BETWEEN 10 AND 20` a seek,
    // `a = 5` an equality probe that is never gated.
    // -----------------------------------------------------------------

    fn stat4_stats() -> Stats {
        use crate::codegen::row::planner::Stat4Sample;
        let samples = [
            132, 398, 455, 652, 911, 936, 1367, 1823, 1931, 2068, 2114, 2279, 2425, 2427, 2483,
            2735, 3191, 3194, 3390, 3647, 3737, 3759, 3956, 4047,
        ]
        .iter()
        .map(|&below| Stat4Sample {
            // The sample's key is the row with `below` rows before it.
            key: vec![Value::Integer(below + 1), Value::Integer(below + 1)],
            n_eq: vec![1, 1],
            n_lt: vec![below as u64, below as u64],
            n_dlt: vec![below as u64, below as u64],
        })
        .collect();
        Stats::from_stat1_rows(vec![(Some("idx".to_string()), "4096 1".to_string())])
            .with_stat4_samples("idx", samples)
    }

    fn compile_with_stats(sql: &str, schema: &TableSchema, stats: &Stats) -> Program {
        compile_select_with_catalog_and_stats(
            &select(sql),
            schema,
            std::slice::from_ref(schema),
            stats,
        )
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn eqp_detail_with_stats(sql: &str, schema: &TableSchema, stats: &Stats) -> String {
        let mut by_table = HashMap::new();
        by_table.insert(schema.name.clone(), stats.clone());
        let rows = explain_query_plan(
            &select(sql),
            std::slice::from_ref(schema),
            &by_table,
            std::slice::from_ref(schema),
        )
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        rows.first().map(|r| r.detail.clone()).unwrap_or_default()
    }

    // try_compile_between_seek_666267a3
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_666267a3__v1_equality_is_never_gated(
    ) {
        let p = compile_with_stats(
            "SELECT a, b FROM t WHERE a = 5",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert!(seeks(&p));
    }
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_666267a3__v2_a_narrow_range_seeks(
    ) {
        let p = compile_with_stats(
            "SELECT a, b FROM t WHERE a BETWEEN 10 AND 20",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert!(seeks(&p));
    }
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_between_seek_666267a3__v3_a_wide_range_falls_back_to_the_scan(
    ) {
        let p = compile_with_stats(
            "SELECT a, b FROM t WHERE a BETWEEN 10 AND 3900",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert!(!seeks(&p), "{p:?}");
        assert!(has(&p, Opcode::Rewind), "{p:?}");
    }

    // try_compile_range_row_seek_d0f7f7a2 (the aggregate path's row seek)
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_d0f7f7a2__v1_equality_is_never_gated(
    ) {
        let p = compile_with_stats(
            "SELECT count(b) FROM t WHERE a = 5",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert!(seeks(&p));
    }
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_d0f7f7a2__v2_a_narrow_range_seeks(
    ) {
        let p = compile_with_stats(
            "SELECT count(b) FROM t WHERE a BETWEEN 10 AND 20",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert!(seeks(&p));
    }
    #[test]
    fn mcdc__codegen_row_select_range_scan_try_compile_range_row_seek_d0f7f7a2__v3_a_wide_range_falls_back_to_the_scan(
    ) {
        let p = compile_with_stats(
            "SELECT count(b) FROM t WHERE a BETWEEN 10 AND 3900",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert!(!seeks(&p), "{p:?}");
        assert!(has(&p, Opcode::Rewind), "{p:?}");
    }

    // range_seek_index_position_with_d0f7f7a2 (the shared eligibility)
    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_d0f7f7a2__v1_equality_is_never_gated(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT * FROM t WHERE a = 5");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &stat4_stats()),
            Some(0)
        );
    }
    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_d0f7f7a2__v2_a_narrow_range_is_eligible(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT * FROM t WHERE a BETWEEN 10 AND 20");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &stat4_stats()),
            Some(0)
        );
    }
    #[test]
    fn mcdc__codegen_row_select_range_scan_range_seek_index_position_with_d0f7f7a2__v3_a_wide_range_is_not(
    ) {
        let s = schema("INTEGER", true, false);
        let w = where_of("SELECT * FROM t WHERE a BETWEEN 10 AND 3900");
        assert_eq!(
            range_seek_index_position(&w, &s, std::slice::from_ref(&s), &stat4_stats()),
            None
        );
    }

    // find_range_seek_detail_d0f7f7a2 (EXPLAIN QUERY PLAN mirror)
    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_d0f7f7a2__v1_equality_reports_the_probe(
    ) {
        let d = eqp_detail_with_stats(
            "SELECT a, b FROM t WHERE a = 5",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert_eq!(d, "SEARCH t USING INDEX idx (a=?)");
    }
    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_d0f7f7a2__v2_a_narrow_range_reports_the_seek(
    ) {
        let d = eqp_detail_with_stats(
            "SELECT a, b FROM t WHERE a BETWEEN 10 AND 20",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert_eq!(d, "SEARCH t USING INDEX idx (a>? AND a<?)");
    }
    #[test]
    fn mcdc__codegen_row_select_range_scan_find_range_seek_detail_d0f7f7a2__v3_a_wide_range_reports_the_scan(
    ) {
        let d = eqp_detail_with_stats(
            "SELECT a, b FROM t WHERE a BETWEEN 10 AND 3900",
            &schema("INTEGER", true, false),
            &stat4_stats(),
        );
        assert_eq!(d, "SCAN t");
    }
}
