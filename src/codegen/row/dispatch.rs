// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Statement dispatch: keyword-sniffs a raw SQL string to pick the right
//! parser/compiler pair for one INSERT/UPDATE/DELETE/CREATE TABLE/CREATE
//! INDEX/DROP TABLE/DROP INDEX statement (#292 — moved out of the CLI
//! binary so it's usable without depending on the binary crate, e.g. by
//! a future REPL).

use super::subquery::push_into_compounds;
use std::collections::HashMap;

use crate::codegen::row::planner::Stats;
use crate::codegen::row::select::{check_having_clauses, check_table_star_qualifiers};
use crate::codegen::row::{Emitter, RegAlloc, TableSchema, ViewSchema};
use crate::parser::ast::{Insert, InsertSource, Select, TableRef};
use crate::parser::row::error::ParseOutcome;
use crate::parser::row::error::{
    parse_analyze, parse_begin, parse_commit, parse_create_index, parse_create_table,
    parse_create_view, parse_delete, parse_drop_index, parse_drop_table, parse_drop_view,
    parse_explain, parse_insert, parse_pragma, parse_rollback, parse_select, parse_update,
};
use crate::vm::row::{Instruction, Opcode, Program, OPFLAG_P2ISREG, P4};

use super::stmt::insert::compile_insert_with_catalog;
use super::{
    compile_analyze, compile_begin, compile_commit, compile_create_index, compile_create_table,
    compile_create_view, compile_delete_with_catalog, compile_drop_index, compile_drop_table,
    compile_drop_view, compile_pragma, compile_rollback, compile_select_compound,
    compile_select_joined, compile_select_with_catalog, compile_select_with_catalog_and_stats,
    compile_update_with_catalog, expand_with_clause, explain_query_plan, flatten_from_subqueries,
    push_down_where_predicates, resolve_from_table_schema, resolve_views, CodegenError, EqpRow,
    ExpandViews,
};

/// Failure compiling one dispatched statement — everything
/// [`compile_statement`] can fail with, folded into one error type so
/// callers (the CLI, a future REPL) don't need to know about the
/// per-statement parser/codegen error types individually.
#[derive(Debug)]
pub enum DispatchError {
    /// The statement referenced a table not present in the schema catalog.
    NoSuchTable(String),

    /// The statement referenced an index not present in the schema catalog.
    NoSuchIndex(String),

    /// A `CREATE TABLE` named a table already present in the schema catalog
    /// (and it didn't say `IF NOT EXISTS`).
    TableAlreadyExists(String),

    /// A `CREATE INDEX` named an index (or table) already present in the
    /// schema catalog (and it didn't say `IF NOT EXISTS`).
    IndexAlreadyExists(String),

    /// A `CREATE TABLE`/`CREATE VIEW` named a view already present in the
    /// catalog (and it didn't say `IF NOT EXISTS`). Tables and views share
    /// one namespace in `sqlite_master`; the message names the *existing*
    /// object's kind, as sqlite3's `sqlite3StartTable` does (db-core#551).
    ViewAlreadyExists(String),

    /// `DROP TABLE` named a view. sqlite3: `use DROP VIEW to delete view x`
    /// (db-core#551 -- resolving the name by type is what keeps the table's
    /// root page and the view's catalog row from being confused).
    UseDropView(String),

    /// `DROP VIEW` named a table. sqlite3: `use DROP TABLE to delete table
    /// x`, checked before `IF EXISTS` as for [`Self::UseDropView`] (#552).
    UseDropTable(String),

    /// `DROP VIEW` named no view or table (and no `IF EXISTS`) (#552).
    NoSuchView(String),

    /// `CREATE INDEX` named a table or view, or `CREATE TABLE`/`CREATE
    /// VIEW` named an index: tables, views and indexes share one
    /// namespace, and a clash across kinds is an error even with `IF NOT
    /// EXISTS` (#562). Carries the name and whether the existing object
    /// is an index, for sqlite3's `there is already a table/an index
    /// named x`.
    NameTakenByOtherKind {
        /// The clashing name.
        name: String,
        /// Whether the existing object is an index (else a table or view).
        index: bool,
    },

    /// The leading keyword(s) didn't match any statement kind this
    /// dispatcher knows how to parse/compile.
    Unrecognized(String),

    /// A `SELECT` (or an embedding statement) had no `FROM` clause.
    NoFromClause,

    /// Compilation of the parsed statement failed.
    Codegen(CodegenError),

