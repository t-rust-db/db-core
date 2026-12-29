// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! The row [`Engine`]: a SQLite-format file driven through
//! `storage::row` (pager, b-tree, header) and `vm::row` (#295, ADR 0017).
//!
//! This is the glue that used to live only in sqlite-rs (`src/vdbe.rs` +
//! `src/vdbe/adapter.rs` + `src/planner.rs`): the ADR 0008 boundary
//! implementors in [`adapter`] hand the pager to the `Vm` as
//! `CursorFactory`/`Transaction`/`SchemaStorage`; [`stats`] reads
//! `sqlite_stat1` for the planner; this module owns the session -- one
//! shared pager, a cached catalog that DDL invalidates, and the autocommit
//! flag carried across statements so `BEGIN` in one call and `COMMIT` in a
//! later one see each other.
//!
//! `run_query` is parse -> compile -> execute per statement, nothing more:
//! no `.dot` commands, no `PRAGMA` query shortcuts, no shell rendering.
//! Those are client concerns (sqlite-rs's REPL keeps its own).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::codegen::row::dispatch::{compile_select_statement, explain_select_statement};
use crate::codegen::row::planner::Stats;
use crate::codegen::row::{
    compile_statement, leading_keywords, result_column_names, returning_column_names,
};
use crate::parser::ast::{ExprKind, Literal, Select};
use crate::parser::row::error::{parse_attach, parse_detach, parse_select, ParseOutcome};
use crate::parser::row::tokenizer::split_statements;
use crate::schema::{TableSchema, ViewSchema};
use crate::storage::row::btree::TableCursor;
use crate::storage::row::header::{DatabaseHeader, HEADER_LEN};
use crate::storage::row::pager::Pager;
use crate::storage::row::schema::read_schema_and_views;
use crate::storage::row::vfs::{AnyVfsFile, PageSource, UnixVfs, Vfs};
use crate::value::Value;
use crate::vm::row::{execute, explain, ConnectionState, Opcode, Program, Vm, OPFLAG_NCHANGE};

use super::{
    single_statement, Cell, ColumnInfo, Engine, EngineError, ErrorKind, FileStats, Mode, OpcodeRow,
    OpcodeSection, PlanRow, QueryResult, TableInfo,
};

pub mod adapter;
mod foreign_key;
mod read_only;
pub mod stats;
mod triggers;

use adapter::{BtreeSchemaStorage, PagerTransaction, StorageFactory};

type Catalog = (Vec<TableSchema>, Vec<ViewSchema>);

/// Journal mode of a database file made by [`RowEngine::create`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateJournal {
    /// Write-ahead log: what `PRAGMA journal_mode=WAL` leaves in the header.
    Wal,
    /// Rollback journal, deleted on commit (SQLite's default).
    Delete,
}

/// How [`RowEngine::create`] lays out a new database file (#915).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateOptions {
    /// Bytes per page: a power of two from 512 to 65536.
    pub page_size: u32,
    /// Journal mode written into the header.
    pub journal: CreateJournal,
    /// Bytes reserved at the end of every page (header byte 20), below
    /// `page_size`.
    pub reserved_bytes: u8,
}

impl Default for CreateOptions {
    fn default() -> Self {
        CreateOptions {
            page_size: crate::storage::row::header::DEFAULT_PAGE_SIZE,
            journal: CreateJournal::Delete,
            reserved_bytes: 0,
        }
    }
}

/// One open SQLite-format file.
pub struct RowEngine {
    path: PathBuf,
    header: DatabaseHeader,
    pager: Rc<RefCell<Pager>>,
    /// `None` after DDL until the next statement re-reads `sqlite_master`.
    catalog: RefCell<Option<Catalog>>,
    /// Carried across statements: outside `BEGIN ... COMMIT` every
    /// statement is its own transaction and flushes on a clean `Halt`.
    autocommit: bool,
    /// Carried across statements too: what `changes()`,
    /// `total_changes()` and `last_insert_rowid()` report (#651).
    connection: ConnectionState,
    /// The files `ATTACH` opened (#924, ADR 0043), in attach order: the
    /// first is database 2 (`main` is 0, `temp` 1).
    attached: Vec<(String, RowEngine)>,
    /// `PRAGMA foreign_keys` (#1065): off by default, as in sqlite3.
    foreign_keys: bool,
    /// The deferred keys the open transaction has broken, each with what
    /// it held before. `COMMIT` fails while one of them still is.
    deferred_keys: Vec<foreign_key::Watched>,
    /// `PRAGMA defer_foreign_keys` (#1065): every key is deferred until
    /// the transaction ends, which also turns this off.
    defer_foreign_keys: bool,
}

/// sqlite3's `SQLITE_MAX_ATTACHED` default.
const MAX_ATTACHED: usize = 10;

/// The database index of the `i`th attached file: sqlite3 numbers them
/// after `main` (0) and `temp` (1).
fn attached_index(i: usize) -> u32 {
    u32::try_from(i).map_or(u32::MAX, |i| i.saturating_add(2))
}

