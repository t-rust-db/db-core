// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
use super::aggregate::{
    compile_grouped_scan, select_has_aggregate, try_compile_index_ordered_group_by,
};
use super::index_scan::{try_compile_index_ordered_scan, try_compile_partial_sorted_index_scan};
use super::limit_scan::{
    compile_direct_scan, compile_limit_setup, compile_sorted_scan, emit_limit_guard,
    emit_offset_guard,
};
use super::order_by::{
    output_column_names, resolve_compound_order_by, resolve_order_by,
    resolve_single_table_group_terms, OrderByTarget,
};
use super::projection::{compile_row_values, result_columns, ResultColumnPlan};
use super::*;
use crate::codegen::row::index_maintenance::valid_table_root_page;
use std::rc::Rc;
/// Compiles `select` against `schema` (the resolved `FROM` table) into
/// a `Program`. Single-table only — a `select.from` with a non-empty
/// `joins` list (#237) has more than one table to resolve schemas for,
/// which this single-`schema` signature has no way to accept; use
/// [`compile_select_joined`] instead. A `FROM` table that's a subquery
/// (#257) is materialized into an ephemeral table — `schema` in that
/// case must be the caller-resolved synthetic schema describing the
/// subquery's own projected columns, not a catalog lookup.
pub fn compile_select(select: &Select, schema: &TableSchema) -> Result<Program, CodegenError> {
    compile_select_with_catalog(select, schema, std::slice::from_ref(schema))
}

/// [`compile_select`], plus `catalog` — the full table catalog (#238),
/// used to resolve a scalar/`IN`/`EXISTS` subquery expression's own
/// `FROM` table when it names a table other than `schema` itself.
/// `compile_select` is the common case (no cross-table subquery
/// support needed, or a subquery that only ever selects from `schema`
/// itself) and just calls through with `catalog = [schema]`.
pub fn compile_select_with_catalog(
    select: &Select,
    schema: &TableSchema,
    catalog: &[TableSchema],
) -> Result<Program, CodegenError> {
    compile_select_with_catalog_and_stats(
        select,
        schema,
        catalog,
        &crate::codegen::row::planner::Stats::default(),
    )
}

/// [`compile_select_with_catalog`], plus `stats` — this table's
/// `ANALYZE`-derived [`crate::codegen::row::planner::Stats`] (#485), threaded down to
/// [`compile_direct_scan`]'s skip-scan dispatch. `compile_select_with_catalog`
/// is the common case (no stats available/needed, e.g. every existing
/// caller before #485) and just calls through with `Stats::default()`
/// — the same "no ANALYZE history behaves exactly as before" guarantee
/// this module's stats consumers already give.
pub fn compile_select_with_catalog_and_stats(
    select: &Select,
    schema: &TableSchema,
    catalog: &[TableSchema],
    stats: &crate::codegen::row::planner::Stats,
) -> Result<Program, CodegenError> {
    if select.scope.is_some() {
        return Err(CodegenError::Unsupported {
            reason: "SINCE/UNTIL (ADR 0018) is only available through the stream engine"
                .to_string(),
        });
    }
    let Some(from) = &select.from else {
        return compile_select_no_from(select, catalog);
    };
    if !from.joins.is_empty() {
        return Err(CodegenError::Unsupported {
            reason: "this SELECT's FROM clause has a JOIN — call compile_select_joined with \
                     every joined table's schema instead of compile_select"
                .to_string(),
        });
    }
    if !select.compound.is_empty() {
        return Err(CodegenError::Unsupported {
            reason: "this SELECT is a UNION compound — call compile_select_compound instead"
                .to_string(),
        });
    }
    check_table_star_qualifiers(select, &from.first)?;

    let mut em = Emitter::new();
    em.enable_const_hoisting();
    let mut reg = RegAlloc::new();

    let init_addr = em.emit(Instruction::new(Opcode::Init, 0, 0, 0));
    let body_start = em.new_label();
    em.place(body_start);
    em.patch_p2(init_addr, body_start);

    let cursors = ScanCursors::for_standalone_select();
    // #1117: an aggregate reads a UNION ALL as it is produced.
    let union = match &from.first.kind {
        TableRefKind::Subquery(inner) if streams_into_aggregate(select, inner) => Some(inner),
        _ => None,
    };
    match &from.first.kind {
        TableRefKind::Subquery(_) if union.is_some() => {}
        TableRefKind::Name(_) => {
            let root_page = valid_table_root_page(schema)?;
            em.emit(Instruction::new(
                Opcode::OpenRead,
                cursors.table,
                root_page,
                schema.database_p3(),
            ));
        }
        TableRefKind::Unnest { .. } => {
            return Err(CodegenError::Unsupported {
                reason: "UNNEST is only available in the column dialect".into(),
            })
        }
        TableRefKind::Subquery(subquery) => {
            crate::codegen::row::subquery::materialize_from_subquery(
                &mut em,
                &mut reg,
                subquery,
                catalog,
                cursors.table,
            )?;
        }
    }

    let end_label = em.new_label();
    let mut sink = |em: &mut Emitter, _reg: &mut RegAlloc, first: i32, count: i32| {
        em.emit(Instruction::new(Opcode::ResultRow, first, count, 0));
        Ok(())
    };
    // One shared copy of the schema for every `Scope` this compile
    // builds (#252): the scan strategies below take `&Rc<TableSchema>`.
    let schema = Rc::new(schema.clone());
    reg.streamed_union = union.map(|u| (**u).clone());
    compile_select_scan(
        &mut em, &mut reg, select, &schema, cursors, end_label, catalog, stats, &mut sink,
    )?;

    em.place(end_label);
    em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));

    Ok(em.finish())
}

/// Whether `select` aggregates the rows of `inner`, a `UNION ALL` of table
/// reads that nothing has to see whole (#1117).
fn streams_into_aggregate(select: &Select, inner: &Select) -> bool {
    (!select.group_by.is_empty() || select_has_aggregate(select))
        && !super::window::select_has_window(select)
        && inner.recursion.is_none()
        && inner.order_by.is_empty()
        && inner.limit.is_none()
        && inner.from.is_some()
        && !inner.compound.is_empty()
        && inner
            .compound
            .iter()
            .all(|arm| arm.op == CompoundOp::UnionAll && arm.from.is_some())
}

/// `tbl.*` names the FROM item by its alias when it has one and by its
/// name otherwise; sqlite3 refuses any other qualifier with `no such
/// table` (#650). The joined path resolves it per binding; here the one
/// FROM item is checked once, before codegen treats every `x.*` as `*`.
pub(crate) fn check_table_star_qualifiers(
    select: &Select,
    item: &TableRef,
) -> Result<(), CodegenError> {
    let qualifier = item.alias.as_deref().or(item.name()).unwrap_or("");
    for col in &select.columns {
        if let ResultColumn::TableStar { table } = col {
            if !table.eq_ignore_ascii_case(qualifier) {
                return Err(CodegenError::Rejected(format!("no such table: {table}")));
            }
        }
    }
    Ok(())
}

