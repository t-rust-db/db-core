// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `FROM`-subquery schema resolution and materialization — see
//! `super`'s module doc.

use crate::codegen::row::expr::compile_cond;
use crate::codegen::row::index_maintenance::valid_table_root_page;
use crate::codegen::row::select::{
    compile_constant_row, compile_select_compound_scan, compile_select_joined_scan,
    compile_select_scan, with_one_row_sources, CodegenError, ScanCursors,
};
use crate::codegen::row::TableSchema;
use crate::codegen::row::{CondTargets, Emitter, RegAlloc, Target};
use crate::parser::ast::{
    BinaryOp, CompoundOp, Expr, ExprKind, Literal, Recursion, ResultColumn, Select, TableRef,
    TableRefKind, UnaryOp,
};
use crate::value::Collation;
use crate::vm::row::{affinity_of, Affinity, Instruction, Opcode, P4};

/// Resolves a subquery's own single-table `FROM` against `catalog`,
/// rejecting anything this MVP pass doesn't materialize: no `FROM` at
/// all is only valid when the subquery has no column references (e.g.
/// `SELECT (SELECT 1)`), and a `JOIN`ed `FROM` isn't supported.
pub(crate) fn resolve_subquery_schema(
    subselect: &Select,
    catalog: &[TableSchema],
) -> Result<Option<TableSchema>, CodegenError> {
    let Some(from) = &subselect.from else {
        return Ok(None);
    };
    if !from.joins.is_empty() {
        return Err(CodegenError::Unsupported {
            reason: "a subquery whose own FROM clause has a JOIN is not yet supported".to_string(),
        });
    }
    // #940: a FROM-subquery (a CTE or view after expansion) reads as its
    // synthetic schema, as in a FROM clause.
    if matches!(from.first.kind, TableRefKind::Subquery(_)) {
        return resolve_from_table_schema(&from.first, catalog).map(Some);
    }
    let Some(name) = from.first.name() else {
        return Err(CodegenError::Unsupported {
            reason: "a subquery-expression's own FROM must be a table or a subquery".to_string(),
        });
    };
    let mut schema = catalog
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(name))
        .cloned()
        .ok_or_else(|| CodegenError::Unsupported {
            reason: format!(
                "subquery references table {name:?}, which isn't visible to this compiler's \
                 catalog"
            ),
        })?;
    // #604: an aliased table is known by its alias alone, as in the
    // single-table scan (`compile_select_scan`).
    if let Some(alias) = &from.first.alias {
        schema.name = alias.clone();
    }
    Ok(Some(schema))
}

/// Opens a subquery expression's own FROM source into `cursor` (#940): a
/// table by its root page, or a FROM-subquery (a CTE or view after
/// expansion) materialized. That code may run per row, or not at all, so
/// nothing it materializes goes into the CTE cache.
pub(crate) fn open_subquery_source(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    subselect: &Select,
    schema: &TableSchema,
    catalog: &[TableSchema],
    cursor: i32,
) -> Result<(), CodegenError> {
    if let Some(TableRefKind::Subquery(inner)) = subselect.from.as_ref().map(|f| &f.first.kind) {
        reg.enter_expression_source();
        let materialized = materialize_from_subquery(em, reg, inner, catalog, cursor);
        reg.leave_expression_source();
        return materialized.map(|_| ());
    }
    let root_page = valid_table_root_page(schema)?;
    em.emit(Instruction::new(
        Opcode::OpenRead,
        cursor,
        root_page,
        schema.database_p3(),
    ));
    Ok(())
}

/// The column names a `FROM`-subquery's own `SELECT` list exposes to the
/// enclosing query (#257) — used to build the synthetic [`TableSchema`]
/// a materialized subquery-in-FROM is bound into `Scope` as.
/// `table_refs`/`schemas` are the subquery's own resolved `FROM` tables,
/// same order, for `*`/`table.*` expansion; an unaliased computed
/// expression falls back to a positional `columnN` name (`N` 1-based),
/// same convention SQLite itself uses for an anonymous result column.
pub(crate) fn subquery_output_columns(
    subquery: &Select,
    table_refs: &[&TableRef],
    schemas: &[TableSchema],
) -> Vec<String> {
    let mut out = Vec::new();
    for (i, col) in subquery.columns.iter().enumerate() {
        match col {
            ResultColumn::Star => {
                for schema in schemas {
                    out.extend(schema.columns.iter().cloned());
                }
            }
            ResultColumn::TableStar { table } => {
                if let Some(schema) = table_refs
                    .iter()
                    .position(|t| t.alias.as_deref().or(t.name()).unwrap_or("") == table)
                    .and_then(|idx| schemas.get(idx))
                {
                    out.extend(schema.columns.iter().cloned());
                }
            }
            ResultColumn::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| match &expr.kind {
                    ExprKind::Column { name, .. } => name.clone(),
                    _ => format!("column{}", i.saturating_add(1)),
                });
                out.push(name);
            }
        }
    }
    out
}