/// `stmt` with every bare `?` rewritten to `?N` in source order, `N` one
/// past the largest index seen so far (sqlite3's numbering). Codegen
/// numbers a bare `?` as it compiles it, and it compiles an `UPDATE`'s
/// `WHERE` before its `SET`, so `SET n = ? WHERE v = ?` bound the two
/// values the wrong way round.
fn number_anonymous_params(stmt: &str) -> String {
    use crate::parser::row::tokenizer::{Param, TokenKind, Tokenizer};
    let mut out = String::with_capacity(stmt.len());
    let mut copied = 0usize;
    let mut largest = 0u32;
    for token in Tokenizer::tokenize(stmt) {
        let TokenKind::Param(param) = &token.kind else {
            continue;
        };
        match **param {
            Param::Numbered(n) => largest = largest.max(n),
            Param::Anonymous => {
                let start = token.span.offset as usize;
                let end = start.saturating_add(token.span.len as usize);
                let (Some(before), true) = (stmt.get(copied..start), stmt.is_char_boundary(end))
                else {
                    continue;
                };
                largest = largest.saturating_add(1);
                out.push_str(before);
                out.push_str(&format!("?{largest}"));
                copied = end;
            }
            _ => {}
        }
    }
    out.push_str(stmt.get(copied..).unwrap_or_default());
    out
}

/// Binds `params` to `vm` for `program`, or does nothing for `None`. A
/// count that differs from the program's parameter count -- its highest
/// `Variable` slot -- is an error, before the program runs.
fn parameter_count(program: &Program) -> usize {
    program
        .instructions
        .iter()
        .filter(|i| i.opcode == Opcode::Variable)
        .map(|i| i.p1)
        .max()
        .map_or(0, |slot| usize::try_from(slot).unwrap_or(0))
}

fn bind_params(
    vm: &mut Vm,
    program: &Program,
    params: Option<&[Value]>,
) -> Result<(), EngineError> {
    let Some(params) = params else {
        return Ok(());
    };
    let expected = parameter_count(program);
    if expected != params.len() {
        return Err(EngineError::new(
            ErrorKind::Execute,
            format!(
                "the statement has {expected} parameter(s) but {} value(s) were supplied",
                params.len()
            ),
        ));
    }
    vm.bind_params(params.to_vec());
    Ok(())
}

/// The error of a parse that did not accept its statement.
fn outcome_error<T>(outcome: ParseOutcome<T>) -> EngineError {
    match outcome {
        ParseOutcome::Unsupported { message, span } => EngineError::new(
            ErrorKind::Unsupported,
            format!(
                "not yet supported (line {}, column {}): {message}",
                span.line, span.column
            ),
        ),
        ParseOutcome::Invalid { message, span } => EngineError::new(
            ErrorKind::Parse,
            format!(
                "syntax error (line {}, column {}): {message}",
                span.line, span.column
            ),
        ),
        ParseOutcome::Accepted(_) => EngineError::new(
            ErrorKind::Execute,
            "a parse that succeeded was reported as an error",
        ),
    }
}

impl std::fmt::Debug for RowEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowEngine")
            .field("path", &self.path)
            .field("page_size", &self.header.page_size)
            .field("page_count", &self.header.page_count)
            .field("autocommit", &self.autocommit)
            .finish_non_exhaustive()
    }
}

impl RowEngine {
    /// Creates the database file `path` and opens it (#915): an empty
    /// schema in the layout `options` asks for, then `schema` -- zero or
    /// more `;`-separated statements, typically `CREATE TABLE`/`CREATE
    /// INDEX` -- run against it. Fails with [`ErrorKind::Open`], leaving
    /// the file untouched, when `path` already exists or `options` is not
    /// a valid layout. When `schema` fails the new file is removed again.
    ///
    /// # Errors
    /// [`ErrorKind::Open`] for an existing file, invalid options or an
    /// I/O failure; the error of the first `schema` statement that fails.
    pub fn create(path: &Path, options: CreateOptions, schema: &str) -> Result<Self, EngineError> {
        let page_size = options.page_size;
        if !page_size.is_power_of_two() || !(512..=65536).contains(&page_size) {
            return Err(EngineError::new(
                ErrorKind::Open,
                format!("page size {page_size} is not a power of two from 512 to 65536"),
            ));
        }
        if u32::from(options.reserved_bytes) >= page_size {
            return Err(EngineError::new(
                ErrorKind::Open,
                format!(
                    "{} reserved bytes leave no usable bytes in a {page_size}-byte page",
                    options.reserved_bytes
                ),
            ));
        }
        let mut page1 = DatabaseHeader::new_empty_page1(page_size);
        if let Some(byte) = page1.get_mut(20) {
            *byte = options.reserved_bytes;
        }
        if options.reserved_bytes > 0 {
            // The empty schema leaf's cell content area ends where the
            // reserved tail starts, not at the end of the page.
            let content_start =
                u16::try_from(page_size.saturating_sub(u32::from(options.reserved_bytes)))
                    .unwrap_or(0);
            for (slot, byte) in page1
                .get_mut(HEADER_LEN + 5..HEADER_LEN + 7)
                .into_iter()
                .flatten()
                .zip(content_start.to_be_bytes())
            {
                *slot = byte;
            }
        }
        if options.journal == CreateJournal::Wal {
            for byte in page1.get_mut(18..20).into_iter().flatten() {
                *byte = 2;
            }
        }
        // `create_new` fails on an existing file without touching it.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| EngineError::new(ErrorKind::Open, format!("{}: {e}", path.display())))?;
        let written = std::io::Write::write_all(&mut file, &page1)
            .and_then(|()| file.sync_all())
            .map_err(|e| EngineError::new(ErrorKind::Open, format!("{}: {e}", path.display())));
        drop(file);
        let engine = written
            .and_then(|()| <Self as Engine>::open(path))
            .and_then(|mut engine| {
                if schema.trim().is_empty() {
                    return Ok(engine);
                }
                engine.run_query(schema)?;
                Ok(engine)
            });
        if engine.is_err() {
            std::fs::remove_file(path).ok();
            for suffix in ["-wal", "-shm", "-journal"] {
                std::fs::remove_file(format!("{}{suffix}", path.display())).ok();
            }
        }
        engine
    }

