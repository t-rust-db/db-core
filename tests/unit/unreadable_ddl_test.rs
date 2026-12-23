// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! A table whose stored `CREATE TABLE` text the parser cannot read is
//! refused, and the file is left as it was (#1067). The databases are
//! made with the `sqlite3` CLI; without it these tests check nothing.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230)"
)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use db_core::engine::row::RowEngine;
use db_core::engine::Engine;

static NEXT: AtomicU32 = AtomicU32::new(0);

/// `u`'s `ON CONFLICT` clause is one the parser does not read.
const SCHEMA: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, u TEXT UNIQUE ON CONFLICT REPLACE);
    CREATE INDEX t_u ON t(u);
    CREATE TABLE w(a TEXT UNIQUE ON CONFLICT IGNORE, b TEXT, PRIMARY KEY(b)) WITHOUT ROWID;
    CREATE TABLE ok(id INTEGER PRIMARY KEY, v TEXT);
    INSERT INTO t VALUES(10,'a'),(20,'b');
    INSERT INTO w VALUES('x','k');
    INSERT INTO ok VALUES(1,'one');";

struct TempDb(PathBuf);

impl TempDb {
    /// `None` when the `sqlite3` CLI is not installed.
    fn new() -> Option<Self> {
        let path = std::env::temp_dir().join(format!(
            "db-core-unreadable-ddl-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::remove_file(&path).ok();
        let out = Command::new("sqlite3")
            .arg(&path)
            .arg(SCHEMA)
            .output()
            .ok()?;
        assert!(out.status.success(), "{out:?}");
        Some(TempDb(path))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

#[test]
fn every_statement_on_the_table_is_refused_and_the_file_is_unchanged() {
    let Some(db) = TempDb::new() else { return };
    let before = std::fs::read(&db.0).unwrap();
    let mut engine = RowEngine::open(&db.0).expect("open");
    for sql in [
        "SELECT id, u FROM t",
        "SELECT count(*) FROM t",
        "SELECT u FROM t WHERE u = 'a'",
        "SELECT v FROM ok WHERE id IN (SELECT id FROM t)",
        "SELECT ok.v FROM ok JOIN t ON t.id = ok.id",
        "SELECT a, b FROM w",
        "INSERT INTO t VALUES (30, 'c')",
        "INSERT INTO ok SELECT id, u FROM t",
        "UPDATE t SET u = 'z' WHERE id = 10",
        "DELETE FROM t WHERE id = 10",
        "DELETE FROM t",
        "DELETE FROM w WHERE b = 'k'",
        "CREATE INDEX t_u2 ON t(u)",
        "DROP INDEX t_u",
        "DROP TABLE t",
        "ANALYZE",
    ] {
        let error = engine.run_query(sql).expect_err(sql).to_string();
        assert!(error.contains("ON CONFLICT resolution"), "{sql}: {error}");
    }
    drop(engine);
    assert!(before == std::fs::read(&db.0).unwrap(), "the file changed");
}

#[test]
fn other_tables_keep_working() {
    let Some(db) = TempDb::new() else { return };
    let mut engine = RowEngine::open(&db.0).expect("open");
    engine
        .run_query("INSERT INTO ok VALUES (2, 'two')")
        .unwrap();
    engine.run_query("DELETE FROM ok WHERE id = 1").unwrap();
    let rows = engine.run_query("SELECT id, v FROM ok").unwrap().rows;
    assert_eq!(rows.len(), 1);
}