/// sqlite3 refuses `HAVING` without `GROUP BY` unless a result column of
/// the same `SELECT` is an aggregate (one only in the `HAVING`, in an
/// `ORDER BY` or in a subquery does not count): `HAVING clause on a
/// non-aggregate query`. Checks `select`, its compound arms and every
/// `FROM` subquery, which is where CTEs and views have been expanded to
/// by now (#650).
pub(crate) fn check_having_clauses(select: &Select) -> Result<(), CodegenError> {
    check_having(select.having.as_ref(), &select.group_by, &select.columns)?;
    check_from_having(select.from.as_ref())?;
    for arm in &select.compound {
        check_having(arm.having.as_ref(), &arm.group_by, &arm.columns)?;
        check_from_having(arm.from.as_ref())?;
    }
    Ok(())
}

fn check_having(
    having: Option<&Expr>,
    group_by: &[Expr],
    columns: &[ResultColumn],
) -> Result<(), CodegenError> {
    if having.is_some() && group_by.is_empty() && !columns_have_aggregate(columns) {
        return Err(CodegenError::Rejected(
            "HAVING clause on a non-aggregate query".to_string(),
        ));
    }
    Ok(())
}

fn check_from_having(from: Option<&FromClause>) -> Result<(), CodegenError> {
    let Some(from) = from else {
        return Ok(());
    };
    for item in std::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)) {
        if let TableRefKind::Subquery(inner) = &item.kind {
            check_having_clauses(inner)?;
        }
    }
    Ok(())
}

/// A FROM-less `SELECT <expr>[, ...]` (#260) — SQLite's normal way to
/// call a zero-arg built-in (`SELECT sqlite_version();`) or evaluate a
/// bare expression (`SELECT 1 + 1;`). No cursor, no scan loop: the
/// column list is compiled once against an empty schema and emitted
/// as exactly one row. `*`/`tbl.*` and any clause that presumes a
/// table (WHERE/GROUP BY/HAVING/ORDER BY/LIMIT/DISTINCT/compound) has
/// nothing to operate over here and is rejected as unsupported rather
/// than silently no-op'd.
pub(super) fn compile_select_no_from(
    select: &Select,
    catalog: &[TableSchema],
) -> Result<Program, CodegenError> {
    if select.where_clause.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.distinct.is_some()
        || !select.compound.is_empty()
    {
        return Err(CodegenError::Unsupported {
            reason: "a FROM-less SELECT only supports a bare expression list — no WHERE/GROUP \
                     BY/HAVING/ORDER BY/LIMIT/DISTINCT/compound clause"
                .to_string(),
        });
    }

    let mut em = Emitter::new();
    em.enable_const_hoisting();
    let mut reg = RegAlloc::new();

    let init_addr = em.emit(Instruction::new(Opcode::Init, 0, 0, 0));
    let body_start = em.new_label();
    em.place(body_start);
    em.patch_p2(init_addr, body_start);

    compile_constant_row(
        &mut em,
        &mut reg,
        &select.columns,
        catalog,
        &mut |em: &mut Emitter, _reg: &mut RegAlloc, first: i32, count: i32| {
            em.emit(Instruction::new(Opcode::ResultRow, first, count, 0));
            Ok(())
        },
    )?;
    em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));

    Ok(em.finish())
}

/// One FROM-less row: `columns` compiled once against an empty schema
/// and handed to `sink` as `(first, count)`. Shared by a top-level
/// FROM-less SELECT (#260) and a FROM subquery or `VALUES` row
/// materialized into an ephemeral table (#611). `*`/`tbl.*` has no
/// table to expand and is rejected.
pub(crate) fn compile_constant_row<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    columns: &[ResultColumn],
    catalog: &[TableSchema],
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let mut cols = Vec::with_capacity(columns.len());
    for col in columns {
        let ResultColumn::Expr { expr, .. } = col else {
            return Err(CodegenError::Unsupported {
                reason: "`*`/`tbl.*` has no table to expand in a FROM-less SELECT".to_string(),
            });
        };
        cols.push(ResultColumnPlan::Expr(expr.clone()));
    }
    let no_table = Rc::new(TableSchema {
        name: String::new(),
        database: 0,
        root_page: 0,
        columns: vec![],
        column_types: vec![],
        column_collations: vec![],
        without_rowid: false,
        strict: false,
        is_virtual: false,
        sql: String::new(),
        indexes: vec![],
        partial_indexes: Vec::new(),
        rowid_alias: None,
    });
    let (first, count) = compile_row_values(em, reg, &no_table, &cols, -1, false, catalog)?;
    sink(em, reg, first, i32::try_from(count).unwrap_or(0))
}

/// Which arm of [`compile_select_scan`]'s dispatch a single-table
/// `select` takes -- the decision [`super::eqp::explain_query_plan`]
/// must agree with (#282): only [`ScanDispatch::Direct`] ever reaches
/// `compile_direct_scan`'s rowid/covering-index/range/skip-scan seeks;
/// every other arm `Rewind`s the table (or, for the aggregate arm's
/// index-only fast paths, walks an index -- see
/// `aggregate::find_index_only_count`/`find_index_only_sum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScanDispatch {
    /// `GROUP BY`: `try_compile_index_ordered_group_by`/`compile_grouped_scan`.
    GroupBy,
    /// An aggregate with no `GROUP BY` (#287's implicit whole-table group).
    Aggregate,
    /// No aggregate, no `ORDER BY`: `compile_direct_scan`.
    Direct,
    /// `ORDER BY`: index-ordered or `Sorter`-backed scan, never a seek.
    Sorted,
}

/// Mirrors the `if` chain at the top of [`compile_select_scan`] exactly
/// -- keep the two in step (`eqp.rs`'s program-vs-plan invariant test
/// fails otherwise).
pub(super) fn scan_dispatch(select: &Select) -> ScanDispatch {
    if !select.group_by.is_empty() {
        ScanDispatch::GroupBy
    } else if select_has_aggregate(select) {
        ScanDispatch::Aggregate
    } else if select.order_by.is_empty() {
        ScanDispatch::Direct
    } else {
        ScanDispatch::Sorted
    }
}