    /// Runs one statement with `?`/`?N` parameters bound to `params`
    /// (#915): a value is data, never SQL text, so a `'` or `;` in a text
    /// parameter cannot change the statement. `params` must hold exactly
    /// as many values as the statement has parameters (the highest `?N`),
    /// checked before anything runs.
    ///
    /// # Errors
    /// [`ErrorKind::Unsupported`] unless `sql` is exactly one statement;
    /// [`ErrorKind::Execute`] for a wrong parameter count; otherwise as
    /// [`Engine::run_query`].
    pub fn run_query_with(
        &mut self,
        sql: &str,
        params: &[Value],
    ) -> Result<QueryResult, EngineError> {
        let stmt = number_anonymous_params(&single_statement(sql)?);
        if let Some(result) = self.run_attach_detach(&stmt) {
            return result;
        }
        let catalog = self.connection_catalog()?;
        if let Some(result) = self.run_foreign_key_pragma(&stmt) {
            return result;
        }
        let result = if Self::is_select(&stmt) {
            let select = Self::parse_select_or_err(&stmt)?;
            self.run_select(&select, &stmt, &catalog, Some(params))?
        } else {
            let program = self.compile_one(&stmt, &catalog)?;
            self.run_statement(&stmt, &program, Some(params))?
        };
        if Self::is_schema_changing(&stmt) {
            *self.catalog.borrow_mut() = None;
        }
        Ok(result)
    }

    /// The 100-byte header as read at open time. Not refreshed after
    /// writes; `stats()` reports it as-is.
    #[must_use]
    pub fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    /// A read-only view of the pages this engine works on, including what
    /// the open transaction has written and not committed. For a caller
    /// that reads the schema itself (a shell's `.schema`), with
    /// [`Self::header`].
    #[must_use]
    pub fn page_source(&self) -> Rc<dyn PageSource> {
        Rc::clone(&self.pager) as Rc<dyn PageSource>
    }

