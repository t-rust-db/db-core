//! Foreign keys for the row engine (#1065): `PRAGMA foreign_keys`,
//! `PRAGMA foreign_key_list`, and immediate enforcement.
//!
//! A write statement is checked as a whole, which is how sqlite3 judges
//! `NO ACTION`: the rows that break a key are collected before and after
//! it runs, and the statement is undone when it added one. Rows that were
//! already orphaned do not block unrelated writes. Both passes scan the
//! child and parent tables, so a write to either costs O(rows).
//!
//! Referential actions (`CASCADE`, `SET NULL`, `SET DEFAULT`) and checks
//! deferred past the statement are not implemented: a statement that
//! needs one is refused.

use std::collections::{HashMap, HashSet};

use crate::codegen::row::stmt::insert::cached_create_table;
use crate::parser::ast::{
    ColumnConstraint, CreateTable, ForeignKeyAction, ForeignKeyClause, Pragma, TableConstraint,
};
use crate::parser::row::error::{parse_pragma, ParseOutcome};
use crate::parser::row::tokenizer::{Keyword, TokenKind, Tokenizer};
use crate::schema::{autoindexes, TableSchema};
use crate::value::{Collation, Value};
use crate::vm::row::{affinity_of, apply_affinity, Affinity, Opcode, Program, OPFLAG_P2ISREG, P4};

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
    /// `(database index, key, state before the statement)`.
    keys: Vec<(u32, Key, State)>,
    /// The statement removes rows: `ON DELETE` applies, not `ON UPDATE`.
    deletes: bool,
    /// The statement says `REPLACE`, so it may both delete and update.
    replaces: bool,
}

fn failed(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorKind::Execute, message.into())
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

    fn key_state(&self, key: &Key) -> Result<State, EngineError> {
        let (tables, _views) = self.catalog()?;
        let exists = |name: &str| tables.iter().any(|t| t.name.eq_ignore_ascii_case(name));
        let mut state = State::default();
        if !exists(&key.child) {
            return Ok(state);
        }
        if exists(&key.parent) {
            state.parents = self
                .keys_in(&key.parent, &key.parent_columns, &key.comparisons)?
                .into_iter()
                .collect();
        }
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
    fn database(&self, index: u32) -> Option<&RowEngine> {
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
    fn written_tables(&self, program: &Program) -> Result<Vec<(u32, String, bool)>, EngineError> {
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
        let written = self.written_tables(program)?;
        if written.is_empty() {
            return Ok(None);
        }
        let has = |opcode| program.instructions.iter().any(|i| i.opcode == opcode);
        let dropping = written.iter().any(|(_, _, dropped)| *dropped);
        let replaces = Tokenizer::tokenize(stmt)
            .iter()
            .any(|t| matches!(t.kind, TokenKind::Keyword(Keyword::REPLACE)));
        let deletes =
            dropping || (has(Opcode::Delete) && !has(Opcode::Insert) && !has(Opcode::Update));

        let mut keys = Vec::new();
        let mut databases: Vec<u32> = written.iter().map(|(d, _, _)| *d).collect();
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
            let is_written = |table: &str, dropped: bool| {
                written.iter().any(|(d, t, drop)| {
                    *d == database && t.eq_ignore_ascii_case(table) && *drop == dropped
                })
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
                for declared in declared_keys {
                    let parent = &declared.clause.table;
                    let dropped = is_written(parent, true);
                    if !(dropped || is_written(&child.name, false) || is_written(parent, false)) {
                        continue;
                    }
                    let Some(key) = resolve(child, &declared, &tables, name, dropping)? else {
                        continue;
                    };
                    let state = engine.key_state(&key)?;
                    // A `REPLACE` can delete a parent row and write the
                    // same key back, which the after-state cannot show and
                    // sqlite3 still answers with the delete action.
                    if replaces
                        && is_written(&key.parent, false)
                        && !state.referenced.is_empty()
                        && key.on_delete != ForeignKeyAction::NoAction
                    {
                        return Err(EngineError::new(
                            ErrorKind::Unsupported,
                            "REPLACE on a table referenced with an ON DELETE clause is not yet \
                             supported while foreign_keys is on",
                        ));
                    }
                    keys.push((database, key, state));
                }
            }
        }
        Ok((!keys.is_empty()).then_some(Guard {
            keys,
            deletes,
            replaces,
        }))
    }

    /// Fails when the statement `guard` was taken for broke a key.
    /// `autocommit` says the statement is its own transaction, so a
    /// deferred key is due now.
    pub(super) fn check_foreign_keys(
        &self,
        guard: &Guard,
        autocommit: bool,
    ) -> Result<(), EngineError> {
        for (database, key, before) in &guard.keys {
            let Some(engine) = self.database(*database) else {
                continue;
            };
            let after = engine.key_state(key)?;
            let removed = before.referenced.iter().any(|k| !after.parents.contains(k));
            let orphaned = after
                .orphans
                .iter()
                .any(|(k, n)| before.orphans.get(k).is_none_or(|was| n > was));
            let actions = [
                (guard.deletes || guard.replaces).then_some(key.on_delete),
                (!guard.deletes).then_some(key.on_update),
            ];
            for action in actions.into_iter().flatten() {
                match action {
                    ForeignKeyAction::Restrict if removed => return Err(constraint_failed()),
                    ForeignKeyAction::Cascade
                    | ForeignKeyAction::SetNull
                    | ForeignKeyAction::SetDefault
                        if removed =>
                    {
                        return Err(EngineError::new(
                            ErrorKind::Unsupported,
                            "foreign key actions (CASCADE, SET NULL, SET DEFAULT) are not yet \
                             supported",
                        ));
                    }
                    _ => {}
                }
            }
            if orphaned {
                if key.deferred && !autocommit {
                    return Err(EngineError::new(
                        ErrorKind::Unsupported,
                        "deferred foreign key violations inside a transaction are not yet \
                         supported",
                    ));
                }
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
            Pragma::ForeignKeyList { table, .. } => Some(self.foreign_key_list(&table)),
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