/// The scan/filter/project core of `compile_select`, minus the
/// `Init`/`OpenRead`/`Halt` bracketing — factored out so #208's `INSERT
/// ... SELECT` codegen can drive the same scan (with its own cursor
/// numbers and its own `OpenRead` already emitted) and substitute a
/// different per-row `sink` in place of `ResultRow`. Generic over `sink`
/// (rather than a `dyn FnMut` trait object) per this codebase's
/// qualified-subset gate (`make check-mvl-limit`) — no dynamic dispatch.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_select_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    stats: &crate::codegen::row::planner::Stats,
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    // A windowed select, wherever it is written, scans its own way.
    if super::window::select_has_window(select) {
        return super::window::compile_windowed_scan(
            em,
            reg,
            select,
            std::slice::from_ref(&**schema),
            catalog,
            end_label,
            sink,
        );
    }
    // #604: an aliased table is known by its alias alone (`SELECT x.abc
    // FROM t AS x`; `t.abc` is then refused, as in sqlite3). Every scope
    // this scan builds binds `schema.name`, so rename it here, once, the
    // way a FROM subquery is already named after its alias. Statistics
    // and the root page were looked up by the real name before this.
    let aliased;
    let schema = match select
        .from
        .as_ref()
        .map(|f| (&f.first.kind, &f.first.alias))
    {
        Some((TableRefKind::Name(_), Some(alias))) if !alias.eq_ignore_ascii_case(&schema.name) => {
            aliased = Rc::new(TableSchema {
                name: alias.clone(),
                ..(**schema).clone()
            });
            &aliased
        }
        _ => schema,
    };
    // #610: GROUP BY positions and aliases, HAVING aliases, as sqlite3
    // resolves them.
    let resolved;
    let select = match resolve_single_table_group_terms(select, schema)? {
        Some(select) => {
            resolved = select;
            &resolved
        }
        None => select,
    };
    // #597: ORDER BY / DISTINCT over an aggregate's output: run the
    // aggregate below without them, then sort or dedup its rows.
    if super::post_group::needs_post_group(select, schema) {
        return super::post_group::compile_post_group(
            em, reg, select, schema, cursors, end_label, catalog, stats, sink,
        );
    }
    compile_select_scan_body(
        em, reg, select, schema, cursors, end_label, catalog, stats, sink,
    )
}

/// [`compile_select_scan`] past the #597 post-aggregation check: what
/// [`super::post_group::compile_post_group`] runs for the aggregate
/// itself (calling back into `compile_select_scan` would instantiate it
/// with ever deeper sink closures).
#[allow(clippy::too_many_arguments)]
pub(super) fn compile_select_scan_body<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schema: &Rc<TableSchema>,
    cursors: ScanCursors,
    end_label: Label,
    catalog: &[TableSchema],
    stats: &crate::codegen::row::planner::Stats,
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    if !select.group_by.is_empty() {
        if try_compile_index_ordered_group_by(
            em, reg, select, schema, cursors, end_label, catalog, false, sink,
        )? {
            return Ok(());
        }
        // #631 spike: the Sorter-backed `compile_grouped_scan` path won
        // over #570's HashAgg opcodes — sqlite3's own C implementation
        // gets this fast via the Sorter, so the gap was implementation
        // overhead to hunt down, not the algorithm. #570's unwired
        // codegen (`aggregate/hash.rs`) is deleted per ADR-0015 §5
        // (#407); its `vm::row` HashAgg* opcodes remain, now with no
        // emitter.
        return compile_grouped_scan(
            em, reg, select, schema, cursors, end_label, catalog, false, None, stats, sink,
        );
    }
    // #287: no explicit GROUP BY, but the SELECT list/HAVING has an
    // aggregate call — the whole table is one implicit group, reusing
    // `compile_grouped_scan`'s machinery with an empty GROUP BY key
    // (so every row belongs to the same synthetic group) and
    // `implicit_group: true` (so a zero-row table still flushes one
    // row — count(*) = 0, other aggregates NULL — instead of zero
    // rows the way an explicit `GROUP BY` over no matches would).
    if select_has_aggregate(select) {
        // A streamed union (#1117) is no b-tree to count or seek.
        let table = reg.streamed_union.is_none();
        if table
            && super::aggregate::try_compile_index_only_count(
                em, reg, select, schema, cursors, catalog, sink,
            )?
        {
            return Ok(());
        }
        if table
            && super::aggregate::try_compile_index_only_sum(em, reg, select, schema, cursors, sink)?
        {
            return Ok(());
        }
        if super::aggregate::try_compile_direct_agg_scan(
            em, reg, select, schema, cursors, end_label, catalog, stats, sink,
        )? {
            return Ok(());
        }
        return compile_grouped_scan(
            em, reg, select, schema, cursors, end_label, catalog, true, None, stats, sink,
        );
    }
    if select.having.is_some() {
        return Err(CodegenError::Unsupported {
            reason: "HAVING without GROUP BY not yet supported".to_string(),
        });
    }

    let order_by_plans = resolve_order_by(select, schema)?;
    if order_by_plans.is_empty() {
        return compile_direct_scan(
            em, reg, select, schema, cursors, end_label, catalog, stats, sink,
        );
    }
    if try_compile_index_ordered_scan(
        em,
        reg,
        select,
        schema,
        &order_by_plans,
        cursors,
        end_label,
        catalog,
        sink,
    )? {
        return Ok(());
    }
    if try_compile_partial_sorted_index_scan(
        em,
        reg,
        select,
        schema,
        &order_by_plans,
        cursors,
        end_label,
        catalog,
        sink,
    )? {
        Ok(())
    } else {
        compile_sorted_scan(
            em,
            reg,
            select,
            schema,
            &order_by_plans,
            cursors,
            end_label,
            catalog,
            sink,
        )
    }
}

/// The number of columns `select` projects against `schema` — used by
/// #208's `INSERT ... SELECT` codegen to validate row shape against the
/// target column list at compile time, the same way a literal `VALUES`
/// row's length is checked.
pub(crate) fn select_result_column_count(select: &Select, schema: &TableSchema) -> usize {
    result_columns(select, schema).len()
}

/// [`select_result_column_count`]'s joined counterpart (#250's `INSERT
/// ... SELECT` + JOIN): the number of columns `select` projects against
/// `schemas` (one per `FROM` table, same order as `table_refs` — the
/// `FROM` clause's table references, used only to resolve a `table.*`
/// qualifier to its schema). Known narrower-than-ideal scope: unlike
/// `compile_select_joined_scan`'s actual projection, this count doesn't
/// account for NATURAL/USING's `SELECT *` de-duplication (it has no
/// `dedup_star` to consult — building one here would duplicate
/// `compile_select_joined_scan`'s join-constraint synthesis just for a
/// count) — a `SELECT *` combined with `INSERT ... SELECT` across a
/// NATURAL/USING join may over-count relative to what actually gets
/// projected. Ordinary `ON`-constrained joins (this ticket's tested
/// shape) are unaffected.
pub(crate) fn select_result_column_count_joined(
    select: &Select,
    schemas: &[TableSchema],
    table_refs: &[&TableRef],
) -> Result<usize, CodegenError> {
    let mut count = 0usize;
    for col in &select.columns {
        match col {
            ResultColumn::Star => {
                count = count.saturating_add(schemas.iter().map(|s| s.columns.len()).sum());
            }
            ResultColumn::TableStar { table } => {
                let idx = table_refs
                    .iter()
                    .position(|t| {
                        t.alias
                            .as_deref()
                            .or(t.name())
                            .unwrap_or("")
                            .eq_ignore_ascii_case(table)
                    })
                    .ok_or_else(|| CodegenError::UnknownColumn {
                        name: format!("{table}.*"),
                    })?;
                // `idx` was just found in `table_refs`, which `schemas`
                // mirrors one-to-one; a miss here is a planner bug (#232).
                let n = schemas.get(idx).map(|s| s.columns.len()).ok_or_else(|| {
                    CodegenError::Internal {
                        reason: format!("no schema for FROM item {idx} ({table}.*)"),
                    }
                })?;
                count = count.saturating_add(n);
            }
            ResultColumn::Expr { .. } => count = count.saturating_add(1),
        }
    }
    Ok(count)
}