    /// The file this engine was opened on.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn catalog(&self) -> Result<Catalog, EngineError> {
        if let Some(c) = self.catalog.borrow().as_ref() {
            return Ok(c.clone());
        }
        let loaded = {
            let borrowed = self.pager.borrow();
            let mut cursor = TableCursor::new(&*borrowed, &self.header, 1);
            read_schema_and_views(&mut cursor, self.header.text_encoding)
                .map_err(|e| EngineError::new(ErrorKind::Open, e))?
        };
        *self.catalog.borrow_mut() = Some(loaded.clone());
        Ok(loaded)
    }

    fn stats_by_table(&self, schemas: &[TableSchema]) -> HashMap<String, Stats> {
        let borrowed = self.pager.borrow();
        stats::load_stats(&*borrowed, &self.header, schemas)
    }

    /// The catalog a statement compiles against (#924, ADR 0043): `main`'s
    /// tables, then every attached file's under its bare name (so a bare
    /// name finds `main` first, then each file in attach order, sqlite3's
    /// search order) and again as `name.table`, each carrying its
    /// database index. An attached file's views are not listed: their
    /// bodies would resolve against `main`.
    fn connection_catalog(&self) -> Result<Catalog, EngineError> {
        let (mut schemas, views) = self.catalog()?;
        if self.attached.is_empty() {
            return Ok((schemas, views));
        }
        let mut qualified = Vec::new();
        for (i, (name, engine)) in self.attached.iter().enumerate() {
            for mut table in engine.catalog()?.0 {
                table.database = attached_index(i);
                qualified.push(TableSchema {
                    name: format!("{name}.{}", table.name),
                    ..table.clone()
                });
                schemas.push(table);
            }
        }
        schemas.extend(qualified);
        Ok((schemas, views))
    }

    /// [`Self::stats_by_table`] over `main` and every attached file, an
    /// attached table's stats under `name.table` and, unless `main` has a
    /// table of that name, its bare name.
    fn connection_stats(&self) -> Result<HashMap<String, Stats>, EngineError> {
        let mut stats = self.stats_by_table(&self.catalog()?.0);
        for (name, engine) in &self.attached {
            for (table, table_stats) in engine.stats_by_table(&engine.catalog()?.0) {
                stats.insert(format!("{name}.{table}"), table_stats.clone());
                stats.entry(table).or_insert(table_stats);
            }
        }
        Ok(stats)
    }

    /// `ATTACH [DATABASE] 'file' AS name` (#924, ADR 0043): opens `file`,
    /// creating an empty database when it does not exist, as sqlite3 does.
    fn attach(&mut self, stmt: &str) -> Result<(), EngineError> {
        let attach = match parse_attach(stmt) {
            ParseOutcome::Accepted(attach) => attach,
            other => return Err(outcome_error(other)),
        };
        let name = attach.name;
        let in_use = ["main", "temp"]
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&name))
            || self
                .attached
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(&name));
        if in_use {
            return Err(EngineError::new(
                ErrorKind::Execute,
                format!("database {name} is already in use"),
            ));
        }
        if self.attached.len() >= MAX_ATTACHED {
            return Err(EngineError::new(
                ErrorKind::Execute,
                format!("too many attached databases - max {MAX_ATTACHED}"),
            ));
        }
        let ExprKind::Literal(Literal::Str(file)) = attach.file.kind else {
            return Err(EngineError::new(
                ErrorKind::Unsupported,
                "ATTACH takes the file name as a string literal",
            ));
        };
        let path = Path::new(&file);
        let engine = if path.exists() {
            <Self as Engine>::open(path)
        } else {
            Self::create(path, CreateOptions::default(), "")
        }
        .map_err(|e| {
            EngineError::new(
                ErrorKind::Execute,
                format!("unable to open database: {file} ({e})"),
            )
        })?;
        self.attached.push((name, engine));
        Ok(())
    }

    /// `DETACH [DATABASE] name` (#924, ADR 0043). Refused inside a
    /// transaction, whose commit may still have to flush the file.
    fn detach(&mut self, stmt: &str) -> Result<(), EngineError> {
        let detach = match parse_detach(stmt) {
            ParseOutcome::Accepted(detach) => detach,
            other => return Err(outcome_error(other)),
        };
        let name = detach.name;
        if ["main", "temp"]
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&name))
        {
            return Err(EngineError::new(
                ErrorKind::Execute,
                format!("cannot detach database {name}"),
            ));
        }
        let Some(i) = self
            .attached
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case(&name))
        else {
            return Err(EngineError::new(
                ErrorKind::Execute,
                format!("no such database: {name}"),
            ));
        };
        if !self.autocommit {
            return Err(EngineError::new(
                ErrorKind::Execute,
                format!("database {name} is locked"),
            ));
        }
        self.attached.remove(i);
        Ok(())
    }

    /// Runs `stmt` when it is an `ATTACH` or `DETACH`, which change the
    /// connection rather than run a program; `None` for any other.
    fn run_attach_detach(&mut self, stmt: &str) -> Option<Result<QueryResult, EngineError>> {
        let result = match leading_keywords(stmt).first().map(String::as_str) {
            Some("ATTACH") => self.attach(stmt),
            Some("DETACH") => self.detach(stmt),
            _ => return None,
        };
        Some(result.map(|()| QueryResult::default()))
    }

    /// Every attached file's pager, in database order.
    fn attached_pagers(&self) -> impl Iterator<Item = &Rc<RefCell<Pager>>> {
        self.attached.iter().map(|(_, e)| &e.pager)
    }

    fn parse_select_or_err(sql: &str) -> Result<Select, EngineError> {
        match parse_select(sql) {
            ParseOutcome::Accepted(select) => Ok(*select),
            other => Err(outcome_error(other)),
        }
    }

    /// `SELECT`, or `WITH ...` that parses as one (a `WITH` can also
    /// lead an `INSERT`/`UPDATE`/`DELETE`). Decides whether a statement
    /// runs as a query, with sqlite3's column names (#596).
    fn is_select(stmt: &str) -> bool {
        match leading_keywords(stmt).first().map(String::as_str) {
            Some("SELECT") => true,
            Some("WITH") => matches!(parse_select(stmt), ParseOutcome::Accepted(_)),
            _ => false,
        }
    }

    /// Conservative catalog dirty flag: any `CREATE`/`DROP`/`ALTER`
    /// invalidates, even one that fails or is a no-op. `ANALYZE` is
    /// included too -- its first run in a session creates `sqlite_stat1`
    /// (`write_stat1`'s `ensure_sqlite_stat1_table`) via the same
    /// sqlite_master-writing path as `CREATE TABLE`, so the cached
    /// catalog must be invalidated the same way or `stats_by_table`'s
    /// `load_stats` keeps failing to find that table and every
    /// `ANALYZE`-driven cost decision (auto-index probe, index-vs-scan
    /// choice) stays silently switched off for the rest of the session.
    /// `ROLLBACK` counts as well: it undoes the DDL of its transaction, and
    /// the cache would keep the schema the transaction left behind (#650).
    fn is_schema_changing(stmt: &str) -> bool {
        let head = stmt.trim_start();
        ["CREATE", "DROP", "ALTER", "ANALYZE", "ROLLBACK"]
            .iter()
            .any(|kw| {
                head.get(..kw.len())
                    .is_some_and(|h| h.eq_ignore_ascii_case(kw))
            })
    }

    fn read_only_vm(&self) -> Vm {
        let source: Rc<dyn PageSource> = Rc::clone(&self.pager) as Rc<dyn PageSource>;
        let mut vm = Vm::new();
        vm.set_text_encoding(self.header.text_encoding);
        vm.set_connection_state(self.connection);
        let mut factory = StorageFactory::read_only(Rc::clone(&source), self.header);
        for (i, (_, engine)) in self.attached.iter().enumerate() {
            factory = factory.with_database(
                attached_index(i),
                Rc::clone(&engine.pager),
                None,
                engine.header,
            );
        }
        vm.set_cursor_factory(Box::new(factory));
        vm.set_transaction_hook(Box::new(PagerTransaction::read_only(source, self.header)));
        vm
    }

    fn writable_vm(&self) -> Vm {
        let pager = Rc::clone(&self.pager);
        let mut vm = Vm::new();
        vm.set_text_encoding(self.header.text_encoding);
        vm.set_autocommit(self.autocommit);
        vm.set_connection_state(self.connection);
        let mut factory =
            StorageFactory::writable(Rc::clone(&pager), Rc::clone(&pager), self.header);
        let mut transaction =
            PagerTransaction::writable(Rc::clone(&pager), Rc::clone(&pager), self.header);
        for (i, (_, engine)) in self.attached.iter().enumerate() {
            factory = factory.with_database(
                attached_index(i),
                Rc::clone(&engine.pager),
                Some(Rc::clone(&engine.pager)),
                engine.header,
            );
            transaction = transaction.with_attached(Rc::clone(&engine.pager));
        }
        vm.set_cursor_factory(Box::new(factory));
        vm.set_transaction_hook(Box::new(transaction));
        vm.set_schema_storage(Box::new(BtreeSchemaStorage::new(pager, self.header)));
        vm
    }

    /// Runs `select`, parsed from `sql`; the column labels are sqlite3's
    /// (#596, `codegen::row::names`).
    fn run_select(
        &self,
        select: &Select,
        sql: &str,
        catalog: &Catalog,
        params: Option<&[Value]>,
    ) -> Result<QueryResult, EngineError> {
        let (schemas, views) = catalog;
        let stats_by_table = self.connection_stats()?;
        let program = compile_select_statement(select, schemas, views, &stats_by_table)
            .map_err(|e| EngineError::new(ErrorKind::Compile, e))?;
        let columns = result_column_names(select, sql, schemas, views);
        self.execute_read_only(&program, columns, params)
    }

    /// Runs a read-only program compiled outside this crate: another query
    /// language's front end over the same storage and VM.
    ///
    /// The program reads what a `SELECT` on this engine reads, the open
    /// transaction and the attached databases included. The caller resolves
    /// table and index root pages against the current schema (read through
    /// [`Self::page_source`] and [`Self::header`]), and names one column per
    /// value of its `ResultRow`s.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unsupported`] when the program holds an opcode that can
    /// change a database, a schema or the transaction state;
    /// [`ErrorKind::Compile`] when a `ResultRow` does not have one value per
    /// column. Nothing runs in either case. [`ErrorKind::Execute`] when the
    /// program fails.
    pub fn run_program(
        &self,
        program: &Program,
        columns: Vec<String>,
    ) -> Result<QueryResult, EngineError> {
        for instruction in &program.instructions {
            if !read_only::is_read_only(instruction.opcode) {
                return Err(EngineError::new(
                    ErrorKind::Unsupported,
                    format!(
                        "{:?} is not allowed: only read-only programs run",
                        instruction.opcode
                    ),
                ));
            }
            if instruction.opcode == Opcode::ResultRow
                && usize::try_from(instruction.p2) != Ok(columns.len())
            {
                return Err(EngineError::new(
                    ErrorKind::Compile,
                    format!(
                        "the program returns {} value(s) a row for {} column name(s)",
                        instruction.p2,
                        columns.len()
                    ),
                ));
            }
        }
        self.execute_read_only(program, columns, None)
    }

    fn execute_read_only(
        &self,
        program: &Program,
        columns: Vec<String>,
        params: Option<&[Value]>,
    ) -> Result<QueryResult, EngineError> {
        let mut vm = self.read_only_vm();
        bind_params(&mut vm, program, params)?;
        let rows =
            execute(&mut vm, program).map_err(|e| EngineError::new(ErrorKind::Execute, e))?;
        Ok(QueryResult {
            columns,
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(Cell::from).collect())
                .collect(),
            #[cfg(feature = "vm-stream")]
            scope_report: None,
        })
    }

    /// One write/DDL/transaction statement on the shared pager. Outside an
    /// explicit transaction a clean `Halt` flushes the pager (every
    /// statement is its own transaction); inside `BEGIN ... COMMIT` the
    /// `AutoCommit` opcode flushes instead.
    fn run_statement(
        &mut self,
        stmt: &str,
        program: &Program,
        params: Option<&[Value]>,
    ) -> Result<QueryResult, EngineError> {
        let result = self.run_in_transaction(stmt, program, params);
        if self.autocommit {
            self.defer_foreign_keys = false;
        }
        result
    }

    fn run_in_transaction(
        &mut self,
        stmt: &str,
        program: &Program,
        params: Option<&[Value]>,
    ) -> Result<QueryResult, EngineError> {
        // A `COMMIT` that would leave a key broken does not run: the
        // transaction stays open.
        if program
            .instructions
            .iter()
            .any(|i| i.opcode == Opcode::AutoCommit && i.p2 != 0)
        {
            self.check_deferred_keys()?;
        }
        self.refuse_triggered(program)?;
        let guard = self.foreign_key_guard(stmt, program)?;
        let apart = match &guard {
            Some(guard) if guard.acts_between_rows() => self.row_programs(stmt)?,
            _ => None,
        };
        // The statement's own undo point, for a key it turns out to break.
        let snapshots: Vec<_> = if guard.is_some() {
            std::iter::once(&self.pager)
                .chain(self.attached_pagers())
                .map(|pager| pager.borrow().dirty_snapshot())
                .collect()
        } else {
            Vec::new()
        };
        let guard = match (apart, guard) {
            (Some(programs), Some(guard)) => {
                return self.run_rows_apart(guard, &programs, params, snapshots);
            }
            (_, guard) => guard,
        };
        let mut vm = self.writable_vm();
        if guard.as_ref().is_some_and(|g| g.needs_written_rows()) {
            vm.track_written();
        }
        bind_params(&mut vm, program, params)?;
        let executed = execute(&mut vm, program);
        let replaced: Vec<Vec<Cell>> = vm
            .replaced_rows()
            .iter()
            .map(|row| row.iter().cloned().map(Cell::from).collect())
            .collect();
        let moved = vm.moved_rows().to_vec();
        let rows = match executed {
            Ok(rows) => rows,
            Err(e) => {
                // A failed statement outside a transaction is undone as a
                // whole: rows it wrote before the error must not be flushed
                // by the next statement.
                if vm.autocommit() {
                    for pager in std::iter::once(&self.pager).chain(self.attached_pagers()) {
                        pager
                            .borrow_mut()
                            .rollback()
                            .map_err(|r| failed_rollback(&e, &r))?;
                    }
                }
                return Err(EngineError::new(ErrorKind::Execute, e));
            }
        };
        let mut deferred = Vec::new();
        let mut action_changes = 0i64;
        if let Some(guard) = guard {
            if Self::is_schema_changing(stmt) {
                *self.catalog.borrow_mut() = None;
            }
            let checked = self.check_foreign_keys(
                guard,
                vm.autocommit(),
                &replaced,
                moved,
                vm.written_rows(),
            );
            if let Err(e) = checked.map(|done| (action_changes, deferred) = done) {
                self.undo(vm.autocommit(), snapshots, &e)?;
                return Err(e);
            }
        }
        if vm.autocommit() {
            self.flush_all()?;
        }
        self.autocommit = vm.autocommit();
        self.defer_keys(deferred);
        // An INSERT/UPDATE/DELETE is a program with a counted write in it,
        // even one that changed no rows (#651).
        let counts_changes = program.instructions.iter().any(|i| {
            matches!(i.opcode, Opcode::Insert | Opcode::Update | Opcode::Delete)
                && i.p5 & OPFLAG_NCHANGE != 0
        });
        self.connection = vm.connection_state(counts_changes);
        self.connection.total_changes =
            self.connection.total_changes.saturating_add(action_changes);
        Ok(QueryResult {
            columns: Vec::new(),
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(Cell::from).collect())
                .collect(),
            #[cfg(feature = "vm-stream")]
            scope_report: None,
        })
    }

    /// Undoes a statement that failed after it wrote: the whole file when
    /// it is its own transaction, else back to `snapshots`.
    fn undo(
        &self,
        autocommit: bool,
        snapshots: Vec<HashMap<u32, Vec<u8>>>,
        cause: &EngineError,
    ) -> Result<(), EngineError> {
        for (pager, snapshot) in std::iter::once(&self.pager)
            .chain(self.attached_pagers())
            .zip(snapshots)
        {
            if autocommit {
                pager
                    .borrow_mut()
                    .rollback()
                    .map_err(|r| failed_rollback(cause, &r))?;
            } else {
                pager.borrow_mut().restore_dirty(snapshot);
            }
        }
        *self.catalog.borrow_mut() = None;
        Ok(())
    }

    /// Writes out a committed statement. One file at a time, `main` first
    /// (ADR 0043): each commit is atomic, the set is not.
    fn flush_all(&self) -> Result<(), EngineError> {
        for pager in std::iter::once(&self.pager).chain(self.attached_pagers()) {
            pager.borrow_mut().flush().map_err(|e| {
                EngineError::new(
                    ErrorKind::Execute,
                    format!("failed to flush pending writes on statement commit: {e}"),
                )
            })?;
        }
        Ok(())
    }

    /// This table's schema, or an error if no such table exists. Crate-
    /// internal: `engine::cross_mode`'s row→batch adapter needs the table's
    /// shape (root page, rowid alias) to scan it directly, without going
    /// through `vm::row` -- deliberately outside this module's tree (ADR
    /// 0000 §(c): the SQLite side never names `vm::batch`), so it takes
    /// only mode-agnostic types (`schema::TableSchema`) from here.
    #[cfg(any(feature = "vm-batch", test))]
    pub(crate) fn table_schema(&self, table: &str) -> Result<TableSchema, EngineError> {
        let (schemas, _views) = self.catalog()?;
        schemas
            .into_iter()
            .find(|t| t.name == table)
            .ok_or_else(|| EngineError::new(ErrorKind::Compile, format!("no such table: {table}")))
    }

    /// How many rows `table` holds, for a cross-mode `EXPLAIN` (#789): the
    /// row count `ANALYZE` recorded in `sqlite_stat1` when there is one
    /// (no scan), else an exact `COUNT(*)`.
    #[cfg(any(feature = "vm-batch", test))]
    pub(crate) fn table_row_count(&self, table: &str) -> Result<i64, EngineError> {
        let catalog = self.catalog()?;
        let analyzed = self
            .stats_by_table(&catalog.0)
            .get(table)
            .and_then(Stats::table_rows);
        if let Some(rows) = analyzed {
            return Ok(i64::try_from(rows).unwrap_or(i64::MAX));
        }
        let sql = format!("SELECT COUNT(*) FROM \"{}\"", table.replace('"', "\"\""));
        let select = Self::parse_select_or_err(&sql)?;
        match self
            .run_select(&select, &sql, &catalog, None)?
            .rows
            .first()
            .and_then(|r| r.first())
        {
            Some(Cell::Int(n)) => Ok(*n),
            other => Err(EngineError::new(
                ErrorKind::Execute,
                format!("COUNT(*) over `{table}` returned {other:?}, not an integer"),
            )),
        }
    }

    /// Runs `f` with this engine's shared pager and header -- the only
    /// storage access `engine::cross_mode`'s adapter needs for a read-only
    /// whole-table scan.
    #[cfg(any(feature = "vm-batch", test))]
    pub(crate) fn with_storage<T>(&self, f: impl FnOnce(&Pager, &DatabaseHeader) -> T) -> T {
        let pager = self.pager.borrow();
        f(&pager, &self.header)
    }

    fn compile_one(&self, stmt: &str, catalog: &Catalog) -> Result<Program, EngineError> {
        let (schemas, views) = catalog;
        if Self::is_select(stmt) {
            let select = Self::parse_select_or_err(stmt)?;
            let stats_by_table = self.connection_stats()?;
            compile_select_statement(&select, schemas, views, &stats_by_table)
                .map_err(|e| EngineError::new(ErrorKind::Compile, e))
        } else {
            compile_statement(stmt, schemas, views)
                .map_err(|e| EngineError::new(ErrorKind::Compile, e))
        }
    }
}

