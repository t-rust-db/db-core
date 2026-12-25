//! Foreign keys for the row engine (#1065): `PRAGMA foreign_keys`,
//! `PRAGMA foreign_key_list`, `PRAGMA foreign_key_check`
//! ([`check`]), and immediate enforcement.
//!
//! A write statement is checked as a whole, which is how sqlite3 judges
//! `NO ACTION`: the rows that break a key are collected before and after
//! it runs, and the statement is undone when it added one. Rows that were
//! already orphaned do not block unrelated writes. Both passes scan the
//! child and parent tables, so a write to either costs O(rows). Where only
//! the parent is written and the child has a fitting index ([`lookup`]),
//! just the children of the keys that changed are read, through it.
//!
//! Referential actions (`CASCADE`, `SET NULL`, `SET DEFAULT`) run before
//! that check ([`actions`]). A row that `REPLACE` removes takes its
//! `ON DELETE` action even when the same key is written back, and leaves the
//! row written in its place alone. A key declared `DEFERRABLE INITIALLY
//! DEFERRED` that a statement inside a transaction breaks is judged again
//! at `COMMIT`, against the rows it held before that statement.
//! `defer_foreign_keys` does the same for every key. Unlike sqlite3,
//! turning it off does not drop what is still broken: that would commit
//! rows with no parent.

mod actions;
mod apart;
mod check;
mod lookup;

use crate::vm::row::RowMove;
use std::collections::{HashMap, HashSet};

use crate::codegen::row::stmt::insert::cached_create_table;
use crate::parser::ast::{
    ColumnConstraint, CreateTable, ForeignKeyAction, ForeignKeyClause, Pragma, TableConstraint,
    UpsertAction,
};
use crate::parser::row::error::{
    parse_delete, parse_insert, parse_pragma, parse_update, ParseOutcome,
};
use crate::parser::row::tokenizer::{Keyword, TokenKind, Tokenizer};
use crate::schema::{autoindexes, without_rowid_layout, TableSchema};
use crate::storage::row::record::decode_record;
use crate::value::{Collation, Value};
use crate::vm::row::{affinity_of, apply_affinity, Affinity, Opcode, Program, OPFLAG_P2ISREG, P4};

use actions::{is_action, Row};

use super::{attached_index, Cell, EngineError, ErrorKind, QueryResult, RowEngine};

/// One foreign key as declared on a child table.
struct Declared {
    columns: Vec<String>,
    clause: ForeignKeyClause,
}

/// A declared key resolved against its parent.
struct Key {
    child: String,
    child_columns: Vec<String>,
    parent: String,
    /// Empty when the parent table is gone.
    parent_columns: Vec<String>,
    comparisons: Vec<(Affinity, Collation)>,
    deferred: bool,
    on_delete: ForeignKeyAction,
    on_update: ForeignKeyAction,
    /// The statement, or an action it leads to, removes parent rows.
    parent_deleted: bool,
    /// The statement, or an action it leads to, rewrites parent rows.
    parent_updated: bool,
}

/// A key value as the parent column compares it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Part {
    Int(i64),
    Real(u64),
    Text(String),
    Blob(Vec<u8>),
}

#[derive(Default)]
struct State {
    /// Every key the parent holds.
    parents: HashSet<Vec<Part>>,
    /// Child keys that some parent row answers.
    referenced: HashSet<Vec<Part>>,
    /// Child keys with no parent row, and how many rows hold each.
    orphans: HashMap<Vec<Part>, usize>,
}

/// What a write statement must not break, taken before it runs.
pub(super) struct Guard {
    keys: Vec<Watched>,
}

pub(super) struct Watched {
    database: u32,
    key: Key,
    before: State,
    /// The parent's rows before the statement, for a key with an action
    /// the statement can call for.
    parent_rows: Option<Vec<Row>>,
    /// The parent is the table the statement writes and may delete rows
    /// of by `REPLACE`.
    replaceable: bool,
    /// The statement only writes the parent side and an index finds the
    /// children: `before` holds no child keys, and the children of the
    /// keys that disappear are looked up instead.
    lookup: Option<lookup::Lookup>,
    /// The statement may write an orphan key over itself, which leaves
    /// the state as it was and sqlite3 still refuses.
    rewrites: bool,
}

/// A row the actions of its own statement leave alone.
pub(super) struct Fresh {
    database: u32,
    table: String,
    identity: Vec<Cell>,
}

/// A table a statement writes, or an action it leads to would.
struct Written {
    database: u32,
    table: String,
    dropped: bool,
    deleted: bool,
    updated: bool,
}