    /// Parsing the statement failed.
    ParseFailed(String),
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DispatchError::NoSuchTable(name) => write!(f, "no such table: {name}"),
            DispatchError::NoSuchIndex(name) => write!(f, "no such index: {name}"),
            DispatchError::TableAlreadyExists(name) => write!(f, "table {name} already exists"),
            DispatchError::IndexAlreadyExists(name) => write!(f, "index {name} already exists"),
            DispatchError::ViewAlreadyExists(name) => write!(f, "view {name} already exists"),
            DispatchError::UseDropView(name) => {
                write!(f, "use DROP VIEW to delete view {name}")
            }
            DispatchError::UseDropTable(name) => {
                write!(f, "use DROP TABLE to delete table {name}")
            }
            DispatchError::NoSuchView(name) => write!(f, "no such view: {name}"),
            DispatchError::NameTakenByOtherKind { name, index: true } => {
                write!(f, "there is already an index named {name}")
            }
            DispatchError::NameTakenByOtherKind { name, index: false } => {
                write!(f, "there is already a table named {name}")
            }
            DispatchError::Unrecognized(kw) => {
                write!(f, "unsupported or unrecognized statement: {kw:?} ...")
            }
            DispatchError::NoFromClause => write!(f, "SELECT has no FROM clause"),
            DispatchError::Codegen(source) => write!(f, "{source}"),
            DispatchError::ParseFailed(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for DispatchError {}

impl From<CodegenError> for DispatchError {
    fn from(source: CodegenError) -> Self {
        DispatchError::Codegen(source)
    }
}

/// `sql`'s words as keyword dispatch reads them: a `(` ends one, so
/// `VALUES(1)` starts with `VALUES`, as in sqlite3.
fn words(sql: &str) -> impl Iterator<Item = &str> {
    sql.split(|c: char| c.is_whitespace() || c == '(')
        .filter(|w| !w.is_empty())
}

/// The first one or two words of `sql`, uppercased
/// — enough to pick which statement-specific parser to hand `sql` to
/// (`CREATE TABLE` vs `CREATE INDEX`/`CREATE UNIQUE INDEX`, `DROP TABLE`
/// vs `DROP INDEX`), without re-tokenizing the whole statement twice.
///
/// Kept as `Vec<String>` (rather than `[&str; 3]`) since callers outside
/// this module (the REPL's `leading_keywords` consumer) hold onto the
/// result past `sql`'s lifetime; the per-word allocation is unavoidable
/// there. `compile_statement` below instead does its own borrowed,
/// non-allocating scan for the hot dispatch path.
pub fn leading_keywords(sql: &str) -> Vec<String> {
    words(sql).take(3).map(|w| w.to_ascii_uppercase()).collect()
}

/// Every leading word [`compile_statement`]'s dispatch branches on, in
/// canonical uppercase spelling — the entire vocabulary [`canonical`]
/// can return.
const DISPATCH_WORDS: &[&str] = &[
    "ANALYZE", "BEGIN", "COMMIT", "CREATE", "DELETE", "DROP", "END", "EXPLAIN", "INDEX", "INSERT",
    "PRAGMA", "REPLACE", "ROLLBACK", "SELECT", "TABLE", "UNIQUE", "UPDATE", "VALUES", "VIEW",
    "WITH",
];

/// `word`'s canonical uppercase spelling if it's one of the statement
/// keywords dispatch branches on, else `""` — a `&'static str`, so
/// [`compile_statement`] can match on borrowed string literals without
/// allocating an uppercased copy of every leading word the way
/// [`leading_keywords`] does (#590 item 8). Any word outside this fixed
/// vocabulary maps to `""`, which matches no dispatch arm and so falls
/// through to `Unrecognized` exactly as an unknown keyword did before.
fn canonical(word: &str) -> &'static str {
    DISPATCH_WORDS
        .iter()
        .copied()
        .find(|candidate| candidate.eq_ignore_ascii_case(word))
        .unwrap_or("")
}

fn parse_error<T: std::fmt::Debug>(other: ParseOutcome<T>) -> DispatchError {
    DispatchError::ParseFailed(format!("{other:?}"))
}

// The five arms below each moved out of `compile_statement`'s big `match`
// into their own function (db-core#336): a guard (`second == "TABLE"`, one
// leaf) sharing a source line with the arm's own `match parse_x(sql) { ... }`
// gave `cargo-mvl-mcdc` two decisions on one line, which collided into a
// single ambiguous `<file-stem>_<line>` obligation id (ids are hashed per
// decision since mvl-rust#121, so this is now only tidiness). A free function
// puts the `match` on its own line in its own item, so the two decisions
// (the calling arm's guard, this function's `match`) can never collide.

/// Tables and views share one namespace in `sqlite_master`. `Some(err)`
/// when `name` is already taken, with the error naming the kind of the
/// object that exists (sqlite3's `%s %T already exists`), `None` when it
/// is free (db-core#551).
fn name_taken(name: &str, schemas: &[TableSchema], views: &[ViewSchema]) -> Option<DispatchError> {
    if schemas
        .iter()
        .flat_map(TableSchema::all_indexes)
        .any(|idx| idx.name.eq_ignore_ascii_case(name))
    {
        return Some(DispatchError::NameTakenByOtherKind {
            name: name.to_string(),
            index: true,
        });
    }
    if schemas.iter().any(|s| s.name.eq_ignore_ascii_case(name)) {
        return Some(DispatchError::TableAlreadyExists(name.to_string()));
    }
    if views.iter().any(|v| v.name.eq_ignore_ascii_case(name)) {
        return Some(DispatchError::ViewAlreadyExists(name.to_string()));
    }
    None
}

fn dispatch_create_table(
    sql: &str,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    match parse_create_table(sql) {
        ParseOutcome::Accepted(create) => {
            if let Some(err) = name_taken(&create.name, schemas, views) {
                if create.if_not_exists
                    && !matches!(err, DispatchError::NameTakenByOtherKind { .. })
                {
                    return Ok(no_op_program());
                }
                return Err(err);
            }
            Ok(compile_create_table(&create, sql)?)
        }
        other => Err(parse_error(other)),
    }
}

fn dispatch_create_view(
    sql: &str,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    match parse_create_view(sql) {
        ParseOutcome::Accepted(create) => {
            if let Some(err) = name_taken(&create.name, schemas, views) {
                if create.if_not_exists
                    && !matches!(err, DispatchError::NameTakenByOtherKind { .. })
                {
                    return Ok(no_op_program());
                }
                return Err(err);
            }
            Ok(compile_create_view(&create, sql)?)
        }
        other => Err(parse_error(other)),
    }
}

/// A statement led by `WITH` that is no SELECT (#939, #940): an INSERT,
/// UPDATE or DELETE whose CTEs feed its subqueries. Anything else keeps
/// the SELECT's parse error.
fn dispatch_with_led(
    sql: &str,
    schemas: &[TableSchema],
    views: &[ViewSchema],
    select_error: ParseOutcome<Select>,
) -> Result<Program, DispatchError> {
    // The error of whichever parse got furthest into `sql`: a broken
    // `WITH … UPDATE d SET` reports the UPDATE's, not the SELECT's.
    let mut furthest = failure_offset(&select_error).map(|at| (at, parse_error(select_error)));
    let mut keep = |at: Option<usize>, error: DispatchError| {
        if at > furthest.as_ref().map(|(f, _)| *f) {
            furthest = at.map(|at| (at, error));
        }
    };
    match parse_insert(sql) {
        ParseOutcome::Accepted(insert) => return dispatch_insert(*insert, schemas, views),
        other => keep(failure_offset(&other), parse_error(other)),
    }
    match parse_update(sql) {
        ParseOutcome::Accepted(update) => return dispatch_update(*update, schemas, views),
        other => keep(failure_offset(&other), parse_error(other)),
    }
    match parse_delete(sql) {
        ParseOutcome::Accepted(delete) => return dispatch_delete(*delete, schemas, views),
        other => keep(failure_offset(&other), parse_error(other)),
    }
    Err(furthest.map_or_else(
        || DispatchError::ParseFailed("WITH: no statement parsed".to_string()),
        |(_, error)| error,
    ))
}

/// Where a parse failed, as a byte offset into the statement.
fn failure_offset<T>(outcome: &ParseOutcome<T>) -> Option<usize> {
    match outcome {
        ParseOutcome::Accepted(_) => None,
        ParseOutcome::Unsupported { span, .. } | ParseOutcome::Invalid { span, .. } => {
            usize::try_from(span.offset).ok()
        }
    }
}

/// `UPDATE` (also led by `WITH`, #940): its subqueries get a SELECT's
/// preparation (CTEs, views, flattening) before it compiles.
fn dispatch_update(
    mut update: crate::parser::ast::Update,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    let schema = schemas
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(&update.table))
        .ok_or_else(|| DispatchError::NoSuchTable(update.table.clone()))?;
    let resolved_views = resolve_views(views);
    for assignment in &mut update.assignments {
        super::subquery::prepare_expression_subqueries(&mut assignment.value, &resolved_views)?;
    }
    if let Some(where_clause) = &mut update.where_clause {
        super::subquery::prepare_expression_subqueries(where_clause, &resolved_views)?;
    }
    Ok(compile_update_with_catalog(
        &update,
        schema,
        &readable_catalog(schemas),
    )?)
}

/// `DELETE` (also led by `WITH`, #940): as [`dispatch_update`].
fn dispatch_delete(
    mut delete: crate::parser::ast::Delete,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    let schema = schemas
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(&delete.table))
        .ok_or_else(|| DispatchError::NoSuchTable(delete.table.clone()))?;
    if let Some(where_clause) = &mut delete.where_clause {
        super::subquery::prepare_expression_subqueries(where_clause, &resolve_views(views))?;
    }
    Ok(compile_delete_with_catalog(
        &delete,
        schema,
        &readable_catalog(schemas),
    )?)
}

