// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `RowEngine::run_program`: a program built outside this crate reads what
//! a `SELECT` reads, and one that could write does not run.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230); clippy.toml's allow-*-in-tests does not reach helper fns outside #[test]"
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine, ErrorKind};
use db_core::storage::row::btree::TableCursor;
use db_core::storage::row::schema::read_schema_and_views;
use db_core::vm::row::{Instruction, Opcode, Program};

/// A scratch directory, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "db-core-run-program-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    /// A database `name` holding `t` with rows 1 `one` and 2 `two`.
    fn database(&self, name: &str) -> RowEngine {
        RowEngine::create(
            &self.0.join(name),
            Default::default(),
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT);\
             INSERT INTO t VALUES (1, 'one');\
             INSERT INTO t VALUES (2, 'two');",
        )
        .expect("create")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn root_of_t(e: &RowEngine) -> u32 {
    let mut cursor = TableCursor::new(e.page_source(), e.header(), 1);
    let (tables, _) = read_schema_and_views(&mut cursor, e.header().text_encoding).unwrap();
    tables.iter().find(|t| t.name == "t").unwrap().root_page
}

/// `SELECT id, a FROM t`, on the database at index `database`.
fn scan(root: u32, database: i32) -> Program {
    Program::new(vec![
        Instruction::new(Opcode::OpenRead, 0, i32::try_from(root).unwrap(), database),
        Instruction::new(Opcode::Rewind, 0, 6, 0),
        Instruction::new(Opcode::Rowid, 0, 1, 0),
        Instruction::new(Opcode::Column, 0, 1, 2),
        Instruction::new(Opcode::ResultRow, 1, 2, 0),
        Instruction::new(Opcode::Next, 0, 2, 0),
        Instruction::new(Opcode::Halt, 0, 0, 0),
    ])
}

fn names() -> Vec<String> {
    vec!["id".to_string(), "a".to_string()]
}

fn row(id: i64, a: &str) -> Vec<Cell> {
    vec![Cell::Int(id), Cell::Text(a.into())]
}

#[test]
fn a_program_reads_a_table_under_the_given_column_names() {
    let dir = Dir::new();
    let e = dir.database("m.db");
    let result = e.run_program(&scan(root_of_t(&e), 0), names()).unwrap();
    assert_eq!(result.columns, names());
    assert_eq!(result.rows, vec![row(1, "one"), row(2, "two")]);
}

#[test]
fn a_program_sees_the_open_transaction() {
    let dir = Dir::new();
    let mut e = dir.database("m.db");
    let root = root_of_t(&e);
    e.run_query("BEGIN").unwrap();
    e.run_query("INSERT INTO t VALUES (3, 'three')").unwrap();
    let result = e.run_program(&scan(root, 0), names()).unwrap();
    assert_eq!(result.rows.len(), 3);
    e.run_query("ROLLBACK").unwrap();
    let result = e.run_program(&scan(root, 0), names()).unwrap();
    assert_eq!(result.rows.len(), 2);
}

#[test]
fn a_program_reads_an_attached_database() {
    let dir = Dir::new();
    let mut other = dir.database("x.db");
    other.run_query("DELETE FROM t WHERE id = 1").unwrap();
    let root = root_of_t(&other);
    drop(other);
    let mut e = dir.database("m.db");
    e.run_query(&format!("ATTACH '{}' AS x", dir.0.join("x.db").display()))
        .unwrap();
    // Attached files start at database index 2.
    let result = e.run_program(&scan(root, 2), names()).unwrap();
    assert_eq!(result.rows, vec![row(2, "two")]);
}

#[test]
fn a_program_with_a_write_opcode_does_not_run() {
    let dir = Dir::new();
    let e = dir.database("m.db");
    let file = dir.0.join("m.db");
    let before = std::fs::read(&file).unwrap();
    for opcode in [
        Opcode::OpenWrite,
        Opcode::Insert,
        Opcode::Update,
        Opcode::Delete,
        Opcode::IdxDelete,
        Opcode::CreateTable,
        Opcode::DropTable,
        Opcode::Transaction,
        Opcode::AutoCommit,
        Opcode::SetJournalMode,
        Opcode::Checkpoint,
    ] {
        // The write sits after `Halt`: the refusal does not depend on the
        // program reaching it.
        let mut program = scan(root_of_t(&e), 0);
        program.push(Instruction::new(opcode, 0, 0, 0));
        let error = e.run_program(&program, names()).expect_err("refused");
        assert_eq!(error.kind, ErrorKind::Unsupported, "{opcode:?}: {error}");
    }
    assert_eq!(std::fs::read(&file).unwrap(), before);
}

#[test]
fn a_column_name_per_result_value_is_required() {
    let dir = Dir::new();
    let e = dir.database("m.db");
    let error = e
        .run_program(&scan(root_of_t(&e), 0), vec!["id".to_string()])
        .expect_err("two values, one name");
    assert_eq!(error.kind, ErrorKind::Compile);
}

#[test]
fn a_failing_program_is_an_execute_error() {
    let dir = Dir::new();
    let e = dir.database("m.db");
    let program = Program::new(vec![Instruction::new(Opcode::Rewind, 9, 0, 0)]);
    let error = e
        .run_program(&program, Vec::new())
        .expect_err("no cursor 9");
    assert_eq!(error.kind, ErrorKind::Execute);
}