fn failed(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorKind::Execute, message.into())
}

/// Whether `after` holds a row with no parent that `before` did not.
fn orphaned(before: &State, after: &State) -> bool {
    after
        .orphans
        .iter()
        .any(|(k, n)| before.orphans.get(k).is_none_or(|was| n > was))
}

fn constraint_failed() -> EngineError {
    failed("FOREIGN KEY constraint failed")
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The foreign keys `create` declares, in source order.
fn declared(create: &CreateTable) -> Vec<Declared> {
    let mut keys: Vec<Declared> = Vec::new();
    for column in &create.columns {
        for constraint in &column.constraints {
            match constraint {
                ColumnConstraint::References(clause) => keys.push(Declared {
                    columns: vec![column.name.clone()],
                    clause: clause.clone(),
                }),
                ColumnConstraint::Deferrable(deferrability) => {
                    if let Some(key) = keys.last_mut() {
                        key.clause.deferrable = Some(*deferrability);
                    }
                }
                _ => {}
            }
        }
    }
    for constraint in &create.constraints {
        if let TableConstraint::ForeignKey { columns, clause } = constraint {
            keys.push(Declared {
                columns: columns.clone(),
                clause: clause.clone(),
            });
        }
    }
    keys
}

/// Whether `sql` uses the `REPLACE` keyword.
fn says_replace(sql: &str) -> bool {
    Tokenizer::tokenize(sql)
        .iter()
        .any(|t| matches!(t.kind, TokenKind::Keyword(Keyword::REPLACE)))
}

/// The columns `stmt` assigns, when it is an `UPDATE`.
fn assigned_columns(stmt: &str) -> Option<Vec<String>> {
    let ParseOutcome::Accepted(update) = parse_update(stmt) else {
        return None;
    };
    Some(
        update
            .assignments
            .into_iter()
            .flat_map(|a| a.columns)
            .collect(),
    )
}

/// The columns the `DO UPDATE` clauses of an upsert assign.
fn upserted_columns(stmt: &str) -> Vec<String> {
    let ParseOutcome::Accepted(insert) = parse_insert(stmt) else {
        return Vec::new();
    };
    insert
        .upsert
        .into_iter()
        .filter_map(|clause| match clause.action {
            UpsertAction::DoUpdate { assignments, .. } => Some(assignments),
            UpsertAction::DoNothing => None,
        })
        .flatten()
        .flat_map(|a| a.columns)
        .collect()
}

/// Whether assigning `assigned` can change the `columns` of `table`.
fn assigns(table: &TableSchema, assigned: &[String], columns: &[String]) -> bool {
    assigned.iter().any(|name| {
        let rowid = ["rowid", "_rowid_", "oid"]
            .iter()
            .any(|r| name.eq_ignore_ascii_case(r))
            && column_index(table, name).is_none();
        columns.iter().any(|c| {
            c.eq_ignore_ascii_case(name)
                || rowid && column_index(table, c).is_some_and(|i| table.rowid_alias == Some(i))
        })
    })
}

/// Records that `table` has rows deleted or updated; whether that is new.
fn mark(
    written: &mut Vec<Written>,
    database: u32,
    table: &str,
    deleted: bool,
    updated: bool,
) -> bool {
    let found = written
        .iter_mut()
        .find(|w| w.database == database && w.table.eq_ignore_ascii_case(table));
    let Some(entry) = found else {
        written.push(Written {
            database,
            table: table.to_string(),
            dropped: false,
            deleted,
            updated,
        });
        return true;
    };
    let new = deleted && !entry.deleted || updated && !entry.updated;
    entry.deleted |= deleted;
    entry.updated |= updated;
    new
}

/// `table`'s declared keys; none when its DDL does not parse.
fn declared_on(table: &TableSchema) -> Vec<Declared> {
    cached_create_table(table)
        .map(|create| declared(&create))
        .unwrap_or_default()
}

fn column_index(table: &TableSchema, name: &str) -> Option<usize> {
    table
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(name))
}