/// The declared type and collation each of `subquery`'s output columns
/// takes from what it selects, in [`subquery_output_columns`]'s order: a
/// column's own, a `CAST`'s type, a `COLLATE`'s name. In a compound, a
/// column takes the type and the collation of the first arm that has one,
/// and loses the type when another arm may hold what that type would
/// convert (#1125, sqlite3's `sqlite3SubqueryColumnTypes`): a number
/// under TEXT, or text under a numeric type. `table_refs` / `schemas` are
/// the first arm's; `catalog` resolves the later arms' tables.
pub(crate) fn subquery_column_meta(
    subquery: &Select,
    table_refs: &[&TableRef],
    schemas: &[TableSchema],
    catalog: &[TableSchema],
) -> (Vec<String>, Vec<Collation>) {
    let first = core_meta(&subquery.columns, table_refs, schemas);
    let arms: Vec<Vec<ColumnMeta>> = subquery
        .compound
        .iter()
        .map(|arm| {
            let arm_refs: Vec<&TableRef> = arm
                .from
                .iter()
                .flat_map(|f| std::iter::once(&f.first).chain(f.joins.iter().map(|j| &j.table)))
                .collect();
            // A table that does not resolve keeps its place, so a
            // qualified name still finds its own schema.
            let arm_schemas: Vec<TableSchema> = arm_refs
                .iter()
                .map(|r| {
                    resolve_from_table_schema(r, catalog).unwrap_or_else(|_| no_columns_schema())
                })
                .collect();
            core_meta(&arm.columns, &arm_refs, &arm_schemas)
        })
        .collect();
    (0..first.len())
        .map(|i| {
            let column: Vec<&ColumnMeta> = std::iter::once(&first)
                .chain(&arms)
                .filter_map(|arm| arm.get(i))
                .collect();
            let collation = column.iter().find_map(|c| c.collation);
            (
                compound_type(&column),
                collation.unwrap_or(Collation::Binary),
            )
        })
        .unzip()
}

/// The collation of each output column of one arm, over its own tables.
pub(super) fn core_collations(
    columns: &[ResultColumn],
    table_refs: &[&TableRef],
    schemas: &[TableSchema],
) -> Vec<Collation> {
    core_meta(columns, table_refs, schemas)
        .into_iter()
        .map(|c| c.collation.unwrap_or(Collation::Binary))
        .collect()
}

/// What one arm says about one output column.
#[derive(Default)]
struct ColumnMeta {
    /// The type of a column or a `CAST`; `None` for any other expression.
    declared: Option<String>,
    collation: Option<Collation>,
    /// The storage classes the value may have, as sqlite3's
    /// `sqlite3ExprDataType`: [`NUMBER`], [`TEXT`], [`BLOB`].
    holds: u8,
}

const NUMBER: u8 = 0x01;
const TEXT: u8 = 0x02;
const BLOB: u8 = 0x04;

/// The declared type a column of every arm in `column` has; see
/// [`subquery_column_meta`].
fn compound_type(column: &[&ColumnMeta]) -> String {
    let Some((typed, declared)) = column
        .iter()
        .enumerate()
        .find_map(|(i, c)| Some((i, c.declared.as_ref()?)))
    else {
        return String::new();
    };
    let others = column
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != typed)
        .fold(0, |acc, (_, c)| acc | c.holds);
    let affinity = affinity_of(declared);
    let mixed = (affinity == Affinity::Text && others & NUMBER != 0)
        || (affinity.is_numeric() && others & TEXT != 0);
    if mixed {
        String::new()
    } else {
        declared.clone()
    }
}

/// The storage classes a column or `CAST` of `declared` type may hold.
fn holds_of(declared: &str) -> u8 {
    match affinity_of(declared) {
        Affinity::Text => TEXT | BLOB,
        Affinity::Blob => NUMBER | TEXT | BLOB,
        Affinity::Numeric | Affinity::Integer | Affinity::Real => NUMBER | BLOB,
    }
}

fn no_columns_schema() -> TableSchema {
    TableSchema {
        name: String::new(),
        database: 0,
        root_page: 0,
        columns: Vec::new(),
        without_rowid: false,
        strict: false,
        column_types: Vec::new(),
        column_collations: Vec::new(),
        is_virtual: false,
        sql: String::new(),
        indexes: Vec::new(),
        partial_indexes: Vec::new(),
        rowid_alias: None,
    }
}

fn core_meta(
    columns: &[ResultColumn],
    table_refs: &[&TableRef],
    schemas: &[TableSchema],
) -> Vec<ColumnMeta> {
    let named = |t: &TableRef, name: &str| {
        t.alias
            .as_deref()
            .or(t.name())
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    };
    let column = |schema: &TableSchema, i: usize| {
        let declared = schema.column_types.get(i).cloned().unwrap_or_default();
        ColumnMeta {
            holds: holds_of(&declared),
            declared: Some(declared),
            collation: Some(schema.column_collations.get(i).copied().unwrap_or_default()),
        }
    };
    let all = |schema: &TableSchema| {
        (0..schema.columns.len())
            .map(|i| column(schema, i))
            .collect::<Vec<_>>()
    };
    let mut out = Vec::new();
    for col in columns {
        match col {
            ResultColumn::Star => out.extend(schemas.iter().flat_map(all)),
            ResultColumn::TableStar { table } => out.extend(
                table_refs
                    .iter()
                    .zip(schemas)
                    .find(|(t, _)| named(t, table))
                    .into_iter()
                    .flat_map(|(_, s)| all(s)),
            ),
            ResultColumn::Expr { expr, .. } => {
                out.push(expr_meta(expr, table_refs, schemas, &named, &column));
            }
        }
    }
    out
}

