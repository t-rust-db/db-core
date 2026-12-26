// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `PRAGMA foreign_key_check` (#1065): the rows that break a key, whether
//! or not `foreign_keys` is on.

use crate::codegen::row::stmt::insert::cached_create_table;
use crate::schema::TableSchema;
use crate::value::Collation;
use crate::vm::row::Affinity;

use super::actions::identity_columns;
use super::{
    declared, failed, key_of, quoted, resolve, result, Cell, Declared, EngineError, ErrorKind,
    QueryResult, RowEngine,
};

/// One reported row: where it sits in the table's scan, the key's number,
/// and the row sqlite3 prints.
type Violation = (usize, usize, Vec<Cell>);

impl RowEngine {
    /// `table,rowid,parent,fkid` for every child row with no parent row.
    /// With no `table` it covers `main`, table by table in schema order
    /// (sqlite3's order follows its hash table); a `table` is looked up in
    /// `main`, then in each attached file.
    pub(super) fn foreign_key_check(
        &self,
        table: Option<&str>,
    ) -> Result<QueryResult, EngineError> {
        let mut rows = Vec::new();
        if let Some(name) = table {
            let engines =
                std::iter::once(self).chain(self.attached.iter().map(|(_, engine)| engine));
            let mut found = false;
            for engine in engines {
                let (tables, _views) = engine.catalog()?;
                if let Some(child) = tables.iter().find(|t| t.name.eq_ignore_ascii_case(name)) {
                    rows = engine.violations(child, &tables)?;
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(failed(format!("no such table: {name}")));
            }
        } else {
            let (tables, _views) = self.catalog()?;
            for child in &tables {
                rows.extend(self.violations(child, &tables)?);
            }
        }
        let columns = ["table", "rowid", "parent", "fkid"];
        Ok(result(columns.map(str::to_string).to_vec(), rows))
    }

    /// The rows of `child` that break one of its keys, in scan order and,
    /// for each row, in the order the keys are numbered.
    fn violations(
        &self,
        child: &TableSchema,
        tables: &[TableSchema],
    ) -> Result<Vec<Vec<Cell>>, EngineError> {
        let keys = match cached_create_table(child) {
            Ok(create) => declared(&create),
            // A key this cannot read is a key it cannot check.
            Err(_) if child.sql.to_ascii_uppercase().contains("REFERENCES") => {
                return Err(EngineError::new(
                    ErrorKind::Unsupported,
                    format!("cannot read the foreign keys of \"{}\"", child.name),
                ));
            }
            Err(_) => return Ok(Vec::new()),
        };
        let mut found: Vec<Violation> = Vec::new();
        // Numbered from the last declared, as `foreign_key_list` does.
        for (id, key) in keys.iter().rev().enumerate() {
            self.key_violations(child, key, id, tables, &mut found)?;
        }
        found.sort_by_key(|(position, id, _)| (*position, *id));
        Ok(found.into_iter().map(|(_, _, row)| row).collect())
    }

    fn key_violations(
        &self,
        child: &TableSchema,
        declared: &Declared,
        id: usize,
        tables: &[TableSchema],
        found: &mut Vec<Violation>,
    ) -> Result<(), EngineError> {
        let parent = &declared.clause.table;
        let exists = tables.iter().any(|t| t.name.eq_ignore_ascii_case(parent));
        // With the parent table gone, every complete key is a violation.
        let (comparisons, parents) = if exists {
            let Some(key) = resolve(child, declared, tables, "main", false)? else {
                return Ok(());
            };
            let parents = self
                .keys_in(&key.parent, &key.parent_columns, &key.comparisons)?
                .into_iter()
                .collect();
            (key.comparisons, parents)
        } else {
            let blob = (Affinity::Blob, Collation::Binary);
            (vec![blob; declared.columns.len()], Default::default())
        };
        let parents: std::collections::HashSet<_> = parents;

        let identity = identity_columns(child)?;
        let mut list = identity.clone();
        list.extend(declared.columns.iter().map(|c| quoted(c)));
        let sql = format!(
            "SELECT {} FROM {} ORDER BY {}",
            list.join(", "),
            quoted(&child.name),
            identity.join(", ")
        );
        let select = Self::parse_select_or_err(&sql)?;
        let catalog = self.catalog()?;
        let rows = self.run_select(&select, &sql, &catalog, None)?.rows;
        for (position, mut row) in rows.into_iter().enumerate() {
            let cells = row.split_off(identity.len().min(row.len()));
            if key_of(cells, &comparisons).is_none_or(|k| parents.contains(&k)) {
                continue;
            }
            let rowid = match row.into_iter().next() {
                Some(cell) if !child.without_rowid => cell,
                _ => Cell::Null,
            };
            found.push((
                position,
                id,
                vec![
                    Cell::Text(child.name.clone()),
                    rowid,
                    Cell::Text(parent.clone()),
                    i64::try_from(id).map_or(Cell::Null, Cell::Int),
                ],
            ));
        }
        Ok(())
    }
}