/// The columns of `table`'s primary key; empty when it declares none.
fn primary_key(table: &TableSchema) -> Vec<String> {
    if let Some(alias) = table.rowid_alias.and_then(|i| table.columns.get(i)) {
        return vec![alias.clone()];
    }
    let Ok(create) = cached_create_table(table) else {
        return Vec::new();
    };
    for column in &create.columns {
        let is_key = column
            .constraints
            .iter()
            .any(|c| matches!(c, ColumnConstraint::PrimaryKey { .. }));
        if is_key {
            return vec![column.name.clone()];
        }
    }
    // A table-level key is the one auto index covering exactly its terms.
    for constraint in &create.constraints {
        if let TableConstraint::PrimaryKey(terms) = constraint {
            let count = terms.len();
            let only_primary = CreateTable {
                constraints: vec![TableConstraint::PrimaryKey(terms.clone())],
                columns: create
                    .columns
                    .iter()
                    .map(|c| {
                        let mut c = c.clone();
                        c.constraints.clear();
                        c
                    })
                    .collect(),
                ..(*create).clone()
            };
            if let Some(index) = autoindexes(&only_primary).into_iter().next() {
                if index.columns.len() == count {
                    return index.columns.into_iter().map(|c| c.name).collect();
                }
            }
        }
    }
    Vec::new()
}

/// Whether `columns` is a key of `table`: its rowid alias, its primary
/// key, or a unique index on exactly those columns under their own
/// collations.
fn is_parent_key(table: &TableSchema, columns: &[String]) -> bool {
    let same_set = |other: &[String]| {
        other.len() == columns.len()
            && columns
                .iter()
                .all(|c| other.iter().any(|o| o.eq_ignore_ascii_case(c)))
    };
    if same_set(&primary_key(table)) {
        return true;
    }
    table.indexes.iter().any(|index| {
        let names: Vec<String> = index.columns.iter().map(|c| c.name.clone()).collect();
        index.unique
            && same_set(&names)
            && index.columns.iter().all(|c| {
                column_index(table, &c.name)
                    .and_then(|i| table.column_collations.get(i))
                    .is_some_and(|declared| *declared == c.collation)
            })
    })
}

/// `declared` on `child`, resolved against `tables`. A missing parent or a
/// parent key that does not exist is an error, unless the statement is a
/// `DROP TABLE`, which only needs the rows that would be left behind.
fn resolve(
    child: &TableSchema,
    declared: &Declared,
    tables: &[TableSchema],
    database: &str,
    dropping: bool,
) -> Result<Option<Key>, EngineError> {
    let clause = &declared.clause;
    let Some(parent) = tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(&clause.table))
    else {
        if dropping {
            return Ok(None);
        }
        return Err(failed(format!(
            "no such table: {database}.{}",
            clause.table
        )));
    };
    let parent_columns = if clause.columns.is_empty() {
        primary_key(parent)
    } else {
        clause.columns.clone()
    };
    let comparisons: Vec<(Affinity, Collation)> = parent_columns
        .iter()
        .filter_map(|name| column_index(parent, name))
        .map(|i| {
            let declared_type = parent.column_types.get(i).map_or("", String::as_str);
            let collation = parent.column_collations.get(i).copied().unwrap_or_default();
            (affinity_of(declared_type), collation)
        })
        .collect();
    if parent_columns.len() != declared.columns.len()
        || comparisons.len() != parent_columns.len()
        || !is_parent_key(parent, &parent_columns)
    {
        if dropping {
            return Ok(None);
        }
        return Err(failed(format!(
            "foreign key mismatch - \"{}\" referencing \"{}\"",
            child.name, clause.table
        )));
    }
    Ok(Some(Key {
        child: child.name.clone(),
        child_columns: declared.columns.clone(),
        parent: parent.name.clone(),
        parent_columns,
        comparisons,
        deferred: clause
            .deferrable
            .is_some_and(|d| !d.not && d.initially_deferred == Some(true)),
        parent_deleted: false,
        parent_updated: false,
        on_delete: clause.on_delete.unwrap_or(ForeignKeyAction::NoAction),
        on_update: clause.on_update.unwrap_or(ForeignKeyAction::NoAction),
    }))
}

/// `cells` as a key, `None` when any of them is `NULL`.
fn key_of(cells: Vec<Cell>, comparisons: &[(Affinity, Collation)]) -> Option<Vec<Part>> {
    cells
        .into_iter()
        .zip(comparisons)
        .map(|(cell, (affinity, collation))| {
            let mut value = match cell {
                Cell::Null => return None,
                Cell::Int(i) => Value::Integer(i),
                Cell::Real(r) => Value::Real(r),
                Cell::Text(s) => Value::Text(s.into()),
                Cell::Blob(b) => Value::Blob(b.into()),
                other => return Some(Part::Text(format!("{other:?}"))),
            };
            apply_affinity(&mut value, *affinity);
            Some(match value {
                Value::Null => return None,
                Value::Integer(i) => Part::Int(i),
                Value::Real(r) => real_part(r),
                Value::Text(s) => Part::Text(match collation {
                    Collation::Binary => s.to_string(),
                    Collation::NoCase => s.to_ascii_lowercase(),
                    Collation::RTrim => s.trim_end_matches(' ').to_string(),
                }),
                Value::Blob(b) => Part::Blob(b.to_vec()),
            })
        })
        .collect()
}