fn expr_meta(
    expr: &Expr,
    table_refs: &[&TableRef],
    schemas: &[TableSchema],
    named: &impl Fn(&TableRef, &str) -> bool,
    column: &impl Fn(&TableSchema, usize) -> ColumnMeta,
) -> ColumnMeta {
    let of = |inner: &Expr| expr_meta(inner, table_refs, schemas, named, column);
    let untyped = |holds| ColumnMeta {
        holds,
        ..ColumnMeta::default()
    };
    match &expr.kind {
        ExprKind::Column { table, name, .. } => schemas
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                table
                    .as_deref()
                    .is_none_or(|q| table_refs.get(*i).is_some_and(|t| named(t, q)))
            })
            .find_map(|(_, s)| {
                let i = s
                    .columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(name))?;
                Some(column(s, i))
            })
            .unwrap_or_default(),
        ExprKind::Paren(inner) => of(inner),
        ExprKind::Collate {
            expr: inner,
            collation,
        } => ColumnMeta {
            collation: Collation::from_name(collation),
            ..of(inner)
        },
        ExprKind::Cast {
            expr: inner,
            type_name,
        } => ColumnMeta {
            holds: holds_of(type_name),
            declared: Some(type_name.clone()),
            collation: of(inner).collation,
        },
        ExprKind::Unary {
            op: UnaryOp::Plus,
            expr: inner,
        } => ColumnMeta {
            declared: None,
            ..of(inner)
        },
        ExprKind::Literal(Literal::Null) => untyped(0),
        ExprKind::Literal(Literal::Str(_)) => untyped(TEXT),
        ExprKind::Literal(Literal::Blob(_)) => untyped(BLOB),
        ExprKind::Binary {
            op: BinaryOp::Concat,
            ..
        } => untyped(TEXT | BLOB),
        ExprKind::Param(_) | ExprKind::FunctionCall { .. } => untyped(NUMBER | TEXT | BLOB),
        ExprKind::Case { whens, else_, .. } => untyped(
            whens
                .iter()
                .map(|(_, then)| then)
                .chain(else_.as_deref())
                .fold(0, |acc, e| acc | of(e).holds),
        ),
        _ => untyped(NUMBER),
    }
}

/// A `FROM`-subquery's own `FROM` table(s) (#257) — the first table plus
/// every join's table, same order. Split from [`resolve_subquery_schemas`]
/// (rather than returning both together) because a function borrowing
/// from two different reference parameters (`subquery` here, `catalog`
/// there) can't have its output lifetime elided, and this codebase's
/// `make check-mvl-limit` gate forbids writing an explicit lifetime to spell
/// it out.
/// A FROM-less subquery (#611) has none.
pub(super) fn subquery_own_table_refs(subquery: &Select) -> Result<Vec<&TableRef>, CodegenError> {
    let Some(from) = &subquery.from else {
        return Ok(Vec::new());
    };
    Ok(std::iter::once(&from.first)
        .chain(from.joins.iter().map(|j| &j.table))
        .collect())
}

/// Resolves each of `table_refs` against `catalog` — one schema per
/// table, same order. Delegates to [`resolve_from_table_schema`], which
/// itself recurses for a nested `TableRefKind::Subquery` (e.g. a CTE
/// whose own body's `FROM` names another CTE, #376), so nesting to
/// arbitrary depth just falls out rather than needing its own handling
/// here.
fn resolve_subquery_schemas(
    table_refs: &[&TableRef],
    catalog: &[TableSchema],
) -> Result<Vec<TableSchema>, CodegenError> {
    table_refs
        .iter()
        .map(|table_ref| resolve_from_table_schema(table_ref, catalog))
        .collect()
}

/// Builds the synthetic [`TableSchema`] (#257) a materialized
/// subquery-in-FROM is bound into `Scope` as — `name` left empty, since
/// only the caller (which has the `TableRef`) knows the subquery's
/// mandatory alias.
fn subquery_result_schema(
    subquery: &Select,
    table_refs: &[&TableRef],
    schemas: &[TableSchema],
    catalog: &[TableSchema],
) -> TableSchema {
    let columns = subquery_output_columns(subquery, table_refs, schemas);
    let (mut column_types, mut column_collations) =
        subquery_column_meta(subquery, table_refs, schemas, catalog);
    column_types.resize(columns.len(), String::new());
    column_collations.resize(columns.len(), Collation::Binary);
    TableSchema {
        name: String::new(),
        database: 0,
        root_page: 0,
        columns: columns.clone(),
        without_rowid: false,
        strict: false,
        column_types,
        column_collations,
        is_virtual: false,
        sql: String::new(),
        indexes: Vec::new(),
        partial_indexes: Vec::new(),
        rowid_alias: None,
    }
}

/// The name an unaliased FROM subquery is bound under (#606).
pub(crate) const UNALIASED_SUBQUERY: &str = "(subquery)";

/// Resolves `table_ref` to the [`TableSchema`] the rest of codegen
/// should treat it as: a real catalog lookup by name, or (#257) the
/// synthetic schema describing a `FROM`-subquery's own projected
/// columns (its `name` is `table_ref`'s alias, or [`UNALIASED_SUBQUERY`]
/// without one, #606). Used by callers (the `sqlite-rs`
/// CLI, `INSERT ... SELECT`) that need a `TableSchema` up front, before
/// the codegen pass that actually emits the materialization
/// (`compile_select_with_catalog`/`compile_select_joined` call
/// [`materialize_from_subquery`] themselves once compiling).
pub fn resolve_from_table_schema(
    table_ref: &TableRef,
    catalog: &[TableSchema],
) -> Result<TableSchema, CodegenError> {
    match &table_ref.kind {
        crate::parser::ast::TableRefKind::Name(name) => catalog
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
            .cloned()
            .ok_or_else(|| CodegenError::Unsupported {
                reason: format!("no such table: {name}"),
            }),
        crate::parser::ast::TableRefKind::Unnest { .. } => Err(CodegenError::Unsupported {
            reason: "UNNEST is only available in the column dialect".into(),
        }),
        crate::parser::ast::TableRefKind::Subquery(subquery) => {
            let table_refs = subquery_own_table_refs(subquery)?;
            let schemas = resolve_subquery_schemas(&table_refs, catalog)?;
            let mut schema = subquery_result_schema(subquery, &table_refs, &schemas, catalog);
            // An unaliased subquery (#606) gets a name no identifier can
            // match, as sqlite3's `(subquery-N)`: its columns resolve only
            // unqualified.
            schema.name = table_ref
                .alias
                .clone()
                .unwrap_or_else(|| UNALIASED_SUBQUERY.to_string());
            Ok(schema)
        }
    }
}