fn failed_rollback(cause: &dyn std::fmt::Display, error: &dyn std::fmt::Display) -> EngineError {
    EngineError::new(
        ErrorKind::Execute,
        format!("{cause}; rollback of the failed statement also failed: {error}"),
    )
}

/// Reads and parses the 100-byte database header, looping over short
/// reads (#1003): a `pread` that stops early must not leave the tail of
/// the header zeroed.
fn read_db_header(file: &AnyVfsFile) -> Result<DatabaseHeader, EngineError> {
    let mut header_buf = [0u8; HEADER_LEN];
    file.read_full(&mut header_buf, 0)
        .map_err(|e| EngineError::new(ErrorKind::Open, e))?;
    DatabaseHeader::parse(&header_buf).map_err(|e| EngineError::new(ErrorKind::Open, e))
}

impl Engine for RowEngine {
    fn open(path: &Path) -> Result<Self, EngineError> {
        let vfs = UnixVfs;
        let file: AnyVfsFile = vfs
            .open_read(path)
            .map_err(|e| EngineError::new(ErrorKind::Open, e))?
            .into();
        let header = read_db_header(&file)?;
        let pager = Pager::open(&vfs, path, header.page_size)
            .map_err(|e| EngineError::new(ErrorKind::Open, e))?;
        Ok(RowEngine {
            path: path.to_path_buf(),
            header,
            pager: Rc::new(RefCell::new(pager)),
            catalog: RefCell::new(None),
            autocommit: true,
            connection: ConnectionState::default(),
            attached: Vec::new(),
            foreign_keys: false,
            deferred_keys: Vec::new(),
            defer_foreign_keys: false,
        })
    }