/// A whole `REAL` equals the `INTEGER` of the same value.
fn real_part(r: f64) -> Part {
    let mut value = Value::Real(r);
    apply_affinity(&mut value, Affinity::Integer);
    match value {
        Value::Integer(i) => Part::Int(i),
        _ => Part::Real(r.to_bits()),
    }
}

impl Guard {
    /// Whether [`RowEngine::check_foreign_keys`] needs the written rows.
    pub(super) fn needs_written_rows(&self) -> bool {
        self.keys.iter().any(|w| w.rewrites)
    }
}

impl RowEngine {
    /// The keys of `columns` in every row of `table` that has no `NULL`.
    fn keys_in(
        &self,
        table: &str,
        columns: &[String],
        comparisons: &[(Affinity, Collation)],
    ) -> Result<Vec<Vec<Part>>, EngineError> {
        let list: Vec<String> = columns.iter().map(|c| quoted(c)).collect();
        let sql = format!("SELECT {} FROM {}", list.join(", "), quoted(table));
        let select = Self::parse_select_or_err(&sql)?;
        let catalog = self.catalog()?;
        Ok(self
            .run_select(&select, &sql, &catalog, None)?
            .rows
            .into_iter()
            .filter_map(|row| key_of(row, comparisons))
            .collect())
    }

