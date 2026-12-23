// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Referential actions (#1065): `CASCADE`, `SET NULL` and `SET DEFAULT`.
//!
//! They run after the statement, not row by row inside it: the parent keys
//! that disappeared are applied to the child rows, which may remove keys
//! of further tables, until nothing changes. The VM records where an
//! `UPDATE` moved each row, so a row is followed to its new key even when
//! another row has taken the old one.

use std::collections::{HashMap, HashSet};

use crate::codegen::row::compile_statement;
use crate::codegen::row::stmt::update::compile_update_with_catalog;
use crate::parser::ast::{ColumnConstraint, DefaultValue, Expr, ForeignKeyAction};
use crate::parser::row::error::{parse_update, ParseOutcome};
use crate::schema::TableSchema;
use crate::value::{Collation, Value};
use crate::vm::row::{execute, Affinity, Program, RowMove};

use super::{
    cached_create_table, column_index, constraint_failed, failed, key_of, primary_key, quoted,
    Cell, EngineError, ErrorKind, Fresh, Guard, Key, Part, RowEngine,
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

/// `cells` as a [`Row`], the first `identity` of them naming it.
pub(super) fn row_of(
    mut cells: Vec<Cell>,
    identity: usize,
    comparisons: &[(Affinity, Collation)],
) -> Row {
    let values = cells.split_off(identity.min(cells.len()));
    Row {
        identity: cells,
        key: key_of(values.clone(), comparisons),
        cells: values,
    }
}

/// Where each row of one table went.
#[derive(Default)]
struct Trail {
    /// Its identity before, to the one it has now.
    to: HashMap<Vec<Part>, Vec<Part>>,
    /// The identities some row moved to.
    taken: HashSet<Vec<Part>>,
}

impl Trail {
    fn new(table: &str, moves: &[RowMove]) -> Trail {
        // Where a row is, to where it started.
        let mut origins: HashMap<Vec<Part>, Vec<Part>> = HashMap::new();
        let mut taken = HashSet::new();
        for step in moves.iter().filter(|m| m.table.eq_ignore_ascii_case(table)) {
            let (Some(from), Some(to)) = (exact_values(&step.from), exact_values(&step.to)) else {
                continue;
            };
            let origin = origins.remove(&from).unwrap_or(from);
            taken.insert(to.clone());
            origins.insert(to, origin);
        }
        let to = origins.into_iter().map(|(now, was)| (was, now)).collect();
        Trail { to, taken }
    }

    /// The identity now of the row that had `identity`, `None` when another
    /// row took it and this one did not move.
    fn follow(&self, identity: Vec<Part>) -> Option<Vec<Part>> {
        match self.to.get(&identity) {
            Some(now) => Some(now.clone()),
            None => (!self.taken.contains(&identity)).then_some(identity),
        }
    }
}

fn exact_values(values: &[Value]) -> Option<Vec<Part>> {
    exact(&values.iter().cloned().map(Cell::from).collect::<Vec<_>>())
}

pub(super) fn is_action(action: ForeignKeyAction) -> bool {
    matches!(
        action,
        ForeignKeyAction::Cascade | ForeignKeyAction::SetNull | ForeignKeyAction::SetDefault
    )
}

/// The exact value of `cells`, to tell rows apart.
/// The identity of `fresh`, when it is a child row of `key`.
fn spared(fresh: Option<&Fresh>, database: u32, key: &Key) -> Option<Vec<Part>> {
    fresh
        .filter(|f| f.database == database && f.table.eq_ignore_ascii_case(&key.child))
        .and_then(|f| exact(&f.identity))
}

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
            .map(|cells| row_of(cells, identity.len(), comparisons))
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
        fresh: Option<&Fresh>,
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
                let spared = spared(fresh, watched.database, key);
                engine.apply_key(key, &gone, &[], &Trail::default(), spared, &mut changed)?;
            }
        }
        Ok(changed)
    }

    /// Carries out every action the statement `guard` was taken for calls
    /// for, and those the actions themselves call for; the rows they
    /// wrote, which `total_changes()` includes and `changes()` does not.
    pub(super) fn apply_foreign_key_actions(
        &self,
        guard: &Guard,
        mut moves: Vec<RowMove>,
        fresh: Option<&Fresh>,
    ) -> Result<i64, EngineError> {
        let mut changed = 0i64;
        // The parent rows each key's actions have caught up with, and how
        // many of the moves they reflect.
        let mut seen: HashMap<usize, (Vec<Row>, usize)> = HashMap::new();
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
                let (before, since) = seen
                    .get(&i)
                    .map_or((rows, 0), |(rows, since)| (rows, *since));
                let trail = Trail::new(&key.parent, moves.get(since..).unwrap_or_default());
                let reflected = moves.len();
                let spared = spared(fresh, watched.database, key);
                let (wrote, moved) =
                    engine.apply_key(key, before, &now, &trail, spared, &mut changed)?;
                acted |= wrote;
                moves.extend(moved);
                seen.insert(i, (now, reflected));
            }
            if !acted {
                return Ok(changed);
            }
        }
        Err(failed("triggers nested too deep"))
    }

    /// Applies what changed between `before` and `now` to the children of
    /// `key`, adding the rows written to `changed`; whether any child row
    /// was acted on, and the rows those actions moved.
    fn apply_key(
        &self,
        key: &Key,
        before: &[Row],
        now: &[Row],
        trail: &Trail,
        spared: Option<Vec<Part>>,
        changed: &mut i64,
    ) -> Result<(bool, Vec<RowMove>), EngineError> {
        let held: HashSet<&Vec<Part>> = now.iter().filter_map(|r| r.key.as_ref()).collect();
        let by_identity: HashMap<Vec<Part>, &Row> = now
            .iter()
            .filter_map(|r| Some((exact(&r.identity)?, r)))
            .collect();
        // Each key no row holds any more, or whose row now holds another,
        // and the row that had it, wherever it is now.
        let gone: HashMap<&Vec<Part>, Option<&Row>> = before
            .iter()
            .filter_map(|r| {
                let old = r.key.as_ref()?;
                let after = if key.parent_updated {
                    exact(&r.identity)
                        .and_then(|id| trail.follow(id).and_then(|now| by_identity.get(&now)))
                        .copied()
                } else {
                    None
                };
                let kept = match after {
                    Some(after) => after.key.as_ref() == Some(old),
                    None => held.contains(old),
                };
                (!kept).then_some((old, after))
            })
            .collect();
        let mut moved = Vec::new();
        if gone.is_empty() {
            return Ok((false, moved));
        }
        let catalog = self.catalog()?;
        let Some(child) = catalog
            .0
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(&key.child))
        else {
            return Ok((false, moved));
        };
        let identity = identity_columns(child)?;
        let mut programs: [Option<Program>; 2] = [None, None];
        let mut wrote = false;
        let rows = match self.child_lookup(key)? {
            Some(lookup) => {
                let wanted: Vec<&Vec<Part>> = gone.keys().copied().collect();
                self.child_rows(key, &lookup, &wanted)?
            }
            None => self.action_rows(&key.child, &key.child_columns, &key.comparisons)?,
        };
        for row in rows {
            if spared.is_some() && spared == exact(&row.identity) {
                continue;
            }
            let Some(&after) = row.key.as_ref().and_then(|k| gone.get(k)) else {
                continue;
            };
            let (action, new) = match after {
                Some(after) => (key.on_update, Some(after.cells.clone())),
                None if key.parent_deleted => (key.on_delete, None),
                None => continue,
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
            self.refuse_triggered(program)?;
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
            moved.extend_from_slice(vm.moved_rows());
            wrote = true;
        }
        Ok((wrote, moved))
    }
}