    fn mode(&self) -> Mode {
        Mode::Row
    }

    fn run_query(&mut self, sql: &str) -> Result<QueryResult, EngineError> {
        let mut last = QueryResult::default();
        for stmt in split_statements(sql) {
            if let Some(result) = self.run_attach_detach(&stmt) {
                result?;
                continue;
            }
            if let Some(result) = self.run_foreign_key_pragma(&stmt) {
                let result = result?;
                if !result.is_empty() {
                    last = result;
                }
                continue;
            }
            let catalog = self.connection_catalog()?;
            let result = if Self::is_select(&stmt) {
                let select = Self::parse_select_or_err(&stmt)?;
                self.run_select(&select, &stmt, &catalog, None)?
            } else {
                let program = self.compile_one(&stmt, &catalog)?;
                let mut result = self.run_statement(&stmt, &program, None)?;
                if !result.rows.is_empty() {
                    result.columns = returning_column_names(&stmt, &catalog.0, &catalog.1);
                }
                result
            };
            if Self::is_schema_changing(&stmt) {
                *self.catalog.borrow_mut() = None;
            }
            if !result.is_empty() {
                last = result;
            }
        }
        Ok(last)
    }

    fn explain_plan(&self, sql: &str) -> Result<Vec<PlanRow>, EngineError> {
        let stmt = single_statement(sql)?;
        if !Self::is_select(&stmt) {
            return Err(EngineError::new(
                ErrorKind::Unsupported,
                "EXPLAIN QUERY PLAN is only available for SELECT",
            ));
        }
        let select = Self::parse_select_or_err(&stmt)?;
        let (schemas, views) = self.connection_catalog()?;
        let stats_by_table = self.connection_stats()?;
        let rows = explain_select_statement(&select, &schemas, &views, &stats_by_table)
            .map_err(|e| EngineError::new(ErrorKind::Compile, e))?;
        Ok(rows
            .into_iter()
            .map(|r| PlanRow {
                id: i64::from(r.id),
                parent: i64::from(r.parent),
                detail: r.detail,
            })
            .collect())
    }