/// Turns a `UNION ALL` arm into a standalone `Select` so it can be fed
/// through [`select_result_column_count`]/[`compile_select_scan`] the
/// same way the compound's first arm is — `order_by`/`limit` are always
/// empty since those bind to the whole compound statement, not any one
/// arm (see [`crate::parser::ast::Select::compound`]).
pub(crate) fn arm_as_select(arm: &CompoundSelect) -> Select {
    Select {
        with_clause: None,
        distinct: arm.distinct,
        columns: arm.columns.clone(),
        from: arm.from.clone(),
        where_clause: arm.where_clause.clone(),
        group_by: arm.group_by.clone(),
        having: arm.having.clone(),
        compound: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        scope: None,
        recursion: None,
        span: arm.span,
    }
}

/// Compiles a `UNION [ALL]` compound `SELECT` (#240 for `UNION ALL`,
/// #377/#378 for plain `UNION`): `first` against `first_schema`, then
/// each of `select.compound`'s arms against its paired schema in
/// `arm_schemas` (same order, one per arm). Each arm gets its own
/// `OpenRead`/scan/`ResultRow` block with cursor numbers offset by
/// `ScanCursors::for_arm`, so arms never collide even when an arm
/// itself uses a sort or DISTINCT cursor. `first`'s `order_by`/`limit`
/// apply to the whole compound statement, but are not yet implemented
/// here — sorting/limiting a concatenation of independent scans needs
/// a shared sorter across arms, which is out of this ticket's scope;
/// callers must reject a non-empty `order_by`/`limit` before calling
/// this.
///
/// If any arm's `op` is `CompoundOp::Union`, every row from every arm
/// (not just that arm's own) goes into one sorter keyed on all columns,
/// and the last row of each run of equal rows is emitted (#1101): as in
/// sqlite3, `SELECT 1 UNION SELECT 1.0` is `1.0`, and without `ORDER BY`
/// the rows come out sorted. Mixing `UNION` and `UNION ALL` arms in one
/// statement (rare in practice) is simplified to "any `UNION` arm dedups
/// the whole result", rather than SQLite's pairwise left-to-right
/// operator semantics — a known, documented narrowing rather than the
/// general case.
///
/// Joins within any arm are out of scope for this ticket — every arm's
/// `from` must have no joins. A subquery-in-`FROM` arm (including a
/// CTE reference, #424) is materialized per-arm via
/// [`crate::codegen::row::subquery::materialize_from_subquery`], the same
/// as the single-`SELECT` path.
pub fn compile_select_compound(
    first: &Select,
    first_schema: &TableSchema,
    arm_schemas: &[TableSchema],
    catalog: &[TableSchema],
) -> Result<Program, CodegenError> {
    let mut em = Emitter::new();
    let mut reg = RegAlloc::new();
    let init_addr = em.emit(Instruction::new(Opcode::Init, 0, 0, 0));
    let body_start = em.new_label();
    em.place(body_start);
    em.patch_p2(init_addr, body_start);
    let end_label = em.new_label();
    let mut sink = |em: &mut Emitter, _reg: &mut RegAlloc, first: i32, count: i32| {
        em.emit(Instruction::new(Opcode::ResultRow, first, count, 0));
        Ok(())
    };
    compile_select_compound_scan(
        &mut em,
        &mut reg,
        first,
        first_schema,
        arm_schemas,
        catalog,
        0,
        end_label,
        &mut sink,
    )?;
    em.place(end_label);
    em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    Ok(em.finish())
}

/// #940: a SELECT core without FROM reads one row, as sqlite3's does --
/// `SELECT 1 WHERE …`, `SELECT 1 UNION ALL SELECT 2`, `SELECT k FROM a
/// UNION ALL SELECT 'lit'`, `SELECT count(*) WHERE 1`. Gives such a core
/// (the first one, when it has a clause a bare expression list can't,
/// and every FROM-less compound arm) the one-row source `FROM (SELECT
/// 1)`, so the ordinary scan and compound paths compile it. A `*` stays
/// FROM-less: sqlite3 refuses it ("no tables specified"), and so does the
/// constant-row path.
pub(crate) fn with_one_row_sources(select: &Select) -> std::borrow::Cow<'_, Select> {
    let has_star = |columns: &[ResultColumn]| {
        columns
            .iter()
            .any(|c| matches!(c, ResultColumn::Star | ResultColumn::TableStar { .. }))
    };
    let first_needs = select.from.is_none()
        && !has_star(&select.columns)
        && (super::window::select_has_window(select)
            || select.where_clause.is_some()
            || !select.group_by.is_empty()
            || select.having.is_some()
            || select.distinct.is_some()
            || !select.order_by.is_empty()
            || select.limit.is_some()
            || !select.compound.is_empty());
    let arm_needs =
        |arm: &crate::parser::ast::CompoundSelect| arm.from.is_none() && !has_star(&arm.columns);
    if !first_needs && !select.compound.iter().any(arm_needs) {
        return std::borrow::Cow::Borrowed(select);
    }
    let mut out = select.clone();
    if first_needs {
        out.from = Some(one_row_source(select.span));
    }
    for arm in &mut out.compound {
        if arm_needs(arm) {
            arm.from = Some(one_row_source(arm.span));
        }
    }
    std::borrow::Cow::Owned(out)
}

/// `FROM (SELECT 1)`: one row, no column a query can name.
fn one_row_source(span: crate::parser::Span) -> crate::parser::ast::FromClause {
    let one = Expr {
        kind: ExprKind::Literal(crate::parser::ast::Literal::Integer(1)),
        span,
    };
    let row = Select {
        with_clause: None,
        distinct: None,
        columns: vec![ResultColumn::Expr {
            expr: one,
            alias: None,
        }],
        from: None,
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        compound: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        scope: None,
        recursion: None,
        span,
    };
    crate::parser::ast::FromClause {
        first: crate::parser::ast::TableRef {
            kind: crate::parser::ast::TableRefKind::Subquery(Box::new(row)),
            schema: None,
            alias: None,
            span,
        },
        joins: Vec::new(),
    }
}

/// A compound arm's tables when it has a JOIN (#940): its first table's
/// `schema`, then each joined table resolved against `catalog`; `None`
/// for a single-table arm.
fn joined_arm_tables(
    select: &Select,
    schema: &TableSchema,
    catalog: &[TableSchema],
) -> Result<Option<Vec<TableSchema>>, CodegenError> {
    let Some(from) = select.from.as_ref().filter(|from| !from.joins.is_empty()) else {
        return Ok(None);
    };
    let mut tables = vec![schema.clone()];
    for join in &from.joins {
        tables.push(crate::codegen::row::resolve_from_table_schema(
            &join.table,
            catalog,
        )?);
    }
    Ok(Some(tables))
}

