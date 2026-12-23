// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Triggers are not run yet (#1076). A write to a table that has one would
//! leave the file different from what sqlite3 makes of the same statement,
//! so it is refused.

use crate::storage::row::btree::TableCursor;
use crate::storage::row::record::decode_record;
use crate::value::Value;
use crate::vm::row::Program;

use super::{EngineError, ErrorKind, RowEngine};

/// One row of `sqlite_master`.
pub(super) struct SchemaEntry {
    pub(super) kind: String,
    /// The table an index or trigger belongs to.
    pub(super) table: String,
    pub(super) sql: String,
}

fn unreadable(e: impl std::fmt::Display) -> EngineError {
    EngineError::new(ErrorKind::Execute, e.to_string())
}

impl RowEngine {
    /// The `sqlite_master` rows that have SQL text, which the catalog does
    /// not all keep.
    pub(super) fn schema_entries(&self) -> Result<Vec<SchemaEntry>, EngineError> {
        let pager = self.pager.borrow();
        let mut cursor = TableCursor::new(&*pager, &self.header, 1);
        let mut row = cursor.first_row().map_err(unreadable)?;
        let mut entries = Vec::new();
        while let Some(entry) = row {
            let values =
                decode_record(&entry.payload, self.header.text_encoding).map_err(unreadable)?;
            if let [Value::Text(kind), _, Value::Text(table), _, Value::Text(sql)] =
                values.as_slice()
            {
                entries.push(SchemaEntry {
                    kind: kind.to_string(),
                    table: table.to_string(),
                    sql: sql.to_string(),
                });
            }
            row = cursor.next_row().map_err(unreadable)?;
        }
        Ok(entries)
    }

    /// Fails when `program` writes or drops a table that has a trigger.
    pub(super) fn refuse_triggered(&self, program: &Program) -> Result<(), EngineError> {
        for (database, table, _) in self.written_tables(program)? {
            // `written_tables` only names databases that are attached.
            let engine = self.database(database).unwrap_or(self);
            let entries = engine.schema_entries()?;
            let on_table = |e: &SchemaEntry| e.table.eq_ignore_ascii_case(&table);
            if entries.iter().any(|e| e.kind == "trigger" && on_table(e)) {
                let message =
                    format!("cannot write table \"{table}\": triggers are not yet supported");
                return Err(EngineError::new(ErrorKind::Unsupported, message));
            }
        }
        Ok(())
    }
}
