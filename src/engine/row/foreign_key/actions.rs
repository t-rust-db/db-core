// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Referential actions (#1065): `CASCADE`, `SET NULL` and `SET DEFAULT`.
//!
//! They run after the statement, not row by row inside it: the parent keys
//! that disappeared are applied to the child rows, which may remove keys
//! of further tables, until nothing changes. Where the order of sqlite3's
//! row-by-row updates would decide the result -- a key moving onto a key
//! another row held, or several rows changing the rowid the key is
//! identified by -- the statement is refused.

use std::collections::{HashMap, HashSet};

use crate::codegen::row::compile_statement;
use crate::codegen::row::stmt::update::compile_update_with_catalog;
use crate::parser::ast::{ColumnConstraint, DefaultValue, Expr, ForeignKeyAction};
use crate::parser::row::error::{parse_update, ParseOutcome};
use crate::schema::TableSchema;
use crate::value::{Collation, Value};
use crate::vm::row::{execute, Affinity, Program};

use super::{
    cached_create_table, column_index, constraint_failed, failed, key_of, primary_key, quoted,
    Cell, EngineError, ErrorKind, Guard, Key, Part, RowEngine,
};
use crate::engine::row::bind_params;

/// sqlite3's limit on how deep actions may chain.
const MAX_ROUNDS: usize = 1000;

/// A row of a table as an action sees it.
pub(super) struct Row {
    /// What names the row: its rowid, or its primary key.
    identity: Vec<Cell>,
    /// Its values of the foreign key's columns.
    cells: Vec<Cell>,
    /// The same as a key, `None` when any is `NULL`.
    key: Option<Vec<Part>>,
}

/// What happened to a parent key.
enum Change {
    Deleted,
    /// The row now holds these values.
    Updated(Vec<Cell>),
    /// The statement does not say which row the old one became.
    Unknown,
}

pub(super) fn is_action(action: ForeignKeyAction) -> bool {
    matches!(
        action,
        ForeignKeyAction::Cascade | ForeignKeyAction::SetNull | ForeignKeyAction::SetDefault
    )
}

/// The exact value of `cells`, to tell rows apart.
fn exact(cells: &[Cell]) -> Option<Vec<Part>> {
    let exact = vec![(Affinity::Blob, Collation::Binary); cells.len()];
    key_of(cells.to_vec(), &exact)
}

fn unsupported(message: &str) -> EngineError {
    EngineError::new(ErrorKind::Unsupported, message)
}

fn param(cell: Cell) -> Value {
    match cell {
        Cell::Int(i) => Value::Integer(i),
        Cell::Real(r) => Value::Real(r),
        Cell::Text(s) => Value::Text(s.into()),
        Cell::Blob(b) => Value::Blob(b.into()),
        _ => Value::Null,
    }
}

/// The SQL naming the columns that identify a row of `table`.
pub(super) fn identity_columns(table: &TableSchema) -> Result<Vec<String>, EngineError> {
    if table.without_rowid {
        return Ok(primary_key(table).iter().map(|c| quoted(c)).collect());
    }
    ["rowid", "_rowid_", "oid"]
        .into_iter()
        .find(|name| column_index(table, name).is_none())
        .map(str::to_string)
        .or_else(|| {
            let alias = table.rowid_alias.and_then(|i| table.columns.get(i))?;
            Some(quoted(alias))
        })
        .map(|name| vec![name])
        .ok_or_else(|| {
            unsupported("foreign key actions on a table whose rowid is hidden by its columns")
        })
}

/// What became of the parent row `old`, going from `before` to `now`.
fn change_of(key: &Key, old: &Row, before: &[Row], now: &[Row]) -> Change {
    let ids = |rows: &[Row]| -> HashSet<Option<Vec<Part>>> {
        rows.iter().map(|r| exact(&r.identity)).collect()
    };
    let (before_ids, now_ids) = (ids(before), ids(now));
    let appeared: Vec<&Row> = now
        .iter()
        .filter(|r| !before_ids.contains(&exact(&r.identity)))
        .collect();
    let vanished = before_ids.difference(&now_ids).count();
    // A key some row held before may not be taken over: the outcome would
    // depend on the order the rows were updated in.
    let moved_to = |row: &Row| {
        let taken = row.key.is_some() && before.iter().any(|b| b.key == row.key);
        if taken {
            Change::Unknown
        } else {
            Change::Updated(row.cells.clone())
        }
    };
    let id = exact(&old.identity);
    match now.iter().find(|r| exact(&r.identity) == id) {
        Some(row) if appeared.is_empty() => moved_to(row),
        Some(_) => Change::Unknown,
        None if key.parent_deleted && (appeared.is_empty() || !key.parent_updated) => {
            Change::Deleted
        }
        None => match appeared.as_slice() {
            [row] if vanished == 1 => moved_to(row),
            _ => Change::Unknown,
        },
    }
}