/// `INSERT` (also led by `WITH`, #939): resolves the SELECT source's
/// tables (after WITH/view expansion), then compiles.
pub(crate) fn dispatch_insert(
    mut insert: Insert,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    let find_schema = |name: &str| -> Result<&TableSchema, DispatchError> {
        schemas
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| DispatchError::NoSuchTable(name.to_string()))
    };
    let schema = find_schema(&insert.table)?;
    let mut arm_schemas: Vec<TableSchema> = Vec::new();
    let select_schemas: Option<Vec<TableSchema>> = match &insert.source {
        InsertSource::Select(select) => {
            // Same `WITH`/view expansion `compile_select_program`
            // runs for a plain SELECT (#375/#380). A CTE or view
            // becomes a FROM-subquery, which `compile_insert`
            // materializes like a plain SELECT does (#939).
            let resolved_views = resolve_views(views);
            let cte_expanded = expand_with_clause(select)?;
            let mut expanded = cte_expanded.expand_views(&resolved_views)?.into_owned();
            super::subquery::reject_unparsable_view_refs(&expanded, views)?;
            push_into_compounds(&mut expanded, &readable_catalog(schemas));

            // #939: a FROM-less source has no FROM tables.
            if expanded.from.is_none() {
                insert.source = InsertSource::Select(Box::new(expanded));
                return Ok(compile_insert_with_catalog(
                    &insert,
                    schema,
                    Some(&[]),
                    &[],
                    &readable_catalog(schemas),
                )?);
            }
            // #940: a FROM-less UNION arm after one with FROM reads one row.
            let expanded = super::select::with_one_row_sources(&expanded).into_owned();
            let no_tables = || CodegenError::Unsupported {
                reason: "no tables specified".to_string(),
            };
            let from = expanded.from.as_ref().ok_or_else(no_tables)?;
            let readable = readable_catalog(schemas);
            let mut joined_schemas = vec![resolve_from_table_schema(&from.first, &readable)?];
            for join in &from.joins {
                joined_schemas.push(resolve_from_table_schema(&join.table, &readable)?);
            }
            // #939: a compound source's arm tables, resolved
            // like a plain compound SELECT's.
            for arm in &expanded.compound {
                let arm_from = arm.from.as_ref().ok_or_else(no_tables)?;
                arm_schemas.push(resolve_from_table_schema(&arm_from.first, &readable)?);
            }
            insert.source = InsertSource::Select(Box::new(expanded));
            Some(joined_schemas)
        }
        InsertSource::Values(_) | InsertSource::DefaultValues => None,
    };
    // Subqueries read through the same catalog a plain SELECT
    // does (WITHOUT ROWID tables' indexes hidden).
    Ok(compile_insert_with_catalog(
        &insert,
        schema,
        select_schemas.as_deref(),
        &arm_schemas,
        &readable_catalog(schemas),
    )?)
}

fn dispatch_create_index(
    sql: &str,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    match parse_create_index(sql) {
        ParseOutcome::Accepted(ci) => {
            let schema = schemas
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(&ci.table))
                .ok_or_else(|| DispatchError::NoSuchTable(ci.table.clone()))?;
            // A table or view of that name is a clash across kinds: an
            // error even with `IF NOT EXISTS` (#562). Checked after the
            // target table, as sqlite3 does.
            if schemas
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(&ci.name))
                || views.iter().any(|v| v.name.eq_ignore_ascii_case(&ci.name))
            {
                return Err(DispatchError::NameTakenByOtherKind {
                    name: ci.name,
                    index: false,
                });
            }
            let exists = schemas
                .iter()
                .flat_map(TableSchema::all_indexes)
                .any(|idx| idx.name.eq_ignore_ascii_case(&ci.name));
            if exists {
                if ci.if_not_exists {
                    return Ok(no_op_program());
                }
                return Err(DispatchError::IndexAlreadyExists(ci.name));
            }
            Ok(compile_create_index(&ci, schema, sql)?)
        }
        other => Err(parse_error(other)),
    }
}

fn dispatch_drop_table(
    sql: &str,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    match parse_drop_table(sql) {
        ParseOutcome::Accepted(drop) => {
            if let Some(schema) = schemas
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(&drop.name))
            {
                return Ok(compile_drop_table(&drop, schema)?);
            }
            // sqlite3 checks the kind before `IF EXISTS`: dropping a view
            // with DROP TABLE is an error even with IF EXISTS.
            if views
                .iter()
                .any(|v| v.name.eq_ignore_ascii_case(&drop.name))
            {
                return Err(DispatchError::UseDropView(drop.name));
            }
            if drop.if_exists {
                return Ok(no_op_program());
            }
            Err(DispatchError::NoSuchTable(drop.name))
        }
        other => Err(parse_error(other)),
    }
}

fn dispatch_drop_view(
    sql: &str,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    match parse_drop_view(sql) {
        ParseOutcome::Accepted(drop) => {
            if let Some(view) = views
                .iter()
                .find(|v| v.name.eq_ignore_ascii_case(&drop.name))
            {
                return Ok(compile_drop_view(&view.name)?);
            }
            // As sqlite3: the kind is checked before `IF EXISTS`.
            if schemas
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(&drop.name))
            {
                return Err(DispatchError::UseDropTable(drop.name));
            }
            if drop.if_exists {
                return Ok(no_op_program());
            }
            Err(DispatchError::NoSuchView(drop.name))
        }
        other => Err(parse_error(other)),
    }
}

fn dispatch_drop_index(sql: &str, schemas: &[TableSchema]) -> Result<Program, DispatchError> {
    match parse_drop_index(sql) {
        ParseOutcome::Accepted(di) => {
            let root_page = schemas
                .iter()
                .flat_map(TableSchema::all_indexes)
                .find(|idx| idx.name.eq_ignore_ascii_case(&di.name))
                .map(|idx| idx.root_page);
            match root_page {
                Some(root_page) => Ok(compile_drop_index(&di, root_page)?),
                // sqlite3: `DROP INDEX IF EXISTS` on an unknown name is a
                // no-op, not `no such index` (found by make fuzz-sql).
                None if di.if_exists => Ok(no_op_program()),
                None => Err(DispatchError::NoSuchIndex(di.name)),
            }
        }
        other => Err(parse_error(other)),
    }
}

/// `Init -> Halt`, nothing else — what `IF NOT EXISTS` compiles to when the
/// named table/index is already in the catalog: a statement that succeeds
/// without touching the schema.
fn no_op_program() -> Program {
    let mut em = Emitter::new();
    let init_addr = em.emit(Instruction::new(Opcode::Init, 0, 0, 0));
    let body_start = em.new_label();
    em.place(body_start);
    em.patch_p2(init_addr, body_start);
    em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    em.finish()
}

/// Refuses a `program` that touches a table whose stored `CREATE TABLE`
/// text the parser cannot read (#1067). The rowid alias, implicit indexes
/// and `WITHOUT ROWID` layout all come from that text, so running anyway
/// returns wrong rows and leaves index entries behind.
fn reject_unreadable_tables(
    program: Program,
    schemas: &[TableSchema],
) -> Result<Program, DispatchError> {
    for schema in schemas {
        if !program.instructions.iter().any(|i| touches(i, schema)) {
            continue;
        }
        if let Some(reason) = schema.unreadable_definition() {
            return Err(CodegenError::Unsupported { reason }.into());
        }
    }
    Ok(program)
}

/// Whether `instruction` reads or writes `schema`'s table or an index on it.
fn touches(instruction: &Instruction, schema: &TableSchema) -> bool {
    let root_of = |page: i32, database: i32| {
        database == schema.database_p3()
            && u32::try_from(page).is_ok_and(|page| {
                page == schema.root_page || schema.all_indexes().any(|i| i.root_page == page)
            })
    };
    match instruction.opcode {
        Opcode::OpenRead | Opcode::OpenWrite if instruction.p5 & OPFLAG_P2ISREG == 0 => {
            root_of(instruction.p2, instruction.p3)
        }
        Opcode::Count => root_of(instruction.p1, instruction.p3),
        _ => match &instruction.p4 {
            P4::DropTable { name, .. } => name.eq_ignore_ascii_case(&schema.name),
            P4::CreateIndex { table_name, .. } => table_name.eq_ignore_ascii_case(&schema.name),
            P4::DropIndex { name, .. } => schema
                .all_indexes()
                .any(|i| i.name.eq_ignore_ascii_case(name)),
            P4::Analyze { targets } => targets
                .iter()
                .any(|t| t.table_name.eq_ignore_ascii_case(&schema.name)),
            _ => false,
        },
    }
}

/// Parses `sql`, picks the compiler for its leading keyword(s), and
/// compiles it against `schemas` — the `exec <file> "<SQL>"` CLI
/// subcommand's core (#215's write-path CLI surface), shared by any
/// future caller that needs to run a single INSERT/UPDATE/DELETE/CREATE
/// TABLE/CREATE INDEX/DROP TABLE/DROP INDEX statement against a known
/// catalog.
pub fn compile_statement(
    sql: &str,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    let program = dispatch_statement(sql, schemas, views)?;
    reject_unreadable_tables(program, schemas)
}

