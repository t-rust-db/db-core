// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! A database with a partial index (`CREATE INDEX ... WHERE`), which
//! `sqlite3` creates and this engine cannot evaluate (#958): reads ignore
//! the index, writes to its table are refused, and the file stays sound.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230)"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine};

struct TempDb(PathBuf);

impl TempDb {
    /// A database built by `sqlite3` from `setup`.
    fn new(setup: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "db-core-partial-index-{}-{n}.db",
            std::process::id()
        ));
        std::fs::remove_file(&path).ok();
        let db = Self(path);
        cli(&db.0, setup);
        db
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

fn cli(path: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg(path)
        .arg(sql)
        .output()
        .expect("sqlite3 runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn rows(db: &mut RowEngine, sql: &str) -> Vec<Vec<Cell>> {
    db.run_query(sql).expect(sql).rows
}

const SETUP: &str = "CREATE TABLE t(a, b);
    CREATE INDEX i ON t(a) WHERE b > 0;
    INSERT INTO t VALUES (1, -1), (1, 5), (2, -3);";

#[test]
fn reads_see_every_row() {
    let db = TempDb::new(SETUP);
    let mut engine = RowEngine::open(&db.0).expect("open");
    assert_eq!(
        rows(&mut engine, "SELECT a FROM t ORDER BY a"),
        [1, 1, 2].map(|a| vec![Cell::Int(a)])
    );
    assert_eq!(
        rows(&mut engine, "SELECT b FROM t WHERE a = 2"),
        [vec![Cell::Int(-3)]]
    );
}

#[test]
fn writes_are_refused_and_change_nothing() {
    let db = TempDb::new(SETUP);
    let mut engine = RowEngine::open(&db.0).expect("open");
    for sql in [
        "INSERT INTO t VALUES (1, -1)",
        "UPDATE t SET b = 1",
        "DELETE FROM t WHERE a = 1",
        "DELETE FROM t",
    ] {
        let err = engine.run_query(sql).expect_err(sql).to_string();
        assert!(err.contains("index i is partial"), "{sql}: {err}");
    }
    drop(engine);
    assert_eq!(cli(&db.0, "SELECT count(*) FROM t"), "3");
    assert_eq!(cli(&db.0, "PRAGMA integrity_check"), "ok");
}

#[test]
fn a_without_rowid_table_is_refused_too() {
    let db = TempDb::new(
        "CREATE TABLE w(a PRIMARY KEY, b) WITHOUT ROWID;
         CREATE INDEX i ON w(b) WHERE b > 0;",
    );
    let mut engine = RowEngine::open(&db.0).expect("open");
    for sql in [
        "INSERT INTO w VALUES (1, 1)",
        "UPDATE w SET b = 1",
        "DELETE FROM w",
    ] {
        let err = engine.run_query(sql).expect_err(sql).to_string();
        assert!(err.contains("index i is partial"), "{sql}: {err}");
    }
}

#[test]
fn dropping_the_index_or_the_table_frees_its_pages() {
    let db = TempDb::new(SETUP);
    let mut engine = RowEngine::open(&db.0).expect("open");
    let err = engine
        .run_query("CREATE INDEX i ON t(b)")
        .expect_err("name is taken")
        .to_string();
    assert!(err.contains("already exists"), "{err}");
    rows(&mut engine, "DROP INDEX i");
    rows(&mut engine, "INSERT INTO t VALUES (3, 3)");
    drop(engine);
    assert_eq!(cli(&db.0, "PRAGMA integrity_check"), "ok");

    let db = TempDb::new(SETUP);
    let mut engine = RowEngine::open(&db.0).expect("open");
    rows(&mut engine, "DROP TABLE t");
    drop(engine);
    assert_eq!(cli(&db.0, "SELECT count(*) FROM sqlite_master"), "0");
    assert_eq!(cli(&db.0, "PRAGMA integrity_check"), "ok");
}

#[test]
fn a_partial_unique_index_is_no_parent_key() {
    let db = TempDb::new(
        "CREATE TABLE p(a, b);
         CREATE UNIQUE INDEX u ON p(a) WHERE b > 0;
         CREATE TABLE c(x REFERENCES p(a));",
    );
    let mut engine = RowEngine::open(&db.0).expect("open");
    rows(&mut engine, "PRAGMA foreign_keys = ON");
    let err = engine
        .run_query("INSERT INTO c VALUES (1)")
        .expect_err("no parent key")
        .to_string();
    assert!(err.contains("foreign key mismatch"), "{err}");
}