/// The statement that carries `action` out on one child row, whose
/// parameters are the new key (for a cascaded update) and the row's
/// identity.
fn action_program(
    child: &TableSchema,
    key: &Key,
    action: ForeignKeyAction,
    updated: bool,
    identity: &[String],
    catalog: &super::super::Catalog,
) -> Result<Program, EngineError> {
    let (tables, views) = catalog;
    let cascade = action == ForeignKeyAction::Cascade;
    let first_identity = if cascade && updated {
        key.child_columns.len()
    } else {
        0
    };
    let row: Vec<String> = identity
        .iter()
        .enumerate()
        .map(|(i, column)| {
            let n = first_identity.saturating_add(i).saturating_add(1);
            format!("{column} = ?{n}")
        })
        .collect();
    let row = row.join(" AND ");
    let compile = |sql: &str| {
        compile_statement(sql, tables, views).map_err(|e| EngineError::new(ErrorKind::Compile, e))
    };
    if cascade && !updated {
        return compile(&format!("DELETE FROM {} WHERE {row}", quoted(&child.name)));
    }
    let set: Vec<String> = key
        .child_columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            if cascade {
                format!("{} = ?{}", quoted(column), i.saturating_add(1))
            } else {
                format!("{} = NULL", quoted(column))
            }
        })
        .collect();
    let sql = format!(
        "UPDATE {} SET {} WHERE {row}",
        quoted(&child.name),
        set.join(", ")
    );
    if action != ForeignKeyAction::SetDefault {
        return compile(&sql);
    }
    // The defaults are expressions of the table's own DDL, put into the
    // parsed statement rather than printed back into SQL.
    let ParseOutcome::Accepted(mut update) = parse_update(&sql) else {
        return Err(unsupported("cannot build the SET DEFAULT statement"));
    };
    for (assignment, column) in update.assignments.iter_mut().zip(&key.child_columns) {
        if let Some(default) = default_of(child, column) {
            assignment.value = default;
        }
    }
    compile_update_with_catalog(&update, child, tables)
        .map_err(|e| EngineError::new(ErrorKind::Compile, e))
}

/// `column`'s declared `DEFAULT`, `None` when it has none.
fn default_of(table: &TableSchema, column: &str) -> Option<Expr> {
    let create = cached_create_table(table).ok()?;
    let def = create
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(column))?;
    def.constraints.iter().find_map(|c| match c {
        ColumnConstraint::Default(DefaultValue::Literal(e) | DefaultValue::Paren(e)) => {
            Some(e.clone())
        }
        _ => None,
    })
}

impl RowEngine {
    /// Every row of `table`: what identifies it and its `columns`.
    pub(super) fn action_rows(
        &self,
        table: &str,
        columns: &[String],
        comparisons: &[(Affinity, Collation)],
    ) -> Result<Vec<Row>, EngineError> {
        let (tables, _views) = self.catalog()?;
        let Some(schema) = tables.iter().find(|t| t.name.eq_ignore_ascii_case(table)) else {
            return Ok(Vec::new());
        };
        let identity = identity_columns(schema)?;
        let mut list = identity.clone();
        list.extend(columns.iter().map(|c| quoted(c)));
        let sql = format!("SELECT {} FROM {}", list.join(", "), quoted(table));
        let select = Self::parse_select_or_err(&sql)?;
        let catalog = self.catalog()?;
        Ok(self
            .run_select(&select, &sql, &catalog, None)?
            .rows
            .into_iter()
            .map(|mut identity_cells| {
                let cells = identity_cells.split_off(identity.len().min(identity_cells.len()));
                Row {
                    identity: identity_cells,
                    key: key_of(cells.clone(), comparisons),
                    cells,
                }
            })
            .collect())
    }

    /// The `ON DELETE` side of the rows `REPLACE` removed, whether or not
    /// their keys were written back, and takes those rows out of what
    /// [`Self::apply_foreign_key_actions`] compares. Returns the rows
    /// written.
    pub(super) fn apply_replaced(
        &self,
        guard: &mut Guard,
        replaced: &[Vec<Cell>],
    ) -> Result<i64, EngineError> {
        let mut changed = 0i64;
        if replaced.is_empty() {
            return Ok(changed);
        }
        let gone_ids: HashSet<Option<Vec<Part>>> = replaced.iter().map(|r| exact(r)).collect();
        for watched in guard.keys.iter_mut().filter(|w| w.replaceable) {
            let (Some(rows), Some(engine)) =
                (&mut watched.parent_rows, self.database(watched.database))
            else {
                continue;
            };
            let (gone, kept): (Vec<Row>, Vec<Row>) = std::mem::take(rows)
                .into_iter()
                .partition(|r| gone_ids.contains(&exact(&r.identity)));
            *rows = kept;
            let key = &watched.key;
            let referenced = gone
                .iter()
                .filter_map(|r| r.key.as_ref())
                .any(|k| watched.before.referenced.contains(k));
            if referenced && key.on_delete == ForeignKeyAction::Restrict && !self.defer_foreign_keys
            {
                return Err(constraint_failed());
            }
            if is_action(key.on_delete) {
                engine.apply_key(key, &gone, &[], &mut changed)?;
            }
        }
        Ok(changed)
    }