/// Materializes a `FROM`-subquery (#257) into an in-memory ephemeral
/// table opened on `dest_cursor`, so the enclosing query can then scan
/// it exactly like a real table cursor (`Rewind`/`Next`/`Column`/
/// `Rowid`). Drives the subquery's own scan through
/// [`compile_select_scan`] (single-table) or [`compile_select_joined_scan`]
/// (its own `FROM` has a JOIN — criterion 3), substituting a row sink
/// that `MakeRecord`s each projected row and `Insert`s it into
/// `dest_cursor` with a freshly `Sequence`d rowid, in place of
/// `ResultRow` — the same substitution #208's `INSERT ... SELECT`
/// codegen uses. Returns the synthetic [`TableSchema`] (`name` left
/// empty — the caller fills in the subquery's alias) describing the
/// materialized table's columns, for the caller to bind into `Scope`.
/// A subquery nested inside another subquery's `FROM` is not yet
/// supported (this pass materializes one level).
///
/// #425: if an earlier call in this same statement's compile already
/// materialized a *structurally identical* `subquery` (checked via
/// `Select`'s derived `PartialEq` — this is how `expand_with_clause`
/// rewrites a CTE referenced N times: N independent `TableRefKind::
/// Subquery` AST clones, one per `FROM`/`JOIN` site, preserving
/// self-join correctness, but every clone is byte-for-byte the same
/// query), this call reuses that materialization (`OpenDup`) instead
/// of paying to re-run and re-populate the identical query again. Safe
/// for any subquery-in-FROM, not just CTEs, given what this crate can
/// express today: no correlated variables reach this materialization
/// path (see the module doc), and no volatile/non-deterministic
/// expression exists yet either (`random()` and
/// `CURRENT_TIME`/`CURRENT_DATE`/`CURRENT_TIMESTAMP` are all still
/// `unsupported(..)` in the parser — checked as of #425/#421's V7.2
/// review), so two textually-identical subqueries are currently
/// guaranteed to produce the same rows.
///
/// **This stops being true the day a volatile function is added.**
/// `SELECT * FROM (SELECT random() r FROM t) a JOIN (SELECT random() r
/// FROM t) b` — two independent, unrelated derived tables that happen
/// to be textually identical — would then incorrectly share one
/// evaluation instead of drawing independently, unlike real `sqlite3`.
/// Whichever ticket adds the first such function must revisit this
/// cache: either exclude a `Select` containing one from
/// `RegAlloc::cached_cte`/`cache_cte`, or narrow the cache key from raw
/// structural equality to genuine CTE identity (tracked back to
/// `expand_with_clause`'s substitution) so it never activates for two
/// merely-coincidental derived tables in the first place.
pub(crate) fn materialize_from_subquery(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    subquery: &Select,
    catalog: &[TableSchema],
    dest_cursor: i32,
) -> Result<TableSchema, CodegenError> {
    if let Some((source_cursor, schema)) = reg.cached_cte(subquery) {
        em.emit(Instruction::new(
            Opcode::OpenDup,
            dest_cursor,
            source_cursor,
            0,
        ));
        return Ok(schema);
    }

    // #1077: a recursive CTE's body runs as a loop over a queue.
    if let Some(Recursion::Body { setup }) = subquery.recursion {
        return super::recursive::materialize_recursive(
            em,
            reg,
            subquery,
            setup,
            catalog,
            dest_cursor,
        );
    }
    // Bare FROM-less rows keep sqlite3's `SCAN CONSTANT ROW` shape (#611).
    if subquery.from.is_none() && is_constant_rows(subquery) {
        return materialize_constant_rows(em, reg, subquery, catalog, dest_cursor);
    }
    // #940 (#382's fast-follow): a compound (`UNION`/`UNION ALL`) body
    // runs every arm, as `compile_select_compound` does at the top level.
    if !subquery.compound.is_empty() {
        return materialize_compound(em, reg, subquery, catalog, dest_cursor);
    }
    // #940: any other FROM-less body reads one row (`FROM (SELECT 1)`).
    // The cache stays keyed by the body as written.
    let original = subquery;
    let normalized = with_one_row_sources(subquery);
    let subquery: &Select = &normalized;
    let Some(from) = &subquery.from else {
        return Err(CodegenError::Unsupported {
            reason: "no tables specified".to_string(),
        });
    };

    let table_refs = subquery_own_table_refs(subquery)?;
    let schemas = resolve_subquery_schemas(&table_refs, catalog)?;
    let synthetic_schema = subquery_result_schema(subquery, &table_refs, &schemas, catalog);

    em.emit(Instruction {
        opcode: Opcode::OpenEphemeral,
        p1: dest_cursor,
        p2: 0,
        p3: 0,
        p4: P4::None,
        p5: 1,
        comment: None,
    });

    let windowed = crate::codegen::row::select::window::select_has_window(subquery);
    let coroutine = super::recursive::reads_recursive(subquery)
        .then(|| super::recursive::begin_coroutine(em, reg, dest_cursor));
    // What the coroutine materializes is not there until it has run.
    let mark = reg.cte_mark();
    let end_label = em.new_label();
    let mut sink = |em: &mut Emitter, reg: &mut RegAlloc, first: i32, count: i32| {
        let rowid_reg = reg.alloc();
        em.emit(Instruction::new(
            Opcode::Sequence,
            dest_cursor,
            rowid_reg,
            0,
        ));
        let record_reg = reg.alloc();
        em.emit(Instruction::new(
            Opcode::MakeRecord,
            first,
            count,
            record_reg,
        ));
        em.emit(Instruction::new(
            Opcode::Insert,
            dest_cursor,
            rowid_reg,
            record_reg,
        ));
        if let Some((coroutine, _)) = coroutine {
            em.emit(Instruction::new(Opcode::Yield, coroutine, 0, 0));
        }
        Ok(())
    };

    if windowed {
        crate::codegen::row::select::window::compile_windowed_scan(
            em, reg, subquery, &schemas, catalog, end_label, &mut sink,
        )?;
    } else if from.joins.is_empty() {
        let schema = schemas.first().ok_or_else(|| CodegenError::Unsupported {
            reason: "materialized subquery FROM has no schema".to_string(),
        })?;
        let cursors = ScanCursors {
            table: reg.alloc_cursor(),
            sort: reg.alloc_cursor(),
            pseudo: reg.alloc_cursor(),
            distinct: reg.alloc_cursor(),
        };
        match &from.first.kind {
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
            TableRefKind::Subquery(inner) => {
                // A subquery-in-FROM nested inside this one (#376: a CTE
                // whose own body's FROM names another CTE) — materialize
                // it into the same cursor this level would otherwise
                // `OpenRead` a real table into.
                materialize_from_subquery(em, reg, inner, catalog, cursors.table)?;
            }
        }
        compile_select_scan(
            em,
            reg,
            subquery,
            &std::rc::Rc::new(schema.clone()),
            cursors,
            end_label,
            catalog,
            &crate::codegen::row::planner::Stats::default(),
            &mut sink,
        )?;
    } else {
        let cursor_base = reg.alloc_cursor();
        // Reserve `table_count + 2` contiguous cursor numbers (one per
        // joined table, plus the sort/pseudo or distinct cursor
        // `compile_select_joined_scan` may itself derive by offsetting
        // from `cursor_base`) so a later `reg.alloc_cursor()` call (e.g.
        // for a correlated subquery expression inside this subquery)
        // can't collide with a number that function computes by
        // arithmetic rather than by calling `alloc_cursor` itself.
        for _ in 0..schemas.len().saturating_add(1) {
            reg.alloc_cursor();
        }
        compile_select_joined_scan(
            em,
            reg,
            subquery,
            &schemas,
            catalog,
            cursor_base,
            end_label,
            &std::collections::HashMap::new(),
            &mut sink,
        )?;
    }
    em.place(end_label);
    if let Some((coroutine, after)) = coroutine {
        reg.forget_ctes(mark);
        super::recursive::end_coroutine(em, coroutine, after);
    }

    reg.cache_cte(original, dest_cursor, synthetic_schema.clone());

    Ok(synthetic_schema)
}