    /// The row a `REPLACE` wrote into a table that the delete actions of
    /// the rows it removed reach. sqlite3 runs those before the row is in,
    /// so they leave it alone. Several rows of `VALUES` come here one at a
    /// time (see [`Self::run_rows_apart`]); several written at once, from a
    /// `SELECT` or a subquery, would depend on their order and are refused.
    fn fresh_row(
        &self,
        guard: &Guard,
        replaced: &[Vec<Cell>],
        written: &[(i64, std::rc::Rc<[u8]>)],
    ) -> Result<Option<Fresh>, EngineError> {
        if replaced.is_empty() {
            return Ok(None);
        }
        let reached = guard
            .keys
            .iter()
            .find(|w| w.rewrites && w.key.parent_deleted && is_action(w.key.on_delete));
        let Some((watched, engine)) = reached.and_then(|w| Some((w, self.database(w.database)?)))
        else {
            return Ok(None);
        };
        let [(rowid, record)] = written else {
            return Err(EngineError::new(
                ErrorKind::Unsupported,
                "REPLACE of several rows from a SELECT, a subquery or an upsert, into a table \
                 its own ON DELETE actions reach, is not yet supported while foreign_keys is on",
            ));
        };
        let (tables, _views) = engine.catalog()?;
        let Some(table) = tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(&watched.key.child))
        else {
            return Ok(None);
        };
        let identity = if table.without_rowid {
            // The key columns come first in the record, in key order.
            decode_record(record, engine.header.text_encoding)
                .map_err(|e| failed(e.to_string()))?
                .into_iter()
                .take(primary_key(table).len())
                .map(Cell::from)
                .collect()
        } else {
            vec![Cell::Int(*rowid)]
        };
        Ok(Some(Fresh {
            database: watched.database,
            table: table.name.clone(),
            identity,
        }))
    }

    /// The child key of `key` in each of the `written` records.
    fn written_keys(
        &self,
        key: &Key,
        written: &[(i64, std::rc::Rc<[u8]>)],
    ) -> Result<Vec<Vec<Part>>, EngineError> {
        let (tables, _views) = self.catalog()?;
        let Some(child) = tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(&key.child))
        else {
            return Ok(Vec::new());
        };
        let layout = without_rowid_layout(&child.sql);
        let mut keys = Vec::new();
        for (rowid, record) in written {
            let values = decode_record(record, self.header.text_encoding)
                .map_err(|e| failed(e.to_string()))?;
            let cells: Option<Vec<Cell>> = key
                .child_columns
                .iter()
                .map(|name| {
                    let i = column_index(child, name)?;
                    if child.rowid_alias == Some(i) && layout.is_none() {
                        return Some(Cell::Int(*rowid));
                    }
                    let at = match &layout {
                        Some(layout) => *layout.get(i)?,
                        None => i,
                    };
                    // A column added since the row was written is absent.
                    Some(values.get(at).cloned().map_or(Cell::Null, Cell::from))
                })
                .collect();
            keys.extend(cells.and_then(|c| key_of(c, &key.comparisons)));
        }
        Ok(keys)
    }

    /// Every key the parent of `key` holds.
    fn parent_keys(&self, key: &Key) -> Result<HashSet<Vec<Part>>, EngineError> {
        let (tables, _views) = self.catalog()?;
        if !tables
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case(&key.parent))
        {
            return Ok(HashSet::new());
        }
        Ok(self
            .keys_in(&key.parent, &key.parent_columns, &key.comparisons)?
            .into_iter()
            .collect())
    }

    fn key_state(&self, key: &Key) -> Result<State, EngineError> {
        let (tables, _views) = self.catalog()?;
        let exists = |name: &str| tables.iter().any(|t| t.name.eq_ignore_ascii_case(name));
        let mut state = State::default();
        if !exists(&key.child) {
            return Ok(state);
        }
        state.parents = self.parent_keys(key)?;
        for child in self.keys_in(&key.child, &key.child_columns, &key.comparisons)? {
            if state.parents.contains(&child) {
                state.referenced.insert(child);
            } else {
                let count = state.orphans.entry(child).or_insert(0);
                *count = count.saturating_add(1);
            }
        }
        Ok(state)
    }

    /// The engine holding database `index`.
    pub(super) fn database(&self, index: u32) -> Option<&RowEngine> {
        if index == 0 {
            return Some(self);
        }
        self.attached
            .iter()
            .enumerate()
            .find(|(i, _)| attached_index(*i) == index)
            .map(|(_, (_, engine))| engine)
    }

    /// Every `(database, table name)` `program` writes rows to or drops.
    pub(super) fn written_tables(
        &self,
        program: &Program,
    ) -> Result<Vec<(u32, String, bool)>, EngineError> {
        let mut written = Vec::new();
        for instruction in &program.instructions {
            if let P4::DropTable { name, .. } = &instruction.p4 {
                written.push((0, name.clone(), true));
            }
            if instruction.opcode != Opcode::OpenWrite || instruction.p5 & OPFLAG_P2ISREG != 0 {
                continue;
            }
            let database = u32::try_from(instruction.p3).unwrap_or(0);
            let Some(engine) = self.database(database) else {
                continue;
            };
            let root = u32::try_from(instruction.p2).unwrap_or(0);
            if let Some(table) = engine.catalog()?.0.iter().find(|t| t.root_page == root) {
                written.push((database, table.name.clone(), false));
            }
        }
        Ok(written)
    }

    /// Adds to `written` the children the actions on those tables write.
    fn add_action_targets(&self, written: &mut Vec<Written>) -> Result<(), EngineError> {
        loop {
            let mut changed = false;
            let mut i = 0;
            while let Some(parent) = written.get(i) {
                i = i.saturating_add(1);
                let (database, name) = (parent.database, parent.table.clone());
                let (deleted, updated) = (parent.deleted, parent.updated);
                let Some(engine) = self.database(database) else {
                    continue;
                };
                for child in &engine.catalog()?.0 {
                    for declared in declared_on(child) {
                        if !declared.clause.table.eq_ignore_ascii_case(&name) {
                            continue;
                        }
                        let on_delete = declared.clause.on_delete.filter(|_| deleted);
                        let on_update = declared.clause.on_update.filter(|_| updated);
                        let deletes = on_delete == Some(ForeignKeyAction::Cascade);
                        let updates = on_update.is_some_and(is_action)
                            || on_delete.is_some_and(|a| is_action(a) && !deletes);
                        if deletes || updates {
                            changed |= mark(written, database, &child.name, deletes, updates);
                        }
                    }
                }
            }
            if !changed {
                return Ok(());
            }
        }
    }

    /// The [`Guard`] for `stmt`, `None` when no foreign key is at stake.
    pub(super) fn foreign_key_guard(
        &self,
        stmt: &str,
        program: &Program,
    ) -> Result<Option<Guard>, EngineError> {
        if !self.foreign_keys {
            return Ok(None);
        }
        // The program, not the statement's first word, says what is written.
        let targets = self.written_tables(program)?;
        if targets.is_empty() {
            return Ok(None);
        }
        let has = |opcode| program.instructions.iter().any(|i| i.opcode == opcode);
        let dropping = targets.iter().any(|(_, _, dropped)| *dropped);
        // Only the statement can say so: a schema with `ON CONFLICT REPLACE`
        // is not writable here.
        let replaces = says_replace(stmt);
        let direct: Vec<(u32, String)> = targets
            .iter()
            .map(|(database, name, _)| (*database, name.clone()))
            .collect();
        let replaced_tables: Vec<(u32, String)> = targets
            .iter()
            .filter(|(_, _, dropped)| replaces && !dropped)
            .map(|(database, name, _)| (*database, name.clone()))
            .collect();
        // Not the opcodes: a `DELETE` may also insert, into a table of
        // the keys it is about to remove.
        let deletes = dropping || matches!(parse_delete(stmt), ParseOutcome::Accepted(_));
        let updates = !deletes && (replaces || has(Opcode::Update) || has(Opcode::Delete));
        let mut written: Vec<Written> = targets
            .into_iter()
            .map(|(database, table, dropped)| Written {
                database,
                table,
                dropped,
                deleted: deletes || replaces,
                updated: updates,
            })
            .collect();
        self.add_action_targets(&mut written)?;

        let assigned = assigned_columns(stmt);
        let upserted = upserted_columns(stmt);
        let mut keys = Vec::new();
        let mut databases: Vec<u32> = written.iter().map(|w| w.database).collect();
        databases.sort_unstable();
        databases.dedup();
        for database in databases {
            let Some(engine) = self.database(database) else {
                continue;
            };
            let name = self
                .attached
                .iter()
                .enumerate()
                .find(|(i, _)| attached_index(*i) == database)
                .map_or("main", |(_, (name, _))| name.as_str());
            let (tables, _views) = engine.catalog()?;
            let entry = |table: &str| {
                written
                    .iter()
                    .find(|w| w.database == database && w.table.eq_ignore_ascii_case(table))
            };
            for child in &tables {
                let declared_keys = match cached_create_table(child) {
                    Ok(create) => declared(&create),
                    // A key this cannot read is a key it cannot enforce.
                    Err(_) if child.sql.to_ascii_uppercase().contains("REFERENCES") => {
                        return Err(EngineError::new(
                            ErrorKind::Unsupported,
                            format!("cannot read the foreign keys of \"{}\"", child.name),
                        ));
                    }
                    Err(_) => Vec::new(),
                };
                let acting = declared_keys
                    .iter()
                    .filter(|d| {
                        d.clause.on_delete.is_some_and(is_action)
                            || d.clause.on_update.is_some_and(is_action)
                    })
                    .count();
                let written_directly = direct
                    .iter()
                    .any(|(db, name)| *db == database && name.eq_ignore_ascii_case(&child.name));
                // No action of the statement's writes to this child.
                let only_stmt = declared_keys
                    .iter()
                    .all(|d| entry(&d.clause.table).is_none());
                for declared in declared_keys {
                    let parent = entry(&declared.clause.table);
                    if parent.is_none() && entry(&child.name).is_none_or(|c| c.dropped) {
                        continue;
                    }
                    // sqlite3 does not look at a key whose columns an
                    // `UPDATE` leaves alone, even one it cannot resolve.
                    let untouched = assigned
                        .as_deref()
                        .is_some_and(|a| !assigns(child, a, &declared.columns));
                    if parent.is_none() && written_directly && only_stmt && untouched {
                        continue;
                    }
                    let Some(mut key) = resolve(child, &declared, &tables, name, dropping)? else {
                        continue;
                    };
                    key.parent_deleted = parent.is_some_and(|p| p.deleted);
                    key.parent_updated = parent.is_some_and(|p| p.updated);
                    // A `REPLACE` can delete a parent row and write the
                    // same key back, which the after-state cannot show and
                    // sqlite3 still answers with the delete action.
                    let replaceable = replaced_tables.iter().any(|(db, name)| {
                        *db == database && name.eq_ignore_ascii_case(&key.parent)
                    });
                    // With the child written by nothing but this key's own
                    // actions, only a parent key that disappears can break
                    // it. `SET DEFAULT` writes a key of its own, and a
                    // deferred key needs the whole state to compare with.
                    let own_actions =
                        usize::from(is_action(key.on_delete) || is_action(key.on_update));
                    let parent_side_only = !written_directly
                        && !replaceable
                        && acting <= own_actions
                        && !(key.deferred || self.defer_foreign_keys)
                        && key.on_delete != ForeignKeyAction::SetDefault
                        && key.on_update != ForeignKeyAction::SetDefault;
                    let lookup = if parent_side_only {
                        engine.child_lookup(&key)?
                    } else {
                        None
                    };
                    let before = if lookup.is_some() {
                        State {
                            parents: engine.parent_keys(&key)?,
                            ..State::default()
                        }
                    } else {
                        engine.key_state(&key)?
                    };
                    let acts = key.parent_deleted && is_action(key.on_delete)
                        || key.parent_updated && is_action(key.on_update)
                        || replaceable && key.on_delete == ForeignKeyAction::Restrict;
                    let parent_rows = if acts {
                        Some(engine.action_rows(
                            &key.parent,
                            &key.parent_columns,
                            &key.comparisons,
                        )?)
                    } else {
                        None
                    };
                    keys.push(Watched {
                        database,
                        key,
                        before,
                        parent_rows,
                        replaceable,
                        lookup,
                        rewrites: written_directly
                            && match assigned.as_deref() {
                                Some(a) => assigns(child, a, &declared.columns),
                                None => replaces || assigns(child, &upserted, &declared.columns),
                            },
                    });
                }
            }
        }
        Ok((!keys.is_empty()).then_some(Guard { keys }))
    }

    /// Carries out the actions of the statement `guard` was taken for,
    /// then fails when it broke a key. `autocommit` says the statement is
    /// its own transaction, so a deferred key is due now; otherwise the
    /// deferred keys it broke are returned, after the number of rows the
    /// actions wrote.
    pub(super) fn check_foreign_keys(
        &self,
        mut guard: Guard,
        autocommit: bool,
        replaced: &[Vec<Cell>],
        moved: Vec<RowMove>,
        written: &[(i64, std::rc::Rc<[u8]>)],
    ) -> Result<(i64, Vec<Watched>), EngineError> {
        let changed = self.act_on_foreign_keys(&mut guard, replaced, moved, written)?;
        let deferred = self.verify_foreign_keys(guard, autocommit, written)?;
        Ok((changed, deferred))
    }

    /// Carries out what the rows written and removed so far call for; the
    /// rows the actions wrote.
    fn act_on_foreign_keys(
        &self,
        guard: &mut Guard,
        replaced: &[Vec<Cell>],
        moved: Vec<RowMove>,
        written: &[(i64, std::rc::Rc<[u8]>)],
    ) -> Result<i64, EngineError> {
        let fresh = self.fresh_row(guard, replaced, written)?;
        // A replaced row is gone before anything else happens.
        let changed = self.apply_replaced(guard, replaced, fresh.as_ref())?;
        let acted = self.apply_foreign_key_actions(guard, moved, fresh.as_ref())?;
        Ok(changed.saturating_add(acted))
    }

    /// Fails when the statement broke a key; the deferred keys it broke.
    fn verify_foreign_keys(
        &self,
        guard: Guard,
        autocommit: bool,
        written: &[(i64, std::rc::Rc<[u8]>)],
    ) -> Result<Vec<Watched>, EngineError> {
        let mut deferred = Vec::new();
        for mut watched in guard.keys {
            if let Some(engine) = self.database(watched.database) {
                // A rewritten orphan counts as a new one.
                if watched.rewrites {
                    for key in engine.written_keys(&watched.key, written)? {
                        if let Some(count) = watched.before.orphans.get_mut(&key) {
                            *count = count.saturating_sub(1);
                        }
                    }
                }
            }
            let (key, before) = (&watched.key, &watched.before);
            let Some(engine) = self.database(watched.database) else {
                continue;
            };
            if let Some(lookup) = &watched.lookup {
                let after = engine.parent_keys(key)?;
                let removed: Vec<&Vec<Part>> = before.parents.difference(&after).collect();
                if !engine.child_rows(key, lookup, &removed)?.is_empty() {
                    return Err(constraint_failed());
                }
                continue;
            }
            let after = engine.key_state(key)?;
            let removed = before.referenced.iter().any(|k| !after.parents.contains(k));
            // `defer_foreign_keys` puts `RESTRICT` off too.
            let restricted = !self.defer_foreign_keys
                && (key.parent_deleted && key.on_delete == ForeignKeyAction::Restrict
                    || key.parent_updated && key.on_update == ForeignKeyAction::Restrict);
            if removed && restricted {
                return Err(constraint_failed());
            }
            if orphaned(before, &after) {
                if autocommit || !(key.deferred || self.defer_foreign_keys) {
                    return Err(constraint_failed());
                }
                deferred.push(watched);
            }
        }
        Ok(deferred)
    }

    /// Remembers the deferred keys a statement broke, until the
    /// transaction ends. The first statement to break a key sets what it
    /// is compared with.
    pub(super) fn defer_keys(&mut self, broken: Vec<Watched>) {
        if self.autocommit {
            self.deferred_keys.clear();
            return;
        }
        for watched in broken {
            let known = self.deferred_keys.iter().any(|w| {
                w.database == watched.database
                    && w.key.child == watched.key.child
                    && w.key.child_columns == watched.key.child_columns
                    && w.key.parent == watched.key.parent
            });
            if !known {
                self.deferred_keys.push(watched);
            }
        }
    }

    /// Fails while a deferred key the transaction broke is still broken.
    pub(super) fn check_deferred_keys(&self) -> Result<(), EngineError> {
        for watched in &self.deferred_keys {
            let Some(engine) = self.database(watched.database) else {
                continue;
            };
            if orphaned(&watched.before, &engine.key_state(&watched.key)?) {
                return Err(constraint_failed());
            }
        }
        Ok(())
    }

    /// Runs `stmt` when it is one of the foreign key pragmas, which are
    /// connection state rather than a program; `None` for any other.
    pub(super) fn run_foreign_key_pragma(
        &mut self,
        stmt: &str,
    ) -> Option<Result<QueryResult, EngineError>> {
        let tokens = Tokenizer::tokenize(stmt);
        if !matches!(
            tokens.first().map(|t| &t.kind),
            Some(TokenKind::Keyword(Keyword::PRAGMA))
        ) {
            return None;
        }
        let ParseOutcome::Accepted(pragma) = parse_pragma(stmt) else {
            return None;
        };
        match *pragma {
            Pragma::ForeignKeys { value, .. } => {
                let rows = match value {
                    None => vec![vec![Cell::Int(i64::from(self.foreign_keys))]],
                    Some(on) => {
                        // sqlite3 ignores the setting inside a transaction.
                        if self.autocommit {
                            self.foreign_keys = on;
                        }
                        Vec::new()
                    }
                };
                let columns = if rows.is_empty() {
                    Vec::new()
                } else {
                    vec!["foreign_keys".to_string()]
                };
                Some(Ok(result(columns, rows)))
            }
            Pragma::DeferForeignKeys { value, .. } => {
                let (columns, rows) = match value {
                    None => (
                        vec!["defer_foreign_keys".to_string()],
                        vec![vec![Cell::Int(i64::from(self.defer_foreign_keys))]],
                    ),
                    Some(on) => {
                        self.defer_foreign_keys = on;
                        (Vec::new(), Vec::new())
                    }
                };
                Some(Ok(result(columns, rows)))
            }
            Pragma::ForeignKeyList { table, .. } => Some(self.foreign_key_list(&table)),
            Pragma::ForeignKeyCheck { table, .. } => Some(self.foreign_key_check(table.as_deref())),
            _ => None,
        }
    }

    /// `PRAGMA foreign_key_list(table)`: one row per column of each key,
    /// the keys numbered from the last declared, as sqlite3 does.
    fn foreign_key_list(&self, table: &str) -> Result<QueryResult, EngineError> {
        let (tables, _views) = self.connection_catalog()?;
        let keys = tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(table))
            .map(declared_on)
            .unwrap_or_default();
        let action = |a: Option<ForeignKeyAction>| {
            Cell::Text(
                match a.unwrap_or(ForeignKeyAction::NoAction) {
                    ForeignKeyAction::NoAction => "NO ACTION",
                    ForeignKeyAction::Restrict => "RESTRICT",
                    ForeignKeyAction::SetNull => "SET NULL",
                    ForeignKeyAction::SetDefault => "SET DEFAULT",
                    ForeignKeyAction::Cascade => "CASCADE",
                }
                .to_string(),
            )
        };
        let mut rows = Vec::new();
        for (id, key) in (0i64..).zip(keys.iter().rev()) {
            for (seq, (i, column)) in (0i64..).zip(key.columns.iter().enumerate()) {
                rows.push(vec![
                    Cell::Int(id),
                    Cell::Int(seq),
                    Cell::Text(key.clause.table.clone()),
                    Cell::Text(column.clone()),
                    key.clause
                        .columns
                        .get(i)
                        .map_or(Cell::Null, |c| Cell::Text(c.clone())),
                    action(key.clause.on_update),
                    action(key.clause.on_delete),
                    Cell::Text("NONE".to_string()),
                ]);
            }
        }
        let columns = [
            "id",
            "seq",
            "table",
            "from",
            "to",
            "on_update",
            "on_delete",
            "match",
        ];
        Ok(result(columns.map(str::to_string).to_vec(), rows))
    }
}

fn result(columns: Vec<String>, rows: Vec<Vec<Cell>>) -> QueryResult {
    QueryResult {
        columns,
        rows,
        #[cfg(feature = "vm-stream")]
        scope_report: None,
    }
}
