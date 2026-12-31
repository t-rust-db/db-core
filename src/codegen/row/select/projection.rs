// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
use super::*;
use std::rc::Rc;
pub(super) enum ResultColumnPlan {
    Column(String),
    Expr(Expr),
}

pub(super) fn result_columns(select: &Select, schema: &TableSchema) -> Vec<ResultColumnPlan> {
    let mut out = Vec::new();
    for col in &select.columns {
        match col {
            ResultColumn::Star | ResultColumn::TableStar { .. } => {
                for name in &schema.columns {
                    out.push(ResultColumnPlan::Column(name.clone()));
                }
            }
            ResultColumn::Expr { expr, .. } => out.push(ResultColumnPlan::Expr(expr.clone())),
        }
    }
    out
}

/// A result column's collation for DISTINCT/UNION dedup purposes (#518):
/// an explicit `x COLLATE name` wins, else a bare column falls back to
/// its schema-declared `COLLATE` (default [`Collation::Binary`]) —
/// mirrors [`order_by::resolve_order_by`]'s identical fallback for
/// ORDER BY keys.
pub(super) fn result_column_collations(
    schema: &TableSchema,
    cols: &[ResultColumnPlan],
) -> Vec<Collation> {
    cols.iter()
        .map(|col| match col {
            ResultColumnPlan::Column(name) => schema
                .columns
                .iter()
                .position(|c| c == name)
                .and_then(|idx| schema.column_collations.get(idx).copied())
                .unwrap_or(Collation::Binary),
            ResultColumnPlan::Expr(expr) => {
                collation_of(expr).unwrap_or_else(|| match &order_by::strip_collate(expr).kind {
                    ExprKind::Column { name, .. } => schema
                        .columns
                        .iter()
                        .position(|c| c == name)
                        .and_then(|idx| schema.column_collations.get(idx).copied())
                        .unwrap_or(Collation::Binary),
                    _ => Collation::Binary,
                })
            }
        })
        .collect()
}

/// [`result_column_collations`] over a join (#608, #613): an explicit
/// `COLLATE`, else the column's declared collation resolved through
/// `scope`, else BINARY. `*`/`table.*` expand across `scope.tables` in
/// FROM order, skipping the NATURAL/USING columns `dedup_star` names, as
/// the joined projections do, so the collations line up column by column.
pub(super) fn joined_result_collations(
    select: &Select,
    scope: &Scope,
    dedup_star: &[std::collections::HashSet<String>],
) -> Vec<Collation> {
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
                    let suppressed = dedup_star.get(i);
                    for (idx, name) in binding.schema.columns.iter().enumerate() {
                        if !suppressed.is_some_and(|s| s.contains(&name.to_ascii_lowercase())) {
                            out.push(declared(binding, idx));
                        }
                    }
                }
            }
            ResultColumn::TableStar { table } => {
                if let Some(binding) = scope.tables.iter().find(|b| b.matches_qualifier(table)) {
                    out.extend((0..binding.schema.columns.len()).map(|idx| declared(binding, idx)));
                }
            }
            ResultColumn::Expr { expr, .. } => {
                out.push(expr_collation(scope, expr).unwrap_or(Collation::Binary));
            }
        }
    }
    out
}

/// Compiles each result column into a contiguous register range,
/// returning `(first, count)`. Each column is first compiled into
/// whatever register the bump allocator hands out next (a compound
/// expression, e.g. CASE or a function call, may itself allocate
/// temporaries before settling on its final result register), then
/// `Opcode::Copy`'d into a freshly reserved contiguous run — mirroring
/// the aggregate/snapshot dest-block pattern below (#141).
/// The scope a projection reads `cursor` through: a materialized
/// record's when `pseudo` (#605: its rowid is a stored field).
fn record_scope(
    schema: &Rc<TableSchema>,
    cursor: i32,
    pseudo: bool,
    catalog: &[TableSchema],
) -> Scope {
    let scope = Scope::single_shared(schema, cursor).with_catalog(catalog);
    if pseudo {
        scope.with_record_cursors()
    } else {
        scope
    }
}

