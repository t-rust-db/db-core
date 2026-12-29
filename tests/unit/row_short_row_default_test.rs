// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Rows written before `ALTER TABLE ... ADD COLUMN ... DEFAULT` read the
//! default, as in sqlite3 (#1086). `sqlite3` makes each file and gives the
//! expected answer. Needs `sqlite3` on `PATH`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230); clippy.toml's allow-*-in-tests does not reach helper fns outside #[test]"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine};
use db_core::storage::row::btree::TableCursor;
use db_core::storage::row::schema::read_schema_and_views;
use db_core::vm::row::{Instruction, Opcode, Program};

fn sqlite3(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .args(["-batch", "-bail"])
        .arg(db)
        .arg(sql)
        .output()
        .expect("sqlite3 on PATH");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A database file made by sqlite3, removed on drop.
struct Db(PathBuf);

impl Db {
    fn new(sql: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "db-core-short-row-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::remove_file(&path).ok();
        sqlite3(&path, sql);
        Db(path)
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

/// Rows as sqlite3's list mode prints them, with `quote()`d columns.
fn rows(e: &mut RowEngine, sql: &str) -> String {
    e.run_query(sql)
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
        .rows
        .iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .map(|cell| match cell {
                    Cell::Int(i) => i.to_string(),
                    Cell::Text(t) => t.to_string(),
                    other => format!("{other:?}"),
                })
                .collect();
            format!("{}\n", cells.join("|"))
        })
        .collect()
}

fn assert_same(db: &Db, e: &mut RowEngine, sql: &str) {
    let want = sqlite3(&db.0, sql);
    assert!(!want.is_empty(), "vacuous: {sql}");
    assert_eq!(rows(e, sql), want, "{sql}");
}

const ADDED: &str = "
    ALTER TABLE t ADD COLUMN s TEXT DEFAULT 'linux';
    ALTER TABLE t ADD COLUMN i INTEGER DEFAULT -5;
    ALTER TABLE t ADD COLUMN r REAL DEFAULT 2;
    ALTER TABLE t ADD COLUMN x TEXT DEFAULT 7;
    ALTER TABLE t ADD COLUMN n INTEGER DEFAULT '12';
    ALTER TABLE t ADD COLUMN b BLOB DEFAULT x'0aff';
    ALTER TABLE t ADD COLUMN f DEFAULT TRUE;
    ALTER TABLE t ADD COLUMN z TEXT;";

const QUOTED: &str = "SELECT id, quote(s), quote(i), quote(r), quote(x), quote(n), quote(b), \
                      quote(f), quote(z) FROM t ORDER BY id";

#[test]
fn older_rows_read_the_defaults_in_both_table_layouts() {
    for table in [
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT)",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT) WITHOUT ROWID",
    ] {
        let db = Db::new(&format!(
            "{table}; INSERT INTO t VALUES (1, 'one'), (2, NULL); {ADDED}
             INSERT INTO t(id, a, s) VALUES (3, 'three', NULL);"
        ));
        let mut e = RowEngine::open(&db.0).unwrap();
        assert_same(&db, &mut e, QUOTED);
        assert_same(
            &db,
            &mut e,
            "SELECT id FROM t WHERE s = 'linux' ORDER BY id",
        );
        assert_same(&db, &mut e, "SELECT SUM(i), COUNT(s), MAX(x) FROM t");
        assert_same(
            &db,
            &mut e,
            "SELECT p.id, q.id FROM t p JOIN t q ON p.s = q.s AND p.id < q.id ORDER BY 1, 2",
        );
    }
}

/// Writes through db-core keep the defaults and leave a file sqlite3 accepts,
/// including an index over an added column.
#[test]
fn writes_keep_the_defaults() {
    let db = Db::new(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT);
         INSERT INTO t VALUES (1, 'one'), (2, 'two'), (3, 'three');
         ALTER TABLE t ADD COLUMN s TEXT DEFAULT 'linux';
         CREATE INDEX t_s ON t(s);",
    );
    let mut e = RowEngine::open(&db.0).unwrap();
    assert_same(
        &db,
        &mut e,
        "SELECT id FROM t WHERE s = 'linux' ORDER BY id",
    );
    e.run_query("UPDATE t SET a = 'uno' WHERE id = 1").unwrap();
    e.run_query("DELETE FROM t WHERE id = 2").unwrap();
    e.run_query("CREATE INDEX t_as ON t(a, s)").unwrap();
    drop(e);
    assert_eq!(sqlite3(&db.0, "PRAGMA integrity_check"), "ok\n");
    assert_eq!(
        sqlite3(&db.0, "SELECT id, a, s FROM t ORDER BY id"),
        "1|uno|linux\n3|three|linux\n"
    );
}

/// A program built outside db-core sees the default too.
#[test]
fn a_program_reads_the_default() {
    let db = Db::new(
        "CREATE TABLE t(id INTEGER PRIMARY KEY);
         INSERT INTO t VALUES (1);
         ALTER TABLE t ADD COLUMN s TEXT DEFAULT 'linux';",
    );
    let e = RowEngine::open(&db.0).unwrap();
    let mut cursor = TableCursor::new(e.page_source(), e.header(), 1);
    let (tables, _) = read_schema_and_views(&mut cursor, e.header().text_encoding).unwrap();
    let root = i32::try_from(tables[0].root_page).unwrap();
    let program = Program::new(vec![
        Instruction::new(Opcode::OpenRead, 0, root, 0),
        Instruction::new(Opcode::Rewind, 0, 5, 0),
        Instruction::new(Opcode::Column, 0, 1, 1),
        Instruction::new(Opcode::ResultRow, 1, 1, 0),
        Instruction::new(Opcode::Next, 0, 2, 0),
        Instruction::new(Opcode::Halt, 0, 0, 0),
    ]);
    let result = e.run_program(&program, vec!["s".to_string()]).unwrap();
    assert_eq!(result.rows, vec![vec![Cell::Text("linux".into())]]);
}