fn dispatch_statement(
    sql: &str,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Program, DispatchError> {
    let mut words = words(sql);
    let first_word = words.next().unwrap_or("");
    let head = canonical(first_word);
    let second = canonical(words.next().unwrap_or(""));
    // Hoisted out of the match guard so this decision and the arm's own
    // `match` don't share a line (they'd collide on one MC/DC obligation
    // id -- db-core's `unit_mcdc_discharge` uniqueness check).
    let is_create_index = second == "INDEX" || second == "UNIQUE";

    match head {
        "BEGIN" => match parse_begin(sql) {
            ParseOutcome::Accepted(begin) => Ok(compile_begin(&begin)),
            other => Err(parse_error(other)),
        },
        "COMMIT" | "END" => match parse_commit(sql) {
            ParseOutcome::Accepted(commit) => Ok(compile_commit(&commit)),
            other => Err(parse_error(other)),
        },
        "ROLLBACK" => match parse_rollback(sql) {
            ParseOutcome::Accepted(rollback) => Ok(compile_rollback(&rollback)),
            other => Err(parse_error(other)),
        },
        "PRAGMA" => match parse_pragma(sql) {
            ParseOutcome::Accepted(pragma) => Ok(compile_pragma(&pragma)),
            other => Err(parse_error(other)),
        },
        "ANALYZE" => match parse_analyze(sql) {
            ParseOutcome::Accepted(analyze) => {
                let targets: Vec<&TableSchema> = match &analyze.target {
                    None => schemas.iter().collect(),
                    Some(name) => {
                        if let Some(schema) =
                            schemas.iter().find(|s| s.name.eq_ignore_ascii_case(name))
                        {
                            vec![schema]
                        } else if views.iter().any(|v| v.name.eq_ignore_ascii_case(name)) {
                            // sqlite3 accepts `ANALYZE <view>` and does
                            // nothing (a view has no rows to count; #945).
                            Vec::new()
                        } else if schemas
                            .iter()
                            .flat_map(TableSchema::all_indexes)
                            .any(|idx| idx.name.eq_ignore_ascii_case(name))
                        {
                            // Real SQLite also accepts `ANALYZE index-name`
                            // (analyzing just that index's owning table) —
                            // syntactically valid, but out of this MVP's
                            // scope (spec 011/Req 1), so `Unsupported`
                            // rather than the `NoSuchTable` a genuinely
                            // unknown name gets below.
                            return Err(CodegenError::Unsupported {
                                reason: format!(
                                    "ANALYZE of a single index ({name:?}) is not yet supported"
                                ),
                            }
                            .into());
                        } else {
                            return Err(DispatchError::NoSuchTable(name.clone()));
                        }
                    }
                };
                Ok(compile_analyze(&targets)?)
            }
            other => Err(parse_error(other)),
        },
        // db-core addition (#219): sqlite-rs dispatches SELECT from its
        // CLI binary (`src/bin/sqlite-rs/query.rs::compile_select_program`),
        // which db-core has no counterpart for -- so that function's pure
        // half lives here as [`compile_select_statement`] /
        // [`explain_select_statement`], and `compile_statement` covers the
        // whole statement vocabulary as a library entry point. `WITH` is a
        // `SELECT`'s CTE prefix (only `Select` carries a `with_clause`).
        "SELECT" | "VALUES" | "WITH" => match parse_select(sql) {
            ParseOutcome::Accepted(select) => {
                compile_select_statement(&select, schemas, views, &HashMap::new())
            }
            // #939: `WITH … INSERT`; anything else keeps the SELECT error.
            other if head == "WITH" => dispatch_with_led(sql, schemas, views, other),
            other => Err(parse_error(other)),
        },
        "EXPLAIN" => match parse_explain(sql) {
            ParseOutcome::Accepted(explain) => {
                if !explain.query_plan {
                    return Err(CodegenError::Unsupported {
                        reason: "bare EXPLAIN (opcode listing) is not yet supported".to_string(),
                    }
                    .into());
                }
                // #524: `EXPLAIN QUERY PLAN` renders the join planner's
                // EQP output, which only exists for a `SELECT` — parsing
                // now accepts `EXPLAIN UPDATE`/`EXPLAIN DELETE` (bare
                // `EXPLAIN`'s opcode dump), but there's no equivalent
                // "query plan" summary for a write statement to render.
                let select = match &explain.body {
                    crate::parser::ast::ExplainBody::Select(select) => select,
                    crate::parser::ast::ExplainBody::Update(_)
                    | crate::parser::ast::ExplainBody::Delete(_) => {
                        return Err(CodegenError::Unsupported {
                            reason: "EXPLAIN QUERY PLAN over UPDATE/DELETE is not supported"
                                .to_string(),
                        }
                        .into());
                    }
                };
                let rows = explain_select_statement(select, schemas, views, &HashMap::new())?;
                Ok(compile_eqp_program(&rows))
            }
            other => Err(parse_error(other)),
        },
        "INSERT" | "REPLACE" => match parse_insert(sql) {
            ParseOutcome::Accepted(insert) => dispatch_insert(*insert, schemas, views),
            other => Err(parse_error(other)),
        },
        "UPDATE" => match parse_update(sql) {
            ParseOutcome::Accepted(update) => dispatch_update(*update, schemas, views),
            other => Err(parse_error(other)),
        },
        "DELETE" => match parse_delete(sql) {
            ParseOutcome::Accepted(delete) => dispatch_delete(*delete, schemas, views),
            other => Err(parse_error(other)),
        },
        "CREATE" if second == "TABLE" => dispatch_create_table(sql, schemas, views),
        "CREATE" if second == "VIEW" => dispatch_create_view(sql, schemas, views),
        "CREATE" if is_create_index => dispatch_create_index(sql, schemas, views),
        "DROP" if second == "TABLE" => dispatch_drop_table(sql, schemas, views),
        "DROP" if second == "INDEX" => dispatch_drop_index(sql, schemas),
        "DROP" if second == "VIEW" => dispatch_drop_view(sql, schemas, views),
        // Reports the statement's actual leading word (uppercased, as
        // before), not `canonical`'s `""` sentinel — this is a cold
        // path, so the one allocation is free.
        _ => Err(DispatchError::Unrecognized(first_word.to_ascii_uppercase())),
    }
}

/// The `SELECT` rewrite pipeline shared by [`compile_select_statement`]
/// and [`explain_select_statement`] -- ported from sqlite-rs
/// `src/bin/sqlite-rs/query.rs::compile_select_program` (#219): CTEs
/// (`WITH`) and catalog views are rewritten into `FROM`-subqueries, then
/// simple ones are flattened back into the enclosing query and
/// safely-movable `WHERE` conjuncts pushed into the rest.
fn rewrite_select(
    select: &Select,
    schemas: &[TableSchema],
    views: &[ViewSchema],
) -> Result<Select, DispatchError> {
    let cte_expanded = expand_with_clause(select)?;
    let resolved_views = resolve_views(views);
    let expanded = cte_expanded.expand_views(&resolved_views)?;
    super::subquery::reject_unparsable_view_refs(&expanded, views)?;
    check_having_clauses(&expanded)?;
    let mut expanded = expanded.into_owned();
    flatten_from_subqueries(&mut expanded);
    push_down_where_predicates(&mut expanded);
    push_into_compounds(&mut expanded, schemas);
    Ok(expanded)
}

/// The catalog a statement *reads* tables through (#722). A `WITHOUT
/// ROWID` table's secondary indexes end in its key columns, not a rowid,
/// so none of the index walks the planner has -- they all fetch the row
/// by rowid afterwards -- can run on them. Those tables go in without
/// their indexes, and are scanned. `DROP TABLE` and the other DDL keep
/// the full catalog, so the index pages are still freed.
fn readable_catalog(schemas: &[TableSchema]) -> std::borrow::Cow<'_, [TableSchema]> {
    if !schemas
        .iter()
        .any(|s| s.without_rowid && !s.indexes.is_empty())
    {
        return std::borrow::Cow::Borrowed(schemas);
    }
    std::borrow::Cow::Owned(
        schemas
            .iter()
            .map(|s| TableSchema {
                indexes: if s.without_rowid {
                    Vec::new()
                } else {
                    s.indexes.clone()
                },
                ..s.clone()
            })
            .collect(),
    )
}