/// A compound body (#940): its arms (a FROM-less one reading one row, as
/// in sqlite3) run through [`compile_select_compound_scan`] into
/// `dest_cursor`, UNION's dedup and the compound's ORDER BY/LIMIT
/// included; the columns are the first arm's.
fn materialize_compound(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    subquery: &Select,
    catalog: &[TableSchema],
    dest_cursor: i32,
) -> Result<TableSchema, CodegenError> {
    let select = with_one_row_sources(subquery);
    let no_tables = || CodegenError::Unsupported {
        reason: "no tables specified".to_string(),
    };
    let from = select.from.as_ref().ok_or_else(no_tables)?;
    let first_schema = resolve_from_table_schema(&from.first, catalog)?;
    let arm_schemas = select
        .compound
        .iter()
        .map(|arm| {
            let arm_from = arm.from.as_ref().ok_or_else(no_tables)?;
            resolve_from_table_schema(&arm_from.first, catalog)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let table_refs = subquery_own_table_refs(&select)?;
    let schemas = resolve_subquery_schemas(&table_refs, catalog)?;
    let synthetic_schema = subquery_result_schema(&select, &table_refs, &schemas, catalog);

    em.emit(Instruction {
        opcode: Opcode::OpenEphemeral,
        p1: dest_cursor,
        p2: 0,
        p3: 0,
        p4: P4::None,
        p5: 1,
        comment: None,
    });
    let mut sink = |em: &mut Emitter, reg: &mut RegAlloc, first: i32, count: i32| {
        let rowid_reg = reg.alloc();
        em.emit(Instruction::new(
            Opcode::Sequence,
            dest_cursor,
            rowid_reg,
            0,
        ));
        let record_reg = reg.alloc();
        em.emit(Instruction::new(
            Opcode::MakeRecord,
            first,
            count,
            record_reg,
        ));
        em.emit(Instruction::new(
            Opcode::Insert,
            dest_cursor,
            rowid_reg,
            record_reg,
        ));
        Ok(())
    };
    // The compound numbers its cursors from `cursor_base` by arithmetic
    // (4 per arm, then the dedup, sorter and pseudo cursors): reserve them
    // all so a later `alloc_cursor` can't hand one out again.
    let cursor_base = reg.alloc_cursor();
    for _ in 0..select
        .compound
        .len()
        .saturating_add(1)
        .saturating_mul(4)
        .saturating_add(3)
    {
        reg.alloc_cursor();
    }
    let end_label = em.new_label();
    compile_select_compound_scan(
        em,
        reg,
        &select,
        &first_schema,
        &arm_schemas,
        catalog,
        cursor_base,
        end_label,
        &mut sink,
    )?;
    em.place(end_label);
    reg.cache_cte(subquery, dest_cursor, synthetic_schema.clone());
    Ok(synthetic_schema)
}

/// Whether a FROM-less `subquery` is bare constant rows (#611): a bare
/// expression list, or `VALUES` (a `UNION ALL` of such lists), or one such
/// list with a WHERE (#939). Anything else (a plain `UNION`, a clause that
/// presumes a table, an arm with its own FROM) reads one row per core
/// instead (#940).
fn is_constant_rows(subquery: &Select) -> bool {
    let arms_are_bare = subquery.compound.iter().all(|arm| {
        arm.op == CompoundOp::UnionAll
            && arm.distinct.is_none()
            && arm.from.is_none()
            && arm.where_clause.is_none()
            && arm.group_by.is_empty()
            && arm.having.is_none()
    });
    // #939: a WHERE on a lone FROM-less row (`SELECT … WHERE NOT EXISTS
    // (…)`, sqlite3's insert-if-missing idiom) keeps or drops that row.
    !(!arms_are_bare
        || (subquery.where_clause.is_some() && !subquery.compound.is_empty())
        || !subquery.group_by.is_empty()
        || subquery.having.is_some()
        || !subquery.order_by.is_empty()
        || subquery.limit.is_some()
        || subquery.distinct.is_some())
}

/// A FROM-less subquery that [`is_constant_rows`], materialized as one
/// ephemeral-table row per arm, as sqlite3's `SCAN CONSTANT ROW`
/// co-routine.
fn materialize_constant_rows(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    subquery: &Select,
    catalog: &[TableSchema],
    dest_cursor: i32,
) -> Result<TableSchema, CodegenError> {
    let synthetic_schema = subquery_result_schema(subquery, &[], &[], catalog);
    em.emit(Instruction {
        opcode: Opcode::OpenEphemeral,
        p1: dest_cursor,
        p2: 0,
        p3: 0,
        p4: P4::None,
        p5: 1,
        comment: None,
    });
    let mut sink = |em: &mut Emitter, reg: &mut RegAlloc, first: i32, count: i32| {
        let rowid_reg = reg.alloc();
        em.emit(Instruction::new(
            Opcode::Sequence,
            dest_cursor,
            rowid_reg,
            0,
        ));
        let record_reg = reg.alloc();
        em.emit(Instruction::new(
            Opcode::MakeRecord,
            first,
            count,
            record_reg,
        ));
        em.emit(Instruction::new(
            Opcode::Insert,
            dest_cursor,
            rowid_reg,
            record_reg,
        ));
        Ok(())
    };
    let row_skip = em.new_label();
    if let Some(where_clause) = &subquery.where_clause {
        let scope = crate::codegen::row::Scope::single(&TableSchema::default(), -1)
            .with_catalog(catalog.to_vec());
        compile_cond(
            em,
            reg,
            &scope,
            where_clause,
            CondTargets::null_is_false(Target::Fallthrough, Target::Jump(row_skip)),
        )?;
    }
    compile_constant_row(em, reg, &subquery.columns, catalog, &mut sink)?;
    em.place(row_skip);
    for arm in &subquery.compound {
        compile_constant_row(em, reg, &arm.columns, catalog, &mut sink)?;
    }
    reg.cache_cte(subquery, dest_cursor, synthetic_schema.clone());
    Ok(synthetic_schema)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::row::{Emitter, RegAlloc};
    use crate::parser::row::error::{parse_select, ParseOutcome};

    fn parse(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(select) => *select,
            other => panic!("expected Accepted, got {other:?}"),
        }
    }

    fn table(name: &str, root_page: u32) -> TableSchema {
        TableSchema {
            name: name.to_string(),
            database: 0,
            root_page,
            columns: vec!["a".to_string(), "b".to_string()],
            without_rowid: false,
            strict: false,
            column_types: vec![String::new(), String::new()],
            column_collations: vec![],
            is_virtual: false,
            sql: format!("CREATE TABLE {name}(a, b)"),
            indexes: Vec::new(),
            partial_indexes: Vec::new(),
            rowid_alias: None,
        }
    }

    fn from_of(select: &Select) -> &TableRef {
        &select.from.as_ref().unwrap().first
    }

    #[test]
    fn resolve_subquery_schema_none_when_no_from() {
        let select = parse("SELECT (SELECT 1)");
        let inner = match &select.columns[0] {
            ResultColumn::Expr { expr, .. } => match &expr.kind {
                ExprKind::Subquery(sub) => (**sub).clone(),
                _ => panic!("expected subquery expr"),
            },
            _ => panic!("expected Expr result column"),
        };
        let result = resolve_subquery_schema(&inner, &[]).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn resolve_subquery_schema_rejects_join_in_own_from() {
        let sub = parse("SELECT a FROM t JOIN u ON t.a = u.a");
        let err = resolve_subquery_schema(&sub, &[]).unwrap_err();
        assert!(matches!(err, CodegenError::Unsupported { reason } if reason.contains("JOIN")));
    }

    #[test]
    fn resolve_subquery_schema_reads_a_nested_subquery_from() {
        // #940: a subquery expression's own FROM may be a subquery (a CTE
        // or view after expansion): its synthetic schema, by its alias.
        let sub = parse("SELECT a FROM (SELECT a FROM t) AS x");
        let schema = resolve_subquery_schema(&sub, &[table("t", 2)])
            .unwrap()
            .unwrap();
        assert_eq!(schema.name, "x");
        assert_eq!(schema.columns, vec!["a".to_string()]);
        assert!(resolve_subquery_schema(&sub, &[]).is_err(), "no table t");
    }

    #[test]
    fn resolve_subquery_schema_rejects_unknown_table() {
        let sub = parse("SELECT a FROM missing");
        let err = resolve_subquery_schema(&sub, &[]).unwrap_err();
        assert!(matches!(err, CodegenError::Unsupported { reason } if reason.contains("missing")));
    }

    #[test]
    fn resolve_subquery_schema_finds_catalog_table_case_insensitively() {
        let sub = parse("SELECT a FROM T");
        let catalog = vec![table("t", 2)];
        let schema = resolve_subquery_schema(&sub, &catalog).unwrap().unwrap();
        assert_eq!(schema.name, "t");
    }

    #[test]
    fn resolve_from_table_schema_name_not_found() {
        let select = parse("SELECT a FROM missing");
        let err = resolve_from_table_schema(from_of(&select), &[]).unwrap_err();
        assert!(
            matches!(err, CodegenError::Unsupported { reason } if reason.contains("no such table"))
        );
    }

    #[test]
    fn resolve_from_table_schema_name_found() {
        let select = parse("SELECT a FROM t");
        let catalog = vec![table("t", 2)];
        let schema = resolve_from_table_schema(from_of(&select), &catalog).unwrap();
        assert_eq!(schema.name, "t");
    }

    #[test]
    fn resolve_from_table_schema_star_and_alias_expr() {
        let select = parse("SELECT * FROM (SELECT a, b AS c FROM t) AS s");
        let catalog = vec![table("t", 2)];
        let schema = resolve_from_table_schema(from_of(&select), &catalog).unwrap();
        assert_eq!(schema.name, "s");
        assert_eq!(schema.columns, vec!["a".to_string(), "c".to_string()]);
    }

    #[test]
    fn resolve_from_table_schema_table_star() {
        let select = parse("SELECT s.* FROM (SELECT a, b FROM t) AS s");
        let catalog = vec![table("t", 2)];
        let schema = resolve_from_table_schema(from_of(&select), &catalog).unwrap();
        assert_eq!(schema.columns, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn resolve_from_table_schema_computed_expr_gets_positional_name() {
        let select = parse("SELECT * FROM (SELECT a + 1 FROM t) AS s");
        let catalog = vec![table("t", 2)];
        let schema = resolve_from_table_schema(from_of(&select), &catalog).unwrap();
        assert_eq!(schema.columns, vec!["column1".to_string()]);
    }

    #[test]
    fn resolve_from_table_schema_unaliased_column_expr_uses_column_name() {
        let select = parse("SELECT a FROM (SELECT a FROM t) AS s");
        let catalog = vec![table("t", 2)];
        let schema = resolve_from_table_schema(from_of(&select), &catalog).unwrap();
        assert_eq!(schema.columns, vec!["a".to_string()]);
    }

    #[test]
    fn materialize_from_subquery_runs_every_arm_of_a_compound() {
        // #940: a UNION body runs both arms (it was refused before).
        let subquery = parse("SELECT a FROM t UNION SELECT a FROM t2");
        let catalog = vec![table("t", 2), table("t2", 3)];
        let mut em = Emitter::new();
        let mut reg = RegAlloc::default();
        let schema = materialize_from_subquery(&mut em, &mut reg, &subquery, &catalog, 1).unwrap();
        assert_eq!(schema.columns, vec!["a".to_string()]);
        let opens = em
            .finish()
            .instructions
            .iter()
            .filter(|i| i.opcode == Opcode::OpenRead)
            .count();
        assert_eq!(opens, 2, "both arms scan their table");
    }

    #[test]
    fn materialize_from_subquery_rejects_unknown_table() {
        let subquery = parse("SELECT a FROM missing");
        let mut em = Emitter::new();
        let mut reg = RegAlloc::default();
        let err = materialize_from_subquery(&mut em, &mut reg, &subquery, &[], 1).unwrap_err();
        assert!(matches!(err, CodegenError::Unsupported { .. }));
    }

    #[test]
    fn materialize_from_subquery_single_table_and_cache_reuse() {
        let subquery = parse("SELECT a, b FROM t");
        let catalog = vec![table("t", 2)];
        let mut em = Emitter::new();
        let mut reg = RegAlloc::default();

        let schema = materialize_from_subquery(&mut em, &mut reg, &subquery, &catalog, 10).unwrap();
        assert_eq!(schema.columns, vec!["a".to_string(), "b".to_string()]);

        // #425: an identical subquery reuses the cached materialization via
        // OpenDup instead of re-running the scan.
        let before = em.here();
        let schema2 =
            materialize_from_subquery(&mut em, &mut reg, &subquery, &catalog, 11).unwrap();
        assert_eq!(schema2.columns, schema.columns);
        let program = em.finish();
        assert_eq!(program.len(), before + 1);
        assert_eq!(program.get(before).unwrap().opcode, Opcode::OpenDup);
    }

    #[test]
    fn materialize_from_subquery_joined_own_from() {
        let subquery = parse("SELECT t.a FROM t JOIN t2 ON t.a = t2.a");
        let catalog = vec![table("t", 2), table("t2", 3)];
        let mut em = Emitter::new();
        let mut reg = RegAlloc::default();
        let schema = materialize_from_subquery(&mut em, &mut reg, &subquery, &catalog, 10).unwrap();
        assert_eq!(schema.columns, vec!["a".to_string()]);
    }

    #[test]
    fn materialize_from_subquery_nested_subquery_in_own_from() {
        let subquery = parse("SELECT a FROM (SELECT a FROM t) AS inner_s");
        let catalog = vec![table("t", 2)];
        let mut em = Emitter::new();
        let mut reg = RegAlloc::default();
        let schema = materialize_from_subquery(&mut em, &mut reg, &subquery, &catalog, 10).unwrap();
        assert_eq!(schema.columns, vec!["a".to_string()]);
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use super::*;
    use crate::parser::row::error::{parse_select, ParseOutcome};

    fn parsed(sql: &str) -> Select {
        match parse_select(sql) {
            ParseOutcome::Accepted(select) => *select,
            other => panic!("{sql}: {other:?}"),
        }
    }

    // ---------------------------------------------------------------------
    // materialize_constant_rows -- a FROM-less FROM subquery (#611) is
    // rejected when an arm is not a bare UNION ALL row, or when it has
    // WHERE / GROUP BY / HAVING / ORDER BY / LIMIT / DISTINCT. Each clause
    // is grafted onto a FROM-less body from a parsed donor so the parser's
    // own grammar isn't what's under test.
    // ---------------------------------------------------------------------

    fn from_less(sql_with_from: &str) -> Select {
        let mut select = parsed(sql_with_from);
        select.from = None;
        for arm in &mut select.compound {
            arm.from = None;
        }
        select
    }

    fn materialize(subquery: &Select) -> Result<Vec<Opcode>, String> {
        let mut em = Emitter::new();
        let mut reg = RegAlloc::default();
        materialize_from_subquery(&mut em, &mut reg, subquery, &[], 1)
            .map_err(|e| format!("{e:?}"))?;
        Ok(em.finish().instructions.iter().map(|i| i.opcode).collect())
    }

    // codegen_row_subquery_from_clause_materialize_from_subquery_dd17d22f
    // (#940): `subquery.from.is_none() && is_constant_rows(subquery)`. The
    // constant-row path emits its rows without a scan (no `Rewind`).
    fn scans(sql: &str) -> bool {
        let catalog = vec![TableSchema {
            name: "t".to_string(),
            root_page: 2,
            columns: vec!["a".to_string()],
            ..Default::default()
        }];
        let mut em = Emitter::new();
        let mut reg = RegAlloc::default();
        materialize_from_subquery(&mut em, &mut reg, &parsed(sql), &catalog, 1).unwrap();
        em.finish()
            .instructions
            .iter()
            .any(|i| i.opcode == Opcode::Rewind)
    }

    #[test]
    fn mcdc__codegen_row_subquery_from_clause_materialize_from_subquery_dd17d22f__v1_bare_rows_take_the_constant_path(
    ) {
        assert!(!scans("SELECT 1 AS x UNION ALL SELECT 2"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_from_clause_materialize_from_subquery_dd17d22f__v2_a_table_body_scans(
    ) {
        assert!(scans("SELECT a FROM t"));
    }

    #[test]
    fn mcdc__codegen_row_subquery_from_clause_materialize_from_subquery_dd17d22f__v3_other_from_less_bodies_read_one_row(
    ) {
        assert!(scans("SELECT 1 AS x ORDER BY 1"));
    }

    /// Not bare constant rows: such a body reads one row per core (#940).
    fn rejected(subquery: &Select) {
        assert!(!super::is_constant_rows(subquery), "{subquery:?}");
    }

    #[test]
    fn constant_rows_union_all_rows_insert_one_row_each() {
        let ops = materialize(&parsed("SELECT 1 AS x UNION ALL SELECT 2")).unwrap();
        assert_eq!(
            ops.iter().filter(|op| **op == Opcode::Insert).count(),
            2,
            "{ops:?}"
        );
    }

    #[test]
    fn constant_rows_plain_union_is_rejected() {
        rejected(&parsed("SELECT 1 AS x UNION SELECT 2"));
    }

    #[test]
    fn constant_rows_where_with_a_union_all_arm_is_rejected() {
        rejected(&from_less(
            "SELECT 1 FROM t WHERE 1 = 1 UNION ALL SELECT 2 FROM t",
        ));
    }

    // #939: a WHERE on a lone row keeps or drops it (the compound leaf of v3).
    #[test]
    fn constant_rows_where_on_a_lone_row_is_accepted() {
        let ops = materialize(&from_less("SELECT 1 FROM t WHERE 1 = 1")).unwrap();
        assert_eq!(
            ops.iter().filter(|op| **op == Opcode::Insert).count(),
            1,
            "{ops:?}"
        );
    }

    #[test]
    fn constant_rows_group_by_is_rejected() {
        rejected(&from_less("SELECT 1 FROM t GROUP BY 1"));
    }

    #[test]
    fn constant_rows_having_is_rejected() {
        let mut select = parsed("SELECT 1");
        select.having = parsed("SELECT 1 FROM t GROUP BY 1 HAVING 1 = 1").having;
        rejected(&select);
    }

    #[test]
    fn constant_rows_order_by_is_rejected() {
        rejected(&from_less("SELECT 1 FROM t ORDER BY 1"));
    }

    #[test]
    fn constant_rows_limit_is_rejected() {
        rejected(&from_less("SELECT 1 FROM t LIMIT 1"));
    }

    #[test]
    fn constant_rows_distinct_is_rejected() {
        rejected(&parsed("SELECT DISTINCT 1"));
    }
}