pub(super) fn compile_row_values(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &Rc<TableSchema>,
    cols: &[ResultColumnPlan],
    cursor: i32,
    pseudo: bool,
    catalog: &[TableSchema],
) -> Result<(i32, usize), CodegenError> {
    let mut regs = Vec::with_capacity(cols.len());
    // One expression scope for the whole projection, built on first use:
    // `with_catalog` copies every `TableSchema` into a fresh
    // `Rc<[TableSchema]>`, and doing that per result column was ~60% of
    // `prepare` time for a plain five-column SELECT (#486).
    let mut expr_scope: Option<Scope> = None;
    for col in cols {
        let r = match col {
            ResultColumnPlan::Column(name) => {
                let idx =
                    column_index(schema, name).ok_or_else(|| CodegenError::UnknownColumn {
                        name: (*name).to_string(),
                    })?;
                let r = reg.alloc();
                if pseudo && is_rowid_field(schema, idx) {
                    // `cursor` is a post-`ORDER BY` `OpenPseudo` re-read
                    // of an already-materialized record (see
                    // `compile_sorted_scan`'s pass 1), not a live table
                    // cursor — there is no rowid to fetch via
                    // `Opcode::Rowid` (it isn't a table cursor at all).
                    // Pass 1 built this record via `emit_column_read`
                    // against the *real* cursor, which already resolved
                    // the rowid alias into an ordinary field at this
                    // same position — so a plain `Column` read recovers
                    // it here.
                    em.emit(Instruction::new(
                        Opcode::Column,
                        cursor,
                        i32::try_from(idx).map_err(|_| CodegenError::Unsupported {
                            reason: format!("column index {idx} does not fit in a P2 operand"),
                        })?,
                        r,
                    ));
                } else {
                    // Must go through `emit_column_read`, not a bare
                    // `Column`: this is the `*` / `tbl.*` expansion path, and
                    // an `INTEGER PRIMARY KEY` column is a NULL placeholder
                    // in the record. Emitting `Column` here is why
                    // `SELECT * FROM t` answered NULL for the rowid alias
                    // while `SELECT id FROM t` (which routes through
                    // `compile_value`) answered correctly.
                    emit_column_read(em, schema, cursor, idx, r)?;
                }
                r
            }
            ResultColumnPlan::Expr(expr) => {
                // A bare `name`/`tbl.name` reference — e.g. plain
                // `SELECT id FROM t ORDER BY id` — compiles as an `Expr`
                // here, not the `Column` variant above (that one is
                // reserved for `*`/`tbl.*` expansion), so it needs the
                // same pseudo-cursor rowid-alias special case: `Rowid`
                // only works against a real table cursor, and `cursor`
                // here may be the post-`ORDER BY` pseudo cursor instead.
                // A compound expression that merely *references* the
                // rowid alias (`id + 1`) isn't covered by this — falls
                // through to `compile_value`, matching this crate's
                // existing register-reuse limitations for compound
                // result-column expressions.
                if let ExprKind::Column {
                    name,
                    table: None,
                    catalog: None,
                } = &expr.kind
                {
                    let pseudo_rowid_idx = pseudo
                        .then(|| column_index(schema, name))
                        .flatten()
                        .filter(|idx| is_rowid_field(schema, *idx));
                    if let Some(idx) = pseudo_rowid_idx {
                        let r = reg.alloc();
                        em.emit(Instruction::new(
                            Opcode::Column,
                            cursor,
                            i32::try_from(idx).map_err(|_| CodegenError::Unsupported {
                                reason: format!("column index {idx} does not fit in a P2 operand"),
                            })?,
                            r,
                        ));
                        r
                    } else {
                        compile_value(
                            em,
                            reg,
                            expr_scope.get_or_insert_with(|| {
                                record_scope(schema, cursor, pseudo, catalog)
                            }),
                            expr,
                        )?
                    }
                } else {
                    compile_value(
                        em,
                        reg,
                        expr_scope
                            .get_or_insert_with(|| record_scope(schema, cursor, pseudo, catalog)),
                        expr,
                    )?
                }
            }
        };
        regs.push(r);
    }
    if cols.is_empty() {
        return Ok((reg.alloc(), 0));
    }
    let Some(&first) = regs.first() else {
        return Ok((reg.alloc(), 0));
    };
    Ok((pack_contiguous(em, reg, first, &regs), cols.len()))
}

/// The first register of a contiguous block holding `regs`, which start at
/// `first`, as `ResultRow`/`MakeRecord` require. A compound expression
/// allocates temporaries before its own result register, so then the values
/// are copied into a fresh run, reserved after every column has been
/// compiled so nothing else bump-allocates in between (#141).
pub(super) fn pack_contiguous(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    first: i32,
    regs: &[i32],
) -> i32 {
    let already_contiguous = regs
        .iter()
        .enumerate()
        .all(|(i, r)| *r == first.saturating_add(i32::try_from(i).unwrap_or(i32::MAX)));
    if already_contiguous {
        return first;
    }
    let dests: Vec<i32> = regs.iter().map(|_| reg.alloc()).collect();
    for (&r, &dest) in regs.iter().zip(&dests) {
        em.emit(Instruction::new(Opcode::Copy, r, dest, 0));
    }
    dests.first().copied().unwrap_or(first)
}