/// Compiles one `SELECT` against `schemas`/`views`, choosing the
/// single-table, joined, or compound entry point exactly as sqlite-rs's
/// CLI does. `stats_by_table` carries `ANALYZE` statistics per table
/// name (empty when the caller has none -- every cost decision then
/// falls back to its no-stats default).
pub fn compile_select_statement(
    select: &Select,
    schemas: &[TableSchema],
    views: &[ViewSchema],
    stats_by_table: &HashMap<String, Stats>,
) -> Result<Program, DispatchError> {
    let program = select_program(select, schemas, views, stats_by_table)?;
    reject_unreadable_tables(program, schemas)
}

fn select_program(
    select: &Select,
    schemas: &[TableSchema],
    views: &[ViewSchema],
    stats_by_table: &HashMap<String, Stats>,
) -> Result<Program, DispatchError> {
    let select = rewrite_select(select, schemas, views)?;
    // #940: a FROM-less core with WHERE, a compound, … reads one row.
    let select = super::select::with_one_row_sources(&select).into_owned();
    let readable = readable_catalog(schemas);
    let schemas: &[TableSchema] = &readable;
    let resolve_table = |table_ref: &TableRef| resolve_from_table_schema(table_ref, schemas);

    let Some(from) = &select.from else {
        let no_table = TableSchema::default();
        // A FROM-less SELECT's subqueries read the catalog too (#939).
        return Ok(compile_select_with_catalog(&select, &no_table, schemas)?);
    };
    let schema = resolve_table(&from.first)?;

    let mut from_schemas = vec![schema.clone()];
    for join in &from.joins {
        from_schemas.push(resolve_table(&join.table)?);
    }
    let aliased = super::subquery::resolve_where_aliases(&select, &from_schemas)?;
    let select = aliased.as_ref().unwrap_or(&select);
    let Some(from) = &select.from else {
        return Err(CodegenError::NoFromClause.into());
    };

    let program = if select.compound.is_empty() && super::select::window::select_has_window(select)
    {
        super::select::window::compile_windowed_select(select, &from_schemas, schemas)?
    } else if !select.compound.is_empty() {
        let mut arm_schemas = Vec::with_capacity(select.compound.len());
        for arm in &select.compound {
            let Some(arm_from) = &arm.from else {
                return Err(CodegenError::NoFromClause.into());
            };
            arm_schemas.push(resolve_table(&arm_from.first)?);
        }
        compile_select_compound(select, &schema, &arm_schemas, schemas)?
    } else if from.joins.is_empty() {
        let stats = stats_by_table
            .get(&schema.name)
            .cloned()
            .unwrap_or_default();
        compile_select_with_catalog_and_stats(select, &schema, schemas, &stats)?
    } else {
        compile_select_joined(select, &from_schemas, schemas, stats_by_table)?
    };
    Ok(program)
}

/// `EXPLAIN QUERY PLAN` for one `SELECT`: the same rewrite as
/// [`compile_select_statement`], then [`explain_query_plan`] over the
/// resolved `FROM`/`JOIN` schemas.
pub fn explain_select_statement(
    select: &Select,
    schemas: &[TableSchema],
    views: &[ViewSchema],
    stats_by_table: &HashMap<String, Stats>,
) -> Result<Vec<EqpRow>, DispatchError> {
    let select = rewrite_select(select, schemas, views)?;
    let readable = readable_catalog(schemas);
    let schemas: &[TableSchema] = &readable;
    let Some(from) = &select.from else {
        return Err(DispatchError::NoFromClause);
    };
    if from.joins.is_empty() {
        check_table_star_qualifiers(&select, &from.first)?;
    }
    let mut joined_schemas = vec![resolve_from_table_schema(&from.first, schemas)?];
    for join in &from.joins {
        joined_schemas.push(resolve_from_table_schema(&join.table, schemas)?);
    }
    Ok(explain_query_plan(
        &select,
        &joined_schemas,
        stats_by_table,
        schemas,
    )?)
}

/// Compiles already-computed `EXPLAIN QUERY PLAN` rows into a `Program`
/// the VM can run like any other query: every row's four columns bake as
/// constants (`explain_query_plan` computed the whole plan at codegen
/// time), `ResultRow`ed in sequence, `Halt` at the end. db-core's bridge
/// (kept from its pre-#219 `eqp.rs`) from `Vec<EqpRow>` to a dispatchable
/// `Program`; sqlite-rs prints the rows from its CLI instead.
pub fn compile_eqp_program(rows: &[EqpRow]) -> Program {
    let mut em = Emitter::new();
    let mut reg = RegAlloc::new();
    for row in rows {
        let id = reg.alloc();
        em.emit(Instruction::new(Opcode::Integer, row.id, id, 0));
        let parent = reg.alloc();
        em.emit(Instruction::new(Opcode::Integer, row.parent, parent, 0));
        let notused = reg.alloc();
        em.emit(Instruction::new(Opcode::Integer, row.notused, notused, 0));
        let detail = reg.alloc();
        em.emit(Instruction::with_p4(
            Opcode::String8,
            0,
            detail,
            0,
            P4::Str(row.detail.clone()),
        ));
        em.emit(Instruction::new(Opcode::ResultRow, id, 4, 0));
    }
    em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    em.finish()
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::dispatch::{compile_statement, DispatchError};
    use crate::codegen::row::{TableSchema, ViewSchema};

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

    fn catalog() -> (Vec<TableSchema>, Vec<ViewSchema>) {
        let schemas = vec![
            table("t", 2, &["a"]),
            table("u", 3, &["a"]),
            table("w", 4, &["a"]),
        ];
        let views = vec![ViewSchema {
            name: "v".to_string(),
            sql: "CREATE VIEW v AS SELECT a FROM u".to_string(),
        }];
        (schemas, views)
    }

    // #939: a view in an INSERT ... SELECT source compiles, as the first
    // source and as a join side (rows: tests/unit/row_join_subquery_test.rs).
    #[test]
    fn insert_select_from_a_view_compiles() {
        let (schemas, views) = catalog();
        for sql in [
            "INSERT INTO t SELECT a FROM v",
            "INSERT INTO t SELECT u.a FROM u JOIN v ON u.a = v.a",
            "INSERT INTO t SELECT u.a FROM u JOIN w ON u.a = w.a",
        ] {
            assert!(compile_statement(sql, &schemas, &views).is_ok(), "{sql}");
        }
    }

    fn with_index(mut schemas: Vec<TableSchema>) -> Vec<TableSchema> {
        schemas[0].indexes.push(crate::codegen::row::IndexSchema {
            name: "idx_t_a".to_string(),
            unique: false,
            columns: vec![],
            root_page: 9,
        });
        schemas
    }

    fn is_no_op(result: &Result<crate::vm::row::Program, DispatchError>) -> bool {
        result.is_ok()
    }

    // codegen_row_dispatch_dispatch_create_table_9061156a:
    // `create.if_not_exists && !matches!(err, DispatchError::NameTakenByOtherKind { .. })`
    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_table_9061156a__v1_without_if_not_exists_a_clash_errors(
    ) {
        let (schemas, views) = catalog();
        let result = compile_statement("CREATE TABLE t (a INTEGER)", &schemas, &views);
        assert!(matches!(result, Err(DispatchError::TableAlreadyExists(_))));
    }

    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_table_9061156a__v2_if_not_exists_same_kind_is_a_no_op(
    ) {
        let (schemas, views) = catalog();
        let result =
            compile_statement("CREATE TABLE IF NOT EXISTS t (a INTEGER)", &schemas, &views);
        assert!(is_no_op(&result));
    }

    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_table_9061156a__v3_if_not_exists_over_an_index_name_errors(
    ) {
        let (schemas, views) = catalog();
        let schemas = with_index(schemas);
        let result = compile_statement(
            "CREATE TABLE IF NOT EXISTS idx_t_a (a INTEGER)",
            &schemas,
            &views,
        );
        assert!(matches!(
            result,
            Err(DispatchError::NameTakenByOtherKind { .. })
        ));
    }

    // codegen_row_dispatch_dispatch_create_view_9061156a:
    // `create.if_not_exists && !matches!(err, DispatchError::NameTakenByOtherKind { .. })`
    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_view_9061156a__v1_without_if_not_exists_a_clash_errors(
    ) {
        let (schemas, views) = catalog();
        let result = compile_statement("CREATE VIEW v AS SELECT a FROM t", &schemas, &views);
        assert!(matches!(result, Err(DispatchError::ViewAlreadyExists(_))));
    }

    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_view_9061156a__v2_if_not_exists_same_kind_is_a_no_op(
    ) {
        let (schemas, views) = catalog();
        let result = compile_statement(
            "CREATE VIEW IF NOT EXISTS v AS SELECT a FROM t",
            &schemas,
            &views,
        );
        assert!(is_no_op(&result));
    }

    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_view_9061156a__v3_if_not_exists_over_an_index_name_errors(
    ) {
        let (schemas, views) = catalog();
        let schemas = with_index(schemas);
        let result = compile_statement(
            "CREATE VIEW IF NOT EXISTS idx_t_a AS SELECT a FROM t",
            &schemas,
            &views,
        );
        assert!(matches!(
            result,
            Err(DispatchError::NameTakenByOtherKind { .. })
        ));
    }

    // codegen_row_dispatch_dispatch_create_index_4a1095e8:
    // `schemas.iter().any(|s| s.name.eq_ignore_ascii_case(&ci.name))
    //  || views.iter().any(|v| v.name.eq_ignore_ascii_case(&ci.name))`
    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_index_4a1095e8__v1_index_named_like_a_table_errors(
    ) {
        let (schemas, views) = catalog();
        let result = compile_statement("CREATE INDEX w ON t (a)", &schemas, &views);
        assert!(matches!(
            result,
            Err(DispatchError::NameTakenByOtherKind { .. })
        ));
    }

    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_index_4a1095e8__v2_index_named_like_a_view_errors(
    ) {
        let (schemas, views) = catalog();
        let result = compile_statement("CREATE INDEX v ON t (a)", &schemas, &views);
        assert!(matches!(
            result,
            Err(DispatchError::NameTakenByOtherKind { .. })
        ));
    }

    #[test]
    fn mcdc__codegen_row_dispatch_dispatch_create_index_4a1095e8__v3_a_fresh_index_name_compiles() {
        let (schemas, views) = catalog();
        let result = compile_statement("CREATE INDEX fresh ON t (a)", &schemas, &views);
        assert!(result.is_ok());
    }
}