    fn explain_opcodes(&self, sql: &str) -> Result<Vec<OpcodeSection>, EngineError> {
        let stmt = single_statement(sql)?;
        let catalog = self.connection_catalog()?;
        let program = self.compile_one(&stmt, &catalog)?;
        let rows = explain(&program)
            .into_iter()
            .map(|r| OpcodeRow {
                addr: r.addr,
                opcode: r.opcode.to_string(),
                operands: format!("{} {} {} {}", r.p1, r.p2, r.p3, r.p4),
                comment: r.comment,
                is_finalize: false,
            })
            .collect();
        Ok(vec![OpcodeSection {
            label: "main".to_string(),
            lane: "row",
            rows,
        }])
    }

    fn stats(&self) -> FileStats {
        FileStats::Row {
            page_size: self.header.page_size,
            page_count: self.header.page_count,
            freelist_pages: self.header.freelist_page_count,
        }
    }

    fn tables(&self) -> Result<Vec<TableInfo>, EngineError> {
        let (schemas, _views) = self.catalog()?;
        Ok(schemas
            .into_iter()
            .map(|t| TableInfo {
                name: t.name,
                columns: t
                    .columns
                    .into_iter()
                    .zip(t.column_types)
                    .map(|(name, type_name)| ColumnInfo { name, type_name })
                    .collect(),
            })
            .collect())
    }
}