    /// Carries out every action the statement `guard` was taken for calls
    /// for, and those the actions themselves call for; the rows they
    /// wrote, which `total_changes()` includes and `changes()` does not.
    pub(super) fn apply_foreign_key_actions(&self, guard: &Guard) -> Result<i64, EngineError> {
        let mut changed = 0i64;
        // The parent rows each key's actions have caught up with.
        let mut seen: HashMap<usize, Vec<Row>> = HashMap::new();
        for _ in 0..MAX_ROUNDS {
            let mut acted = false;
            for (i, watched) in guard.keys.iter().enumerate() {
                let (Some(rows), Some(engine)) =
                    (&watched.parent_rows, self.database(watched.database))
                else {
                    continue;
                };
                let key = &watched.key;
                let now = engine.action_rows(&key.parent, &key.parent_columns, &key.comparisons)?;
                let before = seen.get(&i).unwrap_or(rows);
                acted |= engine.apply_key(key, before, &now, &mut changed)?;
                seen.insert(i, now);
            }
            if !acted {
                return Ok(changed);
            }
        }
        Err(failed("triggers nested too deep"))
    }

    /// Applies what changed between `before` and `now` to the children of
    /// `key`, adding the rows written to `changed`; whether any child row
    /// was acted on.
    fn apply_key(
        &self,
        key: &Key,
        before: &[Row],
        now: &[Row],
        changed: &mut i64,
    ) -> Result<bool, EngineError> {
        let held: HashSet<&Vec<Part>> = now.iter().filter_map(|r| r.key.as_ref()).collect();
        let gone: HashMap<&Vec<Part>, &Row> = before
            .iter()
            .filter_map(|r| Some((r.key.as_ref()?, r)))
            .filter(|(k, _)| !held.contains(k))
            .collect();
        if gone.is_empty() {
            return Ok(false);
        }
        let catalog = self.catalog()?;
        let Some(child) = catalog
            .0
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(&key.child))
        else {
            return Ok(false);
        };
        let identity = identity_columns(child)?;
        let mut programs: [Option<Program>; 2] = [None, None];
        let mut changes: HashMap<&Vec<Part>, Change> = HashMap::new();
        let mut wrote = false;
        for row in self.action_rows(&key.child, &key.child_columns, &key.comparisons)? {
            let Some((old_key, old)) = row.key.as_ref().and_then(|k| gone.get_key_value(k)) else {
                continue;
            };
            let change = changes
                .entry(old_key)
                .or_insert_with(|| change_of(key, old, before, now));
            let (action, new) = match change {
                Change::Deleted => (key.on_delete, None),
                Change::Updated(cells) => (key.on_update, Some(cells.clone())),
                Change::Unknown if key.parent_updated && is_action(key.on_update) => {
                    return Err(unsupported(
                        "an update that moves several parent keys at once is not yet supported \
                         with a foreign key action",
                    ));
                }
                Change::Unknown => continue,
            };
            if !is_action(action) {
                continue;
            }
            let updated = new.is_some();
            let Some(slot) = programs.get_mut(usize::from(updated)) else {
                continue;
            };
            let program = match slot {
                Some(program) => program,
                None => slot.insert(action_program(
                    child, key, action, updated, &identity, &catalog,
                )?),
            };
            let mut params: Vec<Value> = match new {
                Some(cells) if action == ForeignKeyAction::Cascade => {
                    cells.into_iter().map(param).collect()
                }
                _ => Vec::new(),
            };
            params.extend(row.identity.into_iter().map(param));
            let mut vm = self.writable_vm();
            bind_params(&mut vm, program, Some(&params))?;
            execute(&mut vm, program).map_err(|e| EngineError::new(ErrorKind::Execute, e))?;
            // Rows an action's own conflict clause removes are not followed.
            if !vm.replaced_rows().is_empty() {
                return Err(unsupported(
                    "a foreign key action that replaces rows is not yet supported",
                ));
            }
            let total = vm.connection_state(false).total_changes;
            *changed = changed.saturating_add(total.saturating_sub(self.connection.total_changes));
            wrote = true;
        }
        Ok(wrote)
    }
}