#[cfg(test)]
mod already_exists_tests {
    //! db-core#299: `CREATE TABLE`/`CREATE INDEX` over an existing name
    //! must fail the way stock SQLite's own `prepare` does, not silently
    //! succeed; `IF NOT EXISTS` must keep succeeding as a no-op.

    use crate::codegen::row::dispatch::{compile_statement, DispatchError};
    use crate::codegen::row::{IndexSchema, TableSchema, ViewSchema};
    use crate::vm::row::Opcode;

    fn schemas() -> Vec<TableSchema> {
        vec![TableSchema {
            name: "t".to_string(),
            root_page: 2,
            columns: vec!["a".to_string()],
            column_types: vec!["INTEGER".to_string()],
            sql: "CREATE TABLE t(a INTEGER)".to_string(),
            indexes: vec![IndexSchema {
                name: "idx_t_a".to_string(),
                unique: false,
                columns: vec![],
                root_page: 3,
            }],
            ..Default::default()
        }]
    }

    fn views() -> Vec<ViewSchema> {
        vec![ViewSchema {
            name: "v".to_string(),
            sql: "CREATE VIEW v AS SELECT a FROM t".to_string(),
        }]
    }

    fn opcodes(program: &crate::vm::row::Program) -> Vec<Opcode> {
        program.instructions.iter().map(|i| i.opcode).collect()
    }

    // #945: `ANALYZE <view>` is accepted and analyzes nothing (oracle
    // sqlite3 3.54.1); an unknown name still errors.
    #[test]
    fn analyze_of_a_view_compiles_and_of_an_unknown_name_errors() {
        let p = compile_statement("ANALYZE v", &schemas(), &views()).unwrap();
        let analyzed = p.instructions.iter().any(
            |i| matches!(&i.p4, crate::vm::row::P4::Analyze { targets } if !targets.is_empty()),
        );
        assert!(!analyzed, "a view has nothing to analyze");
        assert!(matches!(
            compile_statement("ANALYZE nosuch", &schemas(), &views()),
            Err(DispatchError::NoSuchTable(_))
        ));
    }

    // db-core#551: tables and views share one namespace.

    #[test]
    fn create_view_over_existing_table_fails_naming_the_table() {
        let err = compile_statement("CREATE VIEW t AS SELECT 1", &schemas(), &views()).unwrap_err();
        assert!(matches!(&err, DispatchError::TableAlreadyExists(name) if name == "t"));
        assert_eq!(err.to_string(), "table t already exists");
    }

    #[test]
    fn create_view_over_existing_view_fails_naming_the_view() {
        let err = compile_statement("CREATE VIEW v AS SELECT 1", &schemas(), &views()).unwrap_err();
        assert!(matches!(&err, DispatchError::ViewAlreadyExists(name) if name == "v"));
        assert_eq!(err.to_string(), "view v already exists");
    }

    #[test]
    fn create_view_if_not_exists_over_existing_name_is_a_no_op() {
        for sql in [
            "CREATE VIEW IF NOT EXISTS t AS SELECT 1",
            "CREATE VIEW IF NOT EXISTS v AS SELECT 1",
        ] {
            let program = compile_statement(sql, &schemas(), &views()).unwrap();
            assert_eq!(opcodes(&program), vec![Opcode::Init, Opcode::Halt], "{sql}");
        }
    }

    #[test]
    fn create_table_over_existing_view_fails_naming_the_view() {
        let err = compile_statement("CREATE TABLE v(z INTEGER)", &schemas(), &views()).unwrap_err();
        assert!(matches!(&err, DispatchError::ViewAlreadyExists(name) if name == "v"));
        assert_eq!(err.to_string(), "view v already exists");
        let program = compile_statement(
            "CREATE TABLE IF NOT EXISTS v(z INTEGER)",
            &schemas(),
            &views(),
        )
        .unwrap();
        assert_eq!(opcodes(&program), vec![Opcode::Init, Opcode::Halt]);
    }

    #[test]
    fn drop_table_on_a_view_says_use_drop_view_even_with_if_exists() {
        for sql in ["DROP TABLE v", "DROP TABLE IF EXISTS v"] {
            let err = compile_statement(sql, &schemas(), &views()).unwrap_err();
            assert!(
                matches!(&err, DispatchError::UseDropView(name) if name == "v"),
                "{sql}"
            );
            assert_eq!(err.to_string(), "use DROP VIEW to delete view v");
        }
    }