/// The FROM clause's table refs, first then joined, in order.
fn arm_table_refs(from: &crate::parser::ast::FromClause) -> Vec<&crate::parser::ast::TableRef> {
    std::iter::once(&from.first)
        .chain(from.joins.iter().map(|j| &j.table))
        .collect()
}

/// An arm's result-column count, over all of its tables when it joins.
fn arm_column_count(
    select: &Select,
    schema: &TableSchema,
    joined: Option<&[TableSchema]>,
) -> Result<usize, CodegenError> {
    match (joined, select.from.as_ref()) {
        (Some(tables), Some(from)) => {
            select_result_column_count_joined(select, tables, &arm_table_refs(from))
        }
        _ => Ok(select_result_column_count(select, schema)),
    }
}

/// [`compile_select_compound`]'s body: emits the compound's rows into
/// `out` (`first` register, column count) instead of `ResultRow`, with
/// its cursors numbered from `cursor_base` and `end_label` the caller's
/// "no more rows" target -- so `INSERT ... SELECT` can drive it (#939).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_select_compound_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    first: &Select,
    first_schema: &TableSchema,
    arm_schemas: &[TableSchema],
    catalog: &[TableSchema],
    cursor_base: i32,
    end_label: Label,
    out: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    if first.compound.len() != arm_schemas.len() {
        return Err(CodegenError::Unsupported {
            reason: "compile_select_compound: arm_schemas must have one entry per compound arm"
                .to_string(),
        });
    }

    // #940: an arm with a JOIN reads all its tables.
    let first_joined = joined_arm_tables(first, first_schema, catalog)?;
    let expected = arm_column_count(first, first_schema, first_joined.as_deref())?;
    // `first.order_by`/`first.limit` apply to the whole compound, not
    // any individual arm (#484) — resolved against a synthetic schema
    // naming the compound's own output columns (the first arm's
    // names/aliases), since only the outermost select-stmt carries a
    // trailing ORDER BY/LIMIT and its terms bind to the compound's
    // result columns, never to any arm's table columns.
    // Each output column compares under the first arm's collation for it,
    // in the dedup of UNION and in ORDER BY.
    let collations = {
        let refs: Vec<_> = first.from.iter().flat_map(arm_table_refs).collect();
        let mut tables = first_joined
            .clone()
            .unwrap_or_else(|| vec![first_schema.clone()]);
        for (arm, arm_schema) in first.compound.iter().zip(arm_schemas) {
            tables.push(arm_schema.clone());
            if let Some(from) = &arm.from {
                for join in &from.joins {
                    tables.push(crate::codegen::row::resolve_from_table_schema(
                        &join.table,
                        catalog,
                    )?);
                }
            }
        }
        let all_refs: Vec<_> = refs
            .into_iter()
            .chain(
                first
                    .compound
                    .iter()
                    .flat_map(|arm| arm.from.iter().flat_map(arm_table_refs)),
            )
            .collect();
        let mut out =
            crate::codegen::row::subquery::subquery_column_meta(first, &all_refs, &tables, catalog)
                .1;
        out.resize(expected, Collation::Binary);
        out
    };
    let output_schema = TableSchema {
        name: String::new(),
        database: 0,
        root_page: 0,
        columns: match (&first_joined, first.from.as_ref()) {
            (Some(tables), Some(from)) => crate::codegen::row::subquery::subquery_output_columns(
                first,
                &arm_table_refs(from),
                tables,
            ),
            _ => output_column_names(first, first_schema),
        },
        without_rowid: false,
        strict: false,
        column_types: vec![String::new(); expected],
        column_collations: collations.clone(),
        is_virtual: false,
        sql: String::new(),
        indexes: Vec::new(),
        partial_indexes: Vec::new(),
        rowid_alias: None,
    };
    // A compound's ORDER BY names its own output columns (#939).
    let order_by_plans = resolve_compound_order_by(first, first_schema, &output_schema)?;
    let needs_sort = !order_by_plans.is_empty();
    let mut arm_selects = Vec::with_capacity(first.compound.len());
    for (arm, arm_schema) in first.compound.iter().zip(arm_schemas) {
        let arm_select = arm_as_select(arm);
        let joined = joined_arm_tables(&arm_select, arm_schema, catalog)?;
        let found = arm_column_count(&arm_select, arm_schema, joined.as_deref())?;
        if found != expected {
            return Err(CodegenError::CompoundColumnMismatch { expected, found });
        }
        arm_selects.push((arm_select, joined));
    }

    // The compound is left-associative, so a UNION deduplicates every arm
    // before it too, while the UNION ALL arms after the last one append
    // their rows as they are. `last_union` is that arm's index, counting
    // `first` as 0.
    let last_union = first
        .compound
        .iter()
        .rposition(|arm| arm.op != CompoundOp::UnionAll)
        .map(|index| index.saturating_add(1));
    let has_union = last_union.is_some();
    // The sorter's rows carry their arm number after the columns.
    let set_operators: Vec<CompoundOp> = first.compound.iter().map(|arm| arm.op).collect();
    let current_arm = std::cell::Cell::new(0_i32);
    // True while arm rows still go to the dedup sorter.
    let deduplicating = std::cell::Cell::new(has_union);
    // One cursor block per arm (`ScanCursors::for_arm`, 4 cursors
    // each) — the shared dedup sorter sits right past the last arm's
    // block so it never collides with any arm's own table/sort/pseudo/
    // distinct cursors. The whole-compound sorter (only opened when
    // `needs_sort`) and its pseudo-cursor (for reading a sorted row
    // back out in pass 2) follow right after.
    let dedup_cursor =
        ScanCursors::after_arms(arm_schemas.len().saturating_add(1)).saturating_add(cursor_base);
    let sort_cursor = dedup_cursor.saturating_add(1);
    let pseudo_cursor = dedup_cursor.saturating_add(2);
    let dedup_pseudo = dedup_cursor.saturating_add(3);

    if has_union {
        let keys = (0..expected)
            .map(|index| SortKeyColumn {
                index,
                descending: false,
                collation: collations.get(index).copied().unwrap_or_default(),
                nulls_first: true,
            })
            .collect();
        em.emit(Instruction::with_p4(
            Opcode::SorterOpen,
            dedup_cursor,
            0,
            0,
            P4::SortKey(keys),
        ));
    }

    let limit_state = match &first.limit {
        Some(_) => compile_limit_setup(
            em,
            reg,
            &Scope::single(&output_schema, pseudo_cursor),
            first,
        )?,
        None => None,
    };
    // Single shared jump target for "the compound is done producing
    // rows" — reached when the sorter's pass 2 runs dry, or when LIMIT
    // exhausts its budget (in either the sorted or the direct-emit
    // path below). Always placed just before `Halt`, so it's harmless
    // to allocate even when neither path ever jumps to it.

    let sorter_open_addr = if needs_sort {
        let sorter_open = Instruction::with_p4(Opcode::SorterOpen, sort_cursor, 0, 0, P4::None);
        Some(em.emit(sorter_open))
    } else {
        None
    };
    let mut sort_keys_patched = false;

    // Where each row of the compound's result goes: the ORDER BY sorter,
    // or straight to `out` under OFFSET/LIMIT.
    let mut emit_row = |em: &mut Emitter,
                        reg: &mut RegAlloc,
                        reg_first: i32,
                        count: i32|
     -> Result<(), CodegenError> {
        if needs_sort {
            // Buffer this row's already-projected tuple into the
            // shared sorter — every ORDER BY term is a bare output
            // column/ordinal (`OrderByTarget::Column`, enforced
            // above), so its sort key is just that column's own
            // position within the tuple, no re-evaluation needed.
            if let (false, Some(addr)) = (sort_keys_patched, sorter_open_addr) {
                // Every `plan.target` is `OrderByTarget::Column` here
                // — `OrderByTarget::Expr` was already rejected above
                // — so `0` is never actually reached.
                let computed_keys = order_by_plans
                    .iter()
                    .map(|plan| {
                        let index = match &plan.target {
                            OrderByTarget::Column(index) => *index,
                            OrderByTarget::Expr(_) => 0,
                        };
                        SortKeyColumn {
                            index,
                            descending: plan.descending,
                            collation: plan.collation,
                            nulls_first: plan.nulls_first,
                        }
                    })
                    .collect();
                em.patch_p4(addr, P4::SortKey(computed_keys));
                sort_keys_patched = true;
            }
            let record_reg = reg.alloc();
            em.emit(Instruction::new(
                Opcode::MakeRecord,
                reg_first,
                count,
                record_reg,
            ));
            em.emit(Instruction::new(
                Opcode::SorterInsert,
                sort_cursor,
                record_reg,
                0,
            ));
        } else if let Some(limit) = &limit_state {
            let row_skip = em.new_label();
            emit_offset_guard(em, limit, row_skip);
            emit_limit_guard(em, limit, end_label);
            out(em, reg, reg_first, count)?;
            em.place(row_skip);
        } else {
            out(em, reg, reg_first, count)?;
        }
        Ok(())
    };

    let mut arm_sink = |em: &mut Emitter, reg: &mut RegAlloc, reg_first: i32, count: i32| {
        if deduplicating.get() {
            let tagged_first = reg.peek();
            for i in 0..count {
                let copy = reg.alloc();
                em.emit(Instruction::new(
                    Opcode::Copy,
                    reg_first.saturating_add(i),
                    copy,
                    0,
                ));
            }
            let tag = reg.alloc();
            em.emit(Instruction::new(Opcode::Integer, current_arm.get(), tag, 0));
            let (reg_first, count) = (tagged_first, count.saturating_add(1));
            let record_reg = reg.alloc();
            em.emit(Instruction::new(
                Opcode::MakeRecord,
                reg_first,
                count,
                record_reg,
            ));
            em.emit(Instruction::new(
                Opcode::SorterInsert,
                dedup_cursor,
                record_reg,
                0,
            ));
            Ok(())
        } else {
            emit_row(em, reg, reg_first, count)
        }
    };

    let mut compile_arm = |em: &mut Emitter,
                           reg: &mut RegAlloc,
                           arm_index: usize,
                           select: &Select,
                           schema: &TableSchema,
                           joined: Option<&[TableSchema]>|
     -> Result<(), CodegenError> {
        current_arm.set(i32::try_from(arm_index).unwrap_or(0));
        // #940: an arm with a JOIN runs the joined scan, which opens its
        // own cursors from a block reserved here (more than an arm's 4).
        if let Some(tables) = joined {
            let base = reg.alloc_cursor();
            for _ in 0..tables.len().saturating_add(1) {
                reg.alloc_cursor();
            }
            let arm_end = em.new_label();
            super::compile_select_joined_scan(
                em,
                reg,
                select,
                tables,
                catalog,
                base,
                arm_end,
                &std::collections::HashMap::new(),
                &mut arm_sink,
            )?;
            em.place(arm_end);
        } else {
            let arm = ScanCursors::for_arm(arm_index);
            let cursors = ScanCursors {
                table: arm.table.saturating_add(cursor_base),
                sort: arm.sort.saturating_add(cursor_base),
                pseudo: arm.pseudo.saturating_add(cursor_base),
                distinct: arm.distinct.saturating_add(cursor_base),
            };
            match select.from.as_ref().map(|from| &from.first.kind) {
                Some(TableRefKind::Subquery(subquery)) => {
                    crate::codegen::row::subquery::materialize_from_subquery(
                        em,
                        reg,
                        subquery,
                        catalog,
                        cursors.table,
                    )?;
                }
                _ => {
                    let root_page = valid_table_root_page(schema)?;
                    em.emit(Instruction::new(
                        Opcode::OpenRead,
                        cursors.table,
                        root_page,
                        schema.database_p3(),
                    ));
                }
            }
            let arm_end = em.new_label();
            compile_select_scan(
                em,
                reg,
                select,
                &Rc::new(schema.clone()),
                cursors,
                arm_end,
                catalog,
                &crate::codegen::row::planner::Stats::default(),
                &mut arm_sink,
            )?;
            em.place(arm_end);
        }
        if last_union == Some(arm_index) {
            deduplicating.set(false);
            emit_set_operations(
                em,
                reg,
                (dedup_cursor, dedup_pseudo),
                &collations,
                set_operators.get(..arm_index).unwrap_or(&[]),
                &mut arm_sink,
            )?;
        }
        Ok(())
    };

    // `first`'s own `order_by`/`limit` belong to the whole compound
    // (already consumed above via `order_by_plans`/`limit_state`), not
    // to arm 0's own scan — strip them the same way `arm_as_select`
    // does for every other arm, or arm 0 would additionally sort/limit
    // itself before ever reaching the compound-level sorter.
    let first_for_scan = Select {
        order_by: Vec::new(),
        limit: None,
        ..first.clone()
    };
    compile_arm(
        em,
        reg,
        0,
        &first_for_scan,
        first_schema,
        first_joined.as_deref(),
    )?;
    for (i, ((arm_select, joined), arm_schema)) in arm_selects.iter().zip(arm_schemas).enumerate() {
        compile_arm(
            em,
            reg,
            i.saturating_add(1),
            arm_select,
            arm_schema,
            joined.as_deref(),
        )?;
    }

    if needs_sort {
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
        if let Some(limit) = &limit_state {
            emit_offset_guard(em, limit, row_skip);
            emit_limit_guard(em, limit, end_label);
        }
        let out_first = reg.peek();
        for i in 0..expected {
            let r = reg.alloc();
            em.emit(Instruction::new(
                Opcode::Column,
                pseudo_cursor,
                i32::try_from(i).unwrap_or(0),
                r,
            ));
        }
        out(em, reg, out_first, i32::try_from(expected).unwrap_or(0))?;

        em.place(row_skip);
        let sorted_next = em.emit(Instruction::new(Opcode::SorterNext, sort_cursor, 0, 0));
        em.patch_p2(sorted_next, sorted_loop);
    }

    Ok(())
}

