// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Finding child rows through a user index (#1065), instead of scanning the
//! child table. sqlite3 creates no index for a foreign key either, so a
//! child without a fitting one is scanned.

use crate::codegen::row::compile_statement;
use crate::parser::row::tokenizer::{Keyword, TokenKind, Tokenizer};
use crate::schema::TableSchema;
use crate::storage::row::btree::TableCursor;
use crate::storage::row::record::decode_record;
use crate::value::Value;
use crate::vm::row::{affinity_of, execute, Opcode, Program};

use super::actions::{identity_columns, row_of, Row};
use super::{column_index, quoted, Cell, EngineError, ErrorKind, Key, Part, RowEngine};
use crate::engine::row::bind_params;

/// The statement that reads the child rows holding one parent key.
pub(super) struct Lookup {
    program: Program,
    /// How many of its columns name the row.
    identity: usize,
}

/// `part` as a parameter. Text was folded by its collation, which the
/// column it is compared with shares.
fn value_of(part: &Part) -> Value {
    match part {
        Part::Int(i) => Value::Integer(*i),
        Part::Real(bits) => Value::Real(f64::from_bits(*bits)),
        Part::Text(s) => Value::Text(s.as_str().into()),
        Part::Blob(b) => Value::Blob(b.clone().into()),
    }
}

impl RowEngine {
    /// How to look up the child rows of `key`, `None` when that would not
    /// read an index, or would not compare as the parent column does.
    pub(super) fn child_lookup(&self, key: &Key) -> Result<Option<Lookup>, EngineError> {
        let (tables, views) = self.catalog()?;
        let Some(child) = tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(&key.child))
        else {
            return Ok(None);
        };
        let comparable = key.child_columns.iter().zip(&key.comparisons).all(
            |(column, (affinity, collation))| {
                column_index(child, column).is_some_and(|i| {
                    let declared = child.column_types.get(i).map_or("", String::as_str);
                    affinity_of(declared) == *affinity
                        && child.column_collations.get(i).copied().unwrap_or_default() == *collation
                })
            },
        );
        if !comparable || self.has_partial_index(child)? {
            return Ok(None);
        }
        let identity = identity_columns(child)?;
        let mut list = identity.clone();
        list.extend(key.child_columns.iter().map(|c| quoted(c)));
        let wanted: Vec<String> = key
            .child_columns
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{} = ?{}", quoted(c), i.saturating_add(1)))
            .collect();
        let sql = format!(
            "SELECT {} FROM {} WHERE {}",
            list.join(", "),
            quoted(&child.name),
            wanted.join(" AND ")
        );
        let program = compile_statement(&sql, &tables, &views)
            .map_err(|e| EngineError::new(ErrorKind::Compile, e))?;
        let indexed = program.instructions.iter().any(|instruction| {
            instruction.opcode == Opcode::OpenRead
                && child
                    .indexes
                    .iter()
                    .any(|i| u32::try_from(instruction.p2) == Ok(i.root_page))
        });
        Ok(indexed.then_some(Lookup {
            program,
            identity: identity.len(),
        }))
    }

    /// Whether `table` has a `CREATE INDEX ... WHERE`: the planner does not
    /// read the predicate yet (#958), so such an index would hide rows.
    fn has_partial_index(&self, table: &TableSchema) -> Result<bool, EngineError> {
        let unreadable = |e: String| EngineError::new(ErrorKind::Execute, e);
        let pager = self.pager.borrow();
        let mut cursor = TableCursor::new(&*pager, &self.header, 1);
        let mut row = cursor.first_row().map_err(|e| unreadable(e.to_string()))?;
        while let Some(entry) = row {
            let values = decode_record(&entry.payload, self.header.text_encoding)
                .map_err(|e| unreadable(e.to_string()))?;
            if let [Value::Text(kind), _, Value::Text(name), _, Value::Text(sql)] =
                values.as_slice()
            {
                let partial = || {
                    Tokenizer::tokenize(sql)
                        .iter()
                        .any(|t| matches!(t.kind, TokenKind::Keyword(Keyword::WHERE)))
                };
                if &**kind == "index" && name.eq_ignore_ascii_case(&table.name) && partial() {
                    return Ok(true);
                }
            }
            row = cursor.next_row().map_err(|e| unreadable(e.to_string()))?;
        }
        Ok(false)
    }

    /// The child rows of `key` that hold one of `keys`.
    pub(super) fn child_rows(
        &self,
        key: &Key,
        lookup: &Lookup,
        keys: &[&Vec<Part>],
    ) -> Result<Vec<Row>, EngineError> {
        let mut rows = Vec::new();
        for wanted in keys {
            let params: Vec<Value> = wanted.iter().map(value_of).collect();
            let mut vm = self.read_only_vm();
            bind_params(&mut vm, &lookup.program, Some(&params))?;
            let found = execute(&mut vm, &lookup.program)
                .map_err(|e| EngineError::new(ErrorKind::Execute, e))?;
            rows.extend(found.into_iter().map(|cells| {
                row_of(
                    cells.into_iter().map(Cell::from).collect(),
                    lookup.identity,
                    &key.comparisons,
                )
            }));
        }
        Ok(rows)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a test fails by panicking")]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::parser::ast::ForeignKeyAction;
    use crate::value::Collation;
    use crate::vm::row::Affinity;

    /// Which children are looked up through an index and which are scanned.
    #[test]
    fn only_a_fitting_index_is_used() {
        let path =
            std::env::temp_dir().join(format!("db-core-fk-lookup-{}.db", std::process::id()));
        std::fs::remove_file(&path).ok();
        let mut engine = RowEngine::create(&path, Default::default(), "").unwrap();
        engine
            .run_query(
                "CREATE TABLE p(id INTEGER PRIMARY KEY, a TEXT, b TEXT, UNIQUE(a, b));
                 CREATE TABLE kid(x INTEGER REFERENCES p);
                 CREATE INDEX i1 ON kid(x);
                 CREATE TABLE pair(a TEXT, b TEXT, FOREIGN KEY(a, b) REFERENCES p(a, b));
                 CREATE INDEX i2 ON pair(b, a);
                 CREATE TABLE bare(x INTEGER REFERENCES p);
                 CREATE TABLE other_affinity(x TEXT REFERENCES p);
                 CREATE INDEX i3 ON other_affinity(x);",
            )
            .unwrap();
        let used = |engine: &RowEngine, child: &str, columns: &[&str], parent: &[&str]| {
            let text = (Affinity::Text, Collation::Binary);
            let integer = (Affinity::Integer, Collation::Binary);
            let key = Key {
                child: child.to_string(),
                child_columns: columns.iter().map(|c| c.to_string()).collect(),
                parent: "p".to_string(),
                parent_columns: parent.iter().map(|c| c.to_string()).collect(),
                comparisons: parent
                    .iter()
                    .map(|c| if *c == "id" { integer } else { text })
                    .collect(),
                deferred: false,
                on_delete: ForeignKeyAction::NoAction,
                on_update: ForeignKeyAction::NoAction,
                parent_deleted: true,
                parent_updated: false,
            };
            engine.child_lookup(&key).unwrap().is_some()
        };
        assert!(used(&engine, "kid", &["x"], &["id"]));
        assert!(used(&engine, "pair", &["a", "b"], &["a", "b"]));
        assert!(!used(&engine, "bare", &["x"], &["id"]));
        assert!(!used(&engine, "other_affinity", &["x"], &["id"]));
        drop(engine);
        std::fs::remove_file(&path).ok();
    }
}