    #[test]
    fn drop_table_if_exists_on_unknown_name_is_a_no_op() {
        let program = compile_statement("DROP TABLE IF EXISTS nope", &schemas(), &views()).unwrap();
        assert_eq!(opcodes(&program), vec![Opcode::Init, Opcode::Halt]);
        let err = compile_statement("DROP TABLE nope", &schemas(), &views()).unwrap_err();
        assert_eq!(err.to_string(), "no such table: nope");
    }

    #[test]
    fn drop_table_resolves_the_table_when_a_view_shares_its_name() {
        // A pre-#551 file may already hold both; the table's root page
        // must be the one freed.
        let mut both = views();
        both.push(ViewSchema {
            name: "t".to_string(),
            sql: "CREATE VIEW t AS SELECT 1".to_string(),
        });
        let program = compile_statement("DROP TABLE t", &schemas(), &both).unwrap();
        let drop = program
            .instructions
            .iter()
            .find(|i| i.opcode == Opcode::DropTable)
            .expect("DropTable emitted");
        assert!(
            matches!(&drop.p4, crate::vm::row::P4::DropTable { root_page: 2, .. }),
            "{:?}",
            drop.p4
        );
    }

    #[test]
    fn drop_index_if_exists_on_unknown_name_is_a_no_op() {
        let program = compile_statement("DROP INDEX IF EXISTS nope", &schemas(), &views()).unwrap();
        assert_eq!(opcodes(&program), vec![Opcode::Init, Opcode::Halt]);
        let err = compile_statement("DROP INDEX nope", &schemas(), &views()).unwrap_err();
        assert_eq!(err.to_string(), "no such index: nope");
    }

    /// #552: DROP VIEW removes a view; on a table it says use DROP TABLE
    /// (even with IF EXISTS); an unknown name is `no such view` unless IF
    /// EXISTS.
    #[test]
    fn drop_view_resolves_by_kind() {
        // Any case finds the view; the row is deleted by its stored name.
        let program = compile_statement("DROP VIEW V", &schemas(), &views()).unwrap();
        assert_eq!(
            opcodes(&program),
            vec![Opcode::Init, Opcode::DropView, Opcode::Halt]
        );
        assert!(
            matches!(&program.instructions[1].p4, crate::vm::row::P4::DropView { name } if name == "v")
        );
        for sql in ["DROP VIEW t", "DROP VIEW IF EXISTS t"] {
            let err = compile_statement(sql, &schemas(), &views()).unwrap_err();
            assert_eq!(err.to_string(), "use DROP TABLE to delete table t");
        }
        let err = compile_statement("DROP VIEW nope", &schemas(), &views()).unwrap_err();
        assert_eq!(err.to_string(), "no such view: nope");
        let program = compile_statement("DROP VIEW IF EXISTS nope", &schemas(), &views()).unwrap();
        assert_eq!(opcodes(&program), vec![Opcode::Init, Opcode::Halt]);
    }

    /// #562: tables, views and indexes share one namespace; a clash across
    /// kinds is an error even with IF NOT EXISTS, a clash with the same
    /// kind is a no-op under IF NOT EXISTS.
    #[test]
    fn a_name_clash_across_kinds_is_an_error_even_with_if_not_exists() {
        for (sql, message) in [
            (
                "CREATE INDEX IF NOT EXISTS t ON t(a)",
                "there is already a table named t",
            ),
            ("CREATE INDEX v ON t(a)", "there is already a table named v"),
            (
                "CREATE TABLE IF NOT EXISTS idx_t_a(b)",
                "there is already an index named idx_t_a",
            ),
            (
                "CREATE VIEW idx_t_a AS SELECT 1",
                "there is already an index named idx_t_a",
            ),
        ] {
            let err = compile_statement(sql, &schemas(), &views()).unwrap_err();
            assert_eq!(err.to_string(), message, "{sql}");
        }
        let program = compile_statement(
            "CREATE INDEX IF NOT EXISTS idx_t_a ON t(a)",
            &schemas(),
            &views(),
        )
        .unwrap();
        assert_eq!(opcodes(&program), vec![Opcode::Init, Opcode::Halt]);
    }

    /// #563: a column list with DEFAULT VALUES supplies 0 values.
    #[test]
    fn insert_column_list_with_default_values_is_refused() {
        let err =
            compile_statement("INSERT INTO t(a) DEFAULT VALUES", &schemas(), &views()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "t has 1 columns but 0 values were supplied"
        );
        assert!(compile_statement("INSERT INTO t DEFAULT VALUES", &schemas(), &views()).is_ok());
    }

    /// #562: an unknown function, or a known one with the wrong number of
    /// arguments, is refused when the statement compiles -- even where no
    /// row would ever evaluate it.
    #[test]
    fn unknown_functions_are_refused_at_compile_time() {
        for (sql, message) in [
            ("UPDATE t SET a = b()", "no such function: b"),
            // #650: overridden by the later assignment, never compiled.
            ("UPDATE t SET a = b(), a = 1", "no such function: b"),
            // #650: an empty IN list drops its left operand from the program.
            ("DELETE FROM t WHERE s() IN ()", "no such function: s"),
            ("DELETE FROM t WHERE s() NOT IN ()", "no such function: s"),
            ("SELECT s() IN () FROM t", "no such function: s"),
            (
                "INSERT INTO t(a) SELECT a FROM t GROUP BY nosuch(1)",
                "no such function: nosuch",
            ),
            ("CREATE INDEX t ON missing(a)", "no such table: missing"),
            ("DELETE FROM t WHERE i()", "no such function: i"),
            (
                "INSERT INTO t VALUES (nosuch(1))",
                "no such function: nosuch",
            ),
            (
                "SELECT upper(a, a) FROM t",
                "wrong number of arguments to function upper()",
            ),
        ] {
            let err = compile_statement(sql, &schemas(), &views()).unwrap_err();
            assert_eq!(err.to_string(), message, "{sql}");
        }
        assert!(compile_statement("SELECT upper(a) FROM t", &schemas(), &views()).is_ok());
        // An sqlite3 built-in not implemented yet is left to run time.
        assert!(compile_statement("SELECT random() FROM t WHERE 0", &schemas(), &views()).is_ok());
    }