/// Walks the dedup sorter of a compound, whose rows are the columns followed
/// by the arm number, and emits through a subroutine holding `emit`'s single
/// copy. Each run of equal rows is folded left to right through `operators`
/// (one per arm after the first). The row that stands for a surviving run is
/// the one sqlite3 keeps (#1101): an arm's first, and the left side's except
/// where a `UNION` arm has it too.
fn emit_set_operations<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    (sorter, pseudo): (i32, i32),
    collations: &[Collation],
    operators: &[CompoundOp],
    emit: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let count = i32::try_from(collations.len()).unwrap_or(0);
    let block = |reg: &mut RegAlloc| {
        let first = reg.peek();
        for _ in 0..count {
            reg.alloc();
        }
        first
    };
    let prev = block(reg);
    let current = block(reg);
    let tag = reg.alloc();
    let kept = block(reg);
    // Per arm: whether the run has a row from it, and that row.
    let arms: Vec<(i32, i32)> = (0..=operators.len())
        .map(|_| {
            let seen = reg.alloc();
            (seen, block(reg))
        })
        .collect();
    let present = reg.alloc();
    let row_reg = reg.alloc();
    let return_reg = reg.alloc();
    let body = em.new_label();
    let changed = em.new_label();
    let keep = em.new_label();
    let last = em.new_label();
    let subroutine = em.new_label();
    let done = em.new_label();

    let copy_row = |em: &mut Emitter, from: i32, to: i32| {
        for i in 0..count {
            em.emit(Instruction::new(
                Opcode::Copy,
                from.saturating_add(i),
                to.saturating_add(i),
                0,
            ));
        }
    };
    let read_row = |em: &mut Emitter| {
        em.emit(Instruction::new(Opcode::SorterData, sorter, row_reg, 0));
        em.emit(Instruction::new(Opcode::OpenPseudo, pseudo, row_reg, 0));
        for i in 0..count {
            em.emit(Instruction::new(
                Opcode::Column,
                pseudo,
                i,
                current.saturating_add(i),
            ));
        }
        em.emit(Instruction::new(Opcode::Column, pseudo, count, tag));
    };
    // Files the current row under its arm, counting `tag` down to it.
    let file_row = |em: &mut Emitter| {
        let filed = em.new_label();
        for &(seen, row) in &arms {
            let next_arm = em.new_label();
            let skip = em.emit(Instruction::new(Opcode::IfPos, tag, 0, 1));
            em.patch_p2(skip, next_arm);
            let store = em.new_label();
            let test = em.emit(Instruction::new(Opcode::IfNot, seen, 0, 0));
            em.patch_p2(test, store);
            let goto = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
            em.patch_p2(goto, filed);
            em.place(store);
            em.emit(Instruction::new(Opcode::Integer, 1, seen, 0));
            copy_row(em, current, row);
            let goto = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
            em.patch_p2(goto, filed);
            em.place(next_arm);
        }
        em.place(filed);
        copy_row(em, current, prev);
    };

    for &(seen, _) in &arms {
        em.emit(Instruction::new(Opcode::Integer, 0, seen, 0));
    }
    let sort = em.emit(Instruction::new(Opcode::SorterSort, sorter, 0, 0));
    em.patch_p2(sort, done);
    read_row(em);
    file_row(em);
    let first_next = em.emit(Instruction::new(Opcode::SorterNext, sorter, 0, 0));
    em.patch_p2(first_next, body);
    let only = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(only, last);

    em.place(body);
    read_row(em);
    em.emit(Instruction::with_p4(
        Opcode::Compare,
        prev,
        current,
        count,
        P4::SeekKey(collations.to_vec()),
    ));
    let jump = em.emit(Instruction::new(Opcode::Jump, 0, 0, 0));
    em.patch_p1(jump, changed);
    em.patch_p2(jump, keep);
    em.patch_p3(jump, changed);
    em.place(changed);
    let gosub = em.emit(Instruction::new(Opcode::Gosub, return_reg, 0, 0));
    em.patch_p2(gosub, subroutine);
    em.place(keep);
    file_row(em);
    let next = em.emit(Instruction::new(Opcode::SorterNext, sorter, 0, 0));
    em.patch_p2(next, body);

    em.place(last);
    let gosub = em.emit(Instruction::new(Opcode::Gosub, return_reg, 0, 0));
    em.patch_p2(gosub, subroutine);
    let skip = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
    em.patch_p2(skip, done);

    em.place(subroutine);
    let mut remaining = arms.iter();
    if let Some(&(seen, row)) = remaining.next() {
        em.emit(Instruction::new(Opcode::Copy, seen, present, 0));
        copy_row(em, row, kept);
    }
    for (&(seen, row), &operator) in remaining.zip(operators) {
        let absent = em.new_label();
        let applied = em.new_label();
        let test = em.emit(Instruction::new(Opcode::IfNot, seen, 0, 0));
        em.patch_p2(test, absent);
        match operator {
            CompoundOp::Union | CompoundOp::UnionAll => {
                em.emit(Instruction::new(Opcode::Integer, 1, present, 0));
                copy_row(em, row, kept);
            }
            CompoundOp::Except => {
                em.emit(Instruction::new(Opcode::Integer, 0, present, 0));
            }
            CompoundOp::Intersect => {}
        }
        let goto = em.emit(Instruction::new(Opcode::Goto, 0, 0, 0));
        em.patch_p2(goto, applied);
        em.place(absent);
        if operator == CompoundOp::Intersect {
            em.emit(Instruction::new(Opcode::Integer, 0, present, 0));
        }
        em.place(applied);
    }
    let dropped = em.new_label();
    let test = em.emit(Instruction::new(Opcode::IfNot, present, 0, 0));
    em.patch_p2(test, dropped);
    emit(em, reg, kept, count)?;
    em.place(dropped);
    for &(seen, _) in &arms {
        em.emit(Instruction::new(Opcode::Integer, 0, seen, 0));
    }
    em.emit(Instruction::new(Opcode::Return, return_reg, 0, 0));
    em.place(done);
    Ok(())
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::{compile_select_with_catalog, TableSchema};
    use crate::parser::ast::Select;
    use crate::parser::row::{parse_select, ParseOutcome};
    use crate::vm::row::{Opcode, Program};

    fn has(program: &Program, opcode: Opcode) -> bool {
        program.instructions.iter().any(|i| i.opcode == opcode)
    }

    fn parsed(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(s) => *s,
            other => panic!("{sql}: {other:?}"),
        }
    }

    // codegen_row_select_entry_with_one_row_sources_1c7260db (#940):
    // `!first_needs && !select.compound.iter().any(arm_needs)`.
    #[test]
    fn mcdc__codegen_row_select_entry_with_one_row_sources_1c7260db__v1_bare_select_is_unchanged() {
        let select = parsed("SELECT 1");
        assert!(matches!(
            super::with_one_row_sources(&select),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn mcdc__codegen_row_select_entry_with_one_row_sources_1c7260db__v2_where_gets_a_one_row_source(
    ) {
        let out = super::with_one_row_sources(&parsed("SELECT 1 WHERE 1")).into_owned();
        assert!(out.from.is_some());
    }

    #[test]
    fn mcdc__codegen_row_select_entry_with_one_row_sources_1c7260db__v3_a_from_less_arm_gets_one() {
        let out = super::with_one_row_sources(&parsed("SELECT k FROM a UNION ALL SELECT 'lit'"))
            .into_owned();
        assert!(out.compound.iter().all(|arm| arm.from.is_some()));
        // `*` without FROM stays as it is: sqlite3 refuses it.
        assert!(super::with_one_row_sources(&parsed("SELECT * WHERE 1"))
            .from
            .is_none());
    }

    // ---------------------------------------------------------------------
    // check_having (#650): `having.is_some() && group_by.is_empty() &&
    // !columns_have_aggregate(columns)`.
    // ---------------------------------------------------------------------

    fn having_message(sql: &str) -> Option<String> {
        super::check_having_clauses(&parsed(sql))
            .err()
            .map(|e| e.to_string())
    }

    const HAVING_REFUSED: &str = "HAVING clause on a non-aggregate query";

    #[test]
    fn mcdc__codegen_row_select_entry_check_having_6bb9dd67__v1_having_without_group_by_or_aggregate_is_refused(
    ) {
        for sql in [
            "SELECT a FROM t HAVING a > 1",
            "SELECT 1 HAVING 1",
            // An aggregate only in the HAVING does not make it one.
            "SELECT a FROM t HAVING count(*) > 0",
            // Nor does one in a subquery, or a window function.
            "SELECT (SELECT count(*) FROM u) FROM t HAVING 1",
        ] {
            assert_eq!(
                having_message(sql).as_deref(),
                Some(HAVING_REFUSED),
                "{sql}"
            );
        }
    }

    #[test]
    fn mcdc__codegen_row_select_entry_check_having_6bb9dd67__v2_no_having_is_fine() {
        assert_eq!(having_message("SELECT a FROM t"), None);
    }

    #[test]
    fn mcdc__codegen_row_select_entry_check_having_6bb9dd67__v3_group_by_allows_having() {
        assert_eq!(
            having_message("SELECT a FROM t GROUP BY a HAVING a > 1"),
            None
        );
    }

    #[test]
    fn mcdc__codegen_row_select_entry_check_having_6bb9dd67__v4_an_aggregate_column_allows_having()
    {
        for sql in [
            "SELECT count(*) FROM t HAVING 1",
            "SELECT a, max(b) FROM t HAVING 1",
        ] {
            assert_eq!(having_message(sql), None, "{sql}");
        }
    }

    // check_from_having (#650): `let TableRefKind::Subquery(inner) = ..`.
    #[test]
    fn mcdc__codegen_row_select_entry_check_from_having_149e8fd0__v1_a_from_subquery_is_checked() {
        for sql in [
            "SELECT * FROM (SELECT a FROM t HAVING a) AS s",
            "SELECT * FROM t JOIN (SELECT b FROM u HAVING 1) AS s ON 1",
            "SELECT * FROM (SELECT * FROM (VALUES (1)) HAVING 1)",
        ] {
            assert_eq!(
                having_message(sql).as_deref(),
                Some(HAVING_REFUSED),
                "{sql}"
            );
        }
    }

    #[test]
    fn mcdc__codegen_row_select_entry_check_from_having_149e8fd0__v2_a_table_is_not() {
        assert_eq!(having_message("SELECT * FROM t JOIN u ON 1"), None);
        assert_eq!(having_message("SELECT * FROM (SELECT a FROM t) AS s"), None);
    }

    // ---------------------------------------------------------------------
    // entry_142 -- `compile_select_no_from`'s clause guard: any of WHERE /
    // GROUP BY / HAVING / ORDER BY / LIMIT / DISTINCT / compound rejects a
    // FROM-less SELECT. Each clause is grafted onto `SELECT 1` from a parsed
    // donor so the parser's own FROM-less grammar isn't what's under test.
    // ---------------------------------------------------------------------
    const NO_FROM_REJECTION: &str = "a FROM-less SELECT only supports a bare expression list";

    fn from_less(sql_with_from: &str) -> Select {
        let mut select = parsed(sql_with_from);
        select.from = None;
        select
    }

    fn compile_no_from(select: &Select) -> Result<Program, String> {
        compile_select_with_catalog(select, &TableSchema::default(), &[])
            .map_err(|e| format!("{e:?}"))
    }

    #[test]
    fn mcdc__codegen_row_select_entry_compile_select_no_from_b912fd96__v1_bare_expression_list_compiles_to_one_row(
    ) {
        let p = compile_no_from(&parsed("SELECT 1 + 1")).unwrap();
        assert!(
            has(&p, Opcode::ResultRow) && !has(&p, Opcode::OpenRead),
            "{p:?}"
        );
    }

    #[test]
    fn mcdc__codegen_row_select_entry_compile_select_no_from_b912fd96__v2_where_is_rejected() {
        let e = compile_no_from(&from_less("SELECT 1 FROM t WHERE 1 = 1")).unwrap_err();
        assert!(e.contains(NO_FROM_REJECTION), "{e}");
    }

    #[test]
    fn mcdc__codegen_row_select_entry_compile_select_no_from_b912fd96__v3_group_by_is_rejected() {
        let e = compile_no_from(&from_less("SELECT 1 FROM t GROUP BY 1")).unwrap_err();
        assert!(e.contains(NO_FROM_REJECTION), "{e}");
    }

    #[test]
    fn mcdc__codegen_row_select_entry_compile_select_no_from_b912fd96__v4_having_is_rejected() {
        let mut select = parsed("SELECT 1");
        select.having = parsed("SELECT 1 FROM t GROUP BY 1 HAVING 1 = 1").having;
        let e = compile_no_from(&select).unwrap_err();
        assert!(e.contains(NO_FROM_REJECTION), "{e}");
    }

    #[test]
    fn mcdc__codegen_row_select_entry_compile_select_no_from_b912fd96__v5_order_by_is_rejected() {
        let e = compile_no_from(&from_less("SELECT 1 FROM t ORDER BY 1")).unwrap_err();
        assert!(e.contains(NO_FROM_REJECTION), "{e}");
    }

    #[test]
    fn mcdc__codegen_row_select_entry_compile_select_no_from_b912fd96__v6_limit_is_rejected() {
        let e = compile_no_from(&from_less("SELECT 1 FROM t LIMIT 1")).unwrap_err();
        assert!(e.contains(NO_FROM_REJECTION), "{e}");
    }

    #[test]
    fn mcdc__codegen_row_select_entry_compile_select_no_from_b912fd96__v7_distinct_is_rejected() {
        let e = compile_no_from(&parsed("SELECT DISTINCT 1")).unwrap_err();
        assert!(e.contains(NO_FROM_REJECTION), "{e}");
    }

    #[test]
    fn mcdc__codegen_row_select_entry_compile_select_no_from_b912fd96__v8_compound_is_rejected() {
        let mut select = parsed("SELECT 1");
        select.compound = from_less("SELECT 1 FROM t UNION ALL SELECT 2 FROM t").compound;
        let e = compile_no_from(&select).unwrap_err();
        assert!(e.contains(NO_FROM_REJECTION), "{e}");
    }
}