/// Computes each result column into a contiguous register run, then
/// hands `(first, count)` to `sink` — in place of always emitting
/// `ResultRow`, so this same call site works for `compile_select`
/// (whose sink emits `ResultRow`) and #208's `INSERT ... SELECT` (whose
/// sink feeds the row into `insert.rs`'s per-row write path).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_row_via_sink<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursor: i32,
    pseudo: bool,
    catalog: &[TableSchema],
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let cols = result_columns(select, schema);
    let (first, count) = compile_row_values(em, reg, schema, &cols, cursor, pseudo, catalog)?;
    sink(em, reg, first, i32::try_from(count).unwrap_or(0))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_distinct_guard(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursor: i32,
    pseudo: bool,
    distinct_cursor: i32,
    skip_label: Label,
    catalog: &[TableSchema],
) -> Result<(), CodegenError> {
    if !matches!(select.distinct, Some(Distinctness::Distinct)) {
        return Ok(());
    }
    let cols = result_columns(select, schema);
    let collations = result_column_collations(schema, &cols);
    let (first, _count) = compile_row_values(em, reg, schema, &cols, cursor, pseudo, catalog)?;
    emit_dedup_check(em, distinct_cursor, first, collations, skip_label);
    Ok(())
}

/// The `Found`/`IdxInsert` ephemeral-index dedup check, at the
/// register level: given a row already computed into `first..first+count`,
/// skip to `skip_label` if `dedup_cursor` has seen it before, else record
/// it. Shared by `emit_distinct_guard` (`SELECT DISTINCT`, against
/// `select.distinct`) and plain `UNION`'s compound-select dedup (#378),
/// which drives the same check across every arm's own result
/// columns/schema, sharing one cursor opened once for the whole
/// compound statement rather than once per arm.
pub(in crate::codegen::row) fn emit_dedup_check(
    em: &mut Emitter,
    dedup_cursor: i32,
    first: i32,
    collations: Vec<Collation>,
    skip_label: Label,
) {
    // db-core#527, mirroring sqlite3's own `Filter`/`FilterAdd` pair
    // ahead of its `NotFound` probe: a bloom-filter miss means the key
    // is definitely new, so control jumps straight to `IdxInsert`,
    // skipping the `Found` lookup entirely.
    let insert_label = em.new_label();
    let filter_addr = em.emit(Instruction::with_p4(
        Opcode::Filter,
        dedup_cursor,
        0,
        first,
        P4::SeekKey(collations.clone()),
    ));
    em.patch_p2(filter_addr, insert_label);
    let addr = em.emit(Instruction::with_p4(
        Opcode::Found,
        dedup_cursor,
        0,
        first,
        P4::SeekKey(collations.clone()),
    ));
    em.patch_p2(addr, skip_label);
    em.place(insert_label);
    em.emit(Instruction::with_p4(
        Opcode::FilterAdd,
        dedup_cursor,
        0,
        first,
        P4::SeekKey(collations.clone()),
    ));
    em.emit(Instruction::with_p4(
        Opcode::IdxInsert,
        dedup_cursor,
        first,
        0,
        P4::SeekKey(collations),
    ));
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::{
        compile_select_with_catalog, IndexSchema, IndexedColumn, TableSchema,
    };
    use crate::parser::ast::Select;
    use crate::parser::row::error::{parse_select, ParseOutcome};
    use crate::value::Collation;
    use crate::vm::row::{Opcode, Program};

    fn select(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(s) => *s,
            other => panic!("expected {sql:?} to parse as a SELECT, got {other:?}"),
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

    fn compile(sql: &str, schema: &TableSchema) -> Program {
        compile_select_with_catalog(&select(sql), schema, std::slice::from_ref(schema))
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn has(program: &Program, opcode: Opcode) -> bool {
        program.instructions.iter().any(|i| i.opcode == opcode)
    }

    // --- projection_78: `pseudo && rowid_alias == idx` --------------------
    #[test]
    fn mcdc__codegen_row_select_projection_compile_row_values_6bab8a72__v1_sorted_rowid_alias_is_re_read_as_a_pseudo_column(
    ) {
        let p = compile(
            "SELECT a FROM t ORDER BY b",
            &schema("INTEGER", false, true),
        );
        assert!(has(&p, Opcode::OpenPseudo));
        // Pass 1 reads the alias with `Rowid` off the real cursor exactly
        // once; pass 2 (pseudo) reads it back as a plain `Column`.
        let rowids = p
            .instructions
            .iter()
            .filter(|i| i.opcode == Opcode::Rowid)
            .count();
        assert_eq!(rowids, 1);
    }

    #[test]
    fn mcdc__codegen_row_select_projection_compile_row_values_6bab8a72__v2_unsorted_rowid_alias_is_read_via_rowid(
    ) {
        let p = compile("SELECT a FROM t", &schema("INTEGER", false, true));
        assert!(!has(&p, Opcode::OpenPseudo));
        assert!(has(&p, Opcode::Rowid));
    }

    #[test]
    fn mcdc__codegen_row_select_projection_compile_row_values_6bab8a72__v3_sorted_ordinary_column_never_touches_rowid(
    ) {
        let p = compile(
            "SELECT a FROM t ORDER BY b",
            &schema("INTEGER", false, false),
        );
        assert!(has(&p, Opcode::OpenPseudo));
        assert!(!has(&p, Opcode::Rowid));
    }

    // --- limit_scan 7d7c81b0 (#605): a sort record carries the rowid when
    // `has_rowid && rowid_alias.is_none() && reads_rowid`.
    fn rowids(program: &Program) -> usize {
        program
            .instructions
            .iter()
            .filter(|i| i.opcode == Opcode::Rowid)
            .count()
    }

    #[test]
    fn mcdc__codegen_row_select_limit_scan_compile_sorted_scan_7d7c81b0__v1_a_read_rowid_is_stored_in_the_sort_record(
    ) {
        let p = compile(
            "SELECT rowid, a FROM t ORDER BY b",
            &schema("TEXT", false, false),
        );
        assert_eq!(rowids(&p), 1, "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_limit_scan_compile_sorted_scan_7d7c81b0__v2_without_rowid_has_no_rowid(
    ) {
        let without = TableSchema {
            without_rowid: true,
            ..schema("TEXT", false, false)
        };
        let compiled = compile_select_with_catalog(
            &select("SELECT oid FROM t ORDER BY b"),
            &without,
            std::slice::from_ref(&without),
        );
        assert!(compiled.is_err());
    }

    #[test]
    fn mcdc__codegen_row_select_limit_scan_compile_sorted_scan_7d7c81b0__v3_an_integer_primary_key_is_already_a_field(
    ) {
        let p = compile(
            "SELECT rowid, b FROM t ORDER BY b",
            &schema("INTEGER", false, true),
        );
        // The INTEGER PRIMARY KEY's own read only; no extra rowid field.
        assert_eq!(rowids(&p), 1, "{p:?}");
    }

    #[test]
    fn mcdc__codegen_row_select_limit_scan_compile_sorted_scan_7d7c81b0__v4_a_query_not_reading_rowid_stores_none(
    ) {
        let p = compile("SELECT a FROM t ORDER BY b", &schema("TEXT", false, false));
        assert_eq!(rowids(&p), 0, "{p:?}");
    }

    // --- post_group d487362d (#607): `group_order` declines when there is
    // no GROUP BY, the ORDER BY has another length, or DISTINCT is set.
    fn group_order_of(sql: &str) -> Option<Vec<bool>> {
        super::super::post_group::group_order(&select(sql), &schema("TEXT", false, false))
    }

    #[test]
    fn mcdc__codegen_row_select_post_group_group_order_d487362d__v1_order_by_the_group_key_is_taken(
    ) {
        assert_eq!(
            group_order_of("SELECT a, count(*) FROM t GROUP BY a ORDER BY a DESC"),
            Some(vec![true])
        );
    }

    #[test]
    fn mcdc__codegen_row_select_post_group_group_order_d487362d__v2_no_group_by_declines() {
        assert_eq!(group_order_of("SELECT count(*) FROM t ORDER BY 1"), None);
    }

    #[test]
    fn mcdc__codegen_row_select_post_group_group_order_d487362d__v3_a_longer_order_by_declines() {
        assert_eq!(
            group_order_of("SELECT a, count(*) FROM t GROUP BY a ORDER BY a, b"),
            None
        );
    }

    #[test]
    fn mcdc__codegen_row_select_post_group_group_order_d487362d__v4_distinct_declines() {
        assert_eq!(
            group_order_of("SELECT DISTINCT a FROM t GROUP BY a ORDER BY a"),
            None
        );
    }
}