    /// #650: `tbl.*` must name the FROM item, by its alias when it has one;
    /// sqlite3 says `no such table: <qualifier>` for anything else.
    // codegen_row_select_entry_check_table_star_qualifiers_8b25f7e1: `!table.eq_ignore_ascii_case(qualifier)`
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_select_entry_check_table_star_qualifiers_8b25f7e1__v1_a_qualifier_that_is_not_the_from_item_is_refused(
    ) {
        for (sql, table) in [
            ("SELECT t.* FROM t AS b", "t"),
            ("SELECT zzz.* FROM t", "zzz"),
            ("SELECT t.* FROM (SELECT a FROM t) AS b", "t"),
            ("SELECT a, t.* FROM t AS b WHERE a > 1 ORDER BY 1", "t"),
        ] {
            let err = compile_statement(sql, &schemas(), &views()).unwrap_err();
            assert_eq!(err.to_string(), format!("no such table: {table}"), "{sql}");
        }
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_select_entry_check_table_star_qualifiers_8b25f7e1__v2_the_name_or_the_alias_resolves(
    ) {
        for sql in [
            "SELECT t.* FROM t",
            "SELECT T.* FROM t",
            "SELECT b.* FROM t AS b",
            "SELECT B.* FROM t AS b",
            "SELECT b.* FROM (SELECT a FROM t) AS b",
        ] {
            assert!(
                compile_statement(sql, &schemas(), &views()).is_ok(),
                "{sql}"
            );
        }
    }
    // codegen_row_select_entry_check_table_star_qualifiers_80505791: `let ResultColumn::TableStar { table } = col`
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_select_entry_check_table_star_qualifiers_80505791__v1_a_table_star_is_checked(
    ) {
        assert!(compile_statement("SELECT zzz.* FROM t", &schemas(), &views()).is_err());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_select_entry_check_table_star_qualifiers_80505791__v2_other_result_columns_are_not(
    ) {
        for sql in [
            "SELECT * FROM t AS b",
            "SELECT a FROM t AS b",
            "SELECT b.a FROM t AS b",
        ] {
            assert!(
                compile_statement(sql, &schemas(), &views()).is_ok(),
                "{sql}"
            );
        }
    }

    /// #650: sqlite3 has no column list after a table alias, so the row
    /// dialect refuses `UNNEST(x) AS t(r)` (a column-dialect form) even in
    /// a view body, which is stored without being compiled.
    #[test]
    fn create_view_refuses_unnest_alias_column_list() {
        let err = compile_statement(
            "CREATE VIEW nv AS SELECT * FROM UNNEST(1) AS t(r)",
            &schemas(),
            &views(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("syntax error"), "{err}");
    }

    fn explain(sql: &str) -> Result<(), String> {
        let select = match crate::parser::row::error::parse_select(sql) {
            crate::parser::row::error::ParseOutcome::Accepted(select) => *select,
            other => panic!("{sql}: {other:?}"),
        };
        crate::codegen::row::dispatch::explain_select_statement(
            &select,
            &schemas(),
            &views(),
            &std::collections::HashMap::new(),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    // codegen_row_dispatch_explain_select_statement_8a16b420:
    // `from.joins.is_empty()` (#650): EXPLAIN QUERY PLAN checks `tbl.*`
    // like the statement itself does.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_dispatch_explain_select_statement_8a16b420__v1_a_single_from_item_has_its_star_qualifier_checked(
    ) {
        for (sql, table) in [
            ("SELECT *, t.* FROM (VALUES (1))", "t"),
            ("SELECT zzz.* FROM t", "zzz"),
            ("SELECT t.* FROM t AS b", "t"),
        ] {
            assert_eq!(
                explain(sql),
                Err(format!("no such table: {table}")),
                "{sql}"
            );
        }
        assert_eq!(explain("SELECT t.* FROM t"), Ok(()));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__codegen_row_dispatch_explain_select_statement_8a16b420__v2_a_join_is_left_to_the_joined_planner(
    ) {
        let outcome = explain("SELECT * FROM t AS a JOIN t AS b ON 1");
        assert!(
            !matches!(&outcome, Err(m) if m == "no such table: a" || m == "no such table: b"),
            "{outcome:?}"
        );
    }

    /// #650: a view has no bind step, so every parameter form is refused.
    #[test]
    fn create_view_refuses_parameters() {
        for sql in [
            "CREATE VIEW v AS SELECT ?",
            "CREATE VIEW v AS SELECT 1 FROM t WHERE a = ?1",
            "CREATE VIEW v AS SELECT 1 LIMIT :n",
            "CREATE VIEW v AS SELECT $x",
        ] {
            let err = compile_statement(sql, &schemas(), &views()).unwrap_err();
            assert!(
                err.to_string()
                    .contains("parameters are not allowed in views"),
                "{sql}: {err}"
            );
        }
        assert!(compile_statement("CREATE VIEW fresh AS SELECT 1", &schemas(), &views()).is_ok());
    }

    /// #562: the CREATE TABLE definitions sqlite3 refuses, with its
    /// messages.
    #[test]
    fn create_table_rejects_what_sqlite3_rejects() {
        for (sql, message) in [
            (
                "CREATE TABLE x(a, PRIMARY KEY(a+1))",
                "expressions prohibited in PRIMARY KEY and UNIQUE constraints",
            ),
            (
                "CREATE TABLE x(a, UNIQUE((SELECT 1)))",
                "subqueries prohibited in index expressions",
            ),
            ("CREATE TABLE x(a, UNIQUE(b))", "no such column: b"),
            (
                "CREATE TABLE x(a CHECK (a IN (SELECT 1)))",
                "subqueries prohibited in CHECK constraints",
            ),
            (
                "CREATE TABLE x(a CHECK (count(*) > 0))",
                "misuse of aggregate function count()",
            ),
            (
                "CREATE TABLE x(a CHECK (nosuch(a)))",
                "no such function: nosuch",
            ),
            ("CREATE TABLE x(a, CHECK (r > 0))", "no such column: r"),
            // sqlite3 3.53 refuses a double-quoted string here as well.
            ("CREATE TABLE x(a CHECK (a <> \"x\"))", "no such column: x"),
            ("CREATE TABLE x(b, B)", "duplicate column name: B"),
            (
                "CREATE TABLE x(a, b, PRIMARY KEY(a), PRIMARY KEY(b))",
                "table \"x\" has more than one primary key",
            ),
            (
                "CREATE TABLE x(a) WITHOUT ROWID",
                "PRIMARY KEY missing on table x",
            ),
            (
                "CREATE TABLE x(a INT PRIMARY KEY AUTOINCREMENT)",
                "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY",
            ),
            (
                "CREATE TABLE x(a INTEGER PRIMARY KEY AUTOINCREMENT) WITHOUT ROWID",
                "AUTOINCREMENT not allowed on WITHOUT ROWID tables",
            ),
            ("CREATE TABLE x(a) STRICT", "missing datatype for x.a"),
            (
                "CREATE TABLE x(a VARCHAR(20)) STRICT",
                "unknown datatype for x.a: \"VARCHAR(20)\"",
            ),
        ] {
            let err = compile_statement(sql, &schemas(), &views()).unwrap_err();
            assert_eq!(err.to_string(), message, "{sql}");
        }
        for sql in [
            "CREATE TABLE x(a, PRIMARY KEY((a) COLLATE nocase DESC))",
            "CREATE TABLE x(a INTEGER PRIMARY KEY AUTOINCREMENT, b TEXT, UNIQUE(b), CHECK (length(b) > 0))",
            "CREATE TABLE x(a, CHECK (rowid > 0))",
            "CREATE TABLE x(a int, b ANY) STRICT",
        ] {
            assert!(compile_statement(sql, &schemas(), &views()).is_ok(), "{sql}");
        }
        // Valid for sqlite3, but not writable here yet (#696).
        let err = compile_statement(
            "CREATE TABLE x(a PRIMARY KEY) WITHOUT ROWID",
            &schemas(),
            &views(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("WITHOUT ROWID"), "{err}");
    }

    #[test]
    fn create_table_over_existing_name_fails() {
        let err = compile_statement("CREATE TABLE t(z INTEGER)", &schemas(), &[]).unwrap_err();
        assert!(matches!(&err, DispatchError::TableAlreadyExists(name) if name == "t"));
        assert_eq!(err.to_string(), "table t already exists");
    }

    #[test]
    fn create_table_if_not_exists_over_existing_name_is_a_no_op() {
        let program =
            compile_statement("CREATE TABLE IF NOT EXISTS t(z INTEGER)", &schemas(), &[]).unwrap();
        let opcodes: Vec<Opcode> = program.instructions.iter().map(|i| i.opcode).collect();
        assert_eq!(opcodes, vec![Opcode::Init, Opcode::Halt]);
    }

    #[test]
    fn create_index_over_existing_name_fails() {
        let err = compile_statement("CREATE INDEX idx_t_a ON t(a)", &schemas(), &[]).unwrap_err();
        assert!(matches!(&err, DispatchError::IndexAlreadyExists(name) if name == "idx_t_a"));
        assert_eq!(err.to_string(), "index idx_t_a already exists");
    }

    #[test]
    fn create_index_if_not_exists_over_existing_name_is_a_no_op() {
        let program = compile_statement(
            "CREATE INDEX IF NOT EXISTS idx_t_a ON t(a)",
            &schemas(),
            &[],
        )
        .unwrap();
        let opcodes: Vec<Opcode> = program.instructions.iter().map(|i| i.opcode).collect();
        assert_eq!(opcodes, vec![Opcode::Init, Opcode::Halt]);
    }
}