#[cfg(test)]
mod header_tests {
    use super::read_db_header;
    use crate::storage::row::btree::test_minimal_db;
    use crate::storage::row::vfs::{AnyVfsFile, Vfs};
    use std::path::Path;

    /// #1003: the header is read whole even when every `pread` returns
    /// only a few bytes.
    #[test]
    fn the_header_read_loops_over_short_reads() {
        let (vfs, expected) = test_minimal_db(4096);
        vfs.set_max_read(7);
        let file: AnyVfsFile = vfs.open_read(Path::new("/test.db")).unwrap().into();
        let header = read_db_header(&file).unwrap();
        assert_eq!(header.page_size, expected.page_size);
    }
}

#[cfg(test)]
#[allow(non_snake_case, clippy::unwrap_used, clippy::unwrap_in_result)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`).

    use super::{CreateOptions, RowEngine};

    fn create_with_page_size(page_size: u32) -> Result<RowEngine, super::EngineError> {
        let path = std::env::temp_dir().join(format!(
            "db-core-create-mcdc-{}-{page_size}.db",
            std::process::id()
        ));
        std::fs::remove_file(&path).ok();
        let result = RowEngine::create(
            &path,
            CreateOptions {
                page_size,
                ..CreateOptions::default()
            },
            "",
        );
        std::fs::remove_file(&path).ok();
        result
    }

    #[test]
    fn mcdc__engine_row_create_4b191083__v1_a_power_of_two_in_range_is_a_valid_page_size() {
        assert!(create_with_page_size(2048).is_ok());
    }

    #[test]
    fn mcdc__engine_row_create_4b191083__v2_a_size_that_is_not_a_power_of_two_is_refused() {
        assert!(create_with_page_size(1000).is_err());
    }

    #[test]
    fn mcdc__engine_row_create_4b191083__v3_a_power_of_two_outside_the_range_is_refused() {
        assert!(create_with_page_size(256).is_err());
    }
}
