// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Foreign key declarations (#1065, slice 1): they are parsed, checked as
//! sqlite3 checks them, and not enforced, which is sqlite3's default. The
//! comparison tests use the `sqlite3` CLI; without it they check nothing.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230)"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use db_core::engine::row::RowEngine;
use db_core::engine::Engine;
use db_core::parser::row::{parse_create_table, ParseOutcome};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TempDb(PathBuf);

impl TempDb {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "db-core-fk-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::remove_file(&path).ok();
        TempDb(path)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

/// `None` when the `sqlite3` CLI is not installed.
fn sqlite3(path: &Path, sql: &str) -> Option<String> {
    let out = Command::new("sqlite3").arg(path).arg(sql).output().ok()?;
    assert!(out.status.success(), "{sql}: {out:?}");
    Some(String::from_utf8(out.stdout).unwrap())
}

const SCHEMA: &str = "CREATE TABLE p(id INTEGER PRIMARY KEY, code TEXT UNIQUE);
    CREATE TABLE c(
        id INTEGER PRIMARY KEY,
        u TEXT UNIQUE,
        pid INTEGER REFERENCES p ON DELETE CASCADE ON UPDATE SET NULL MATCH FULL
            DEFERRABLE INITIALLY DEFERRED NOT NULL,
        code TEXT CONSTRAINT k REFERENCES p(code) NOT DEFERRABLE,
        unique_id INTEGER,
        CONSTRAINT fk FOREIGN KEY (pid, code) REFERENCES p(id, code) ON DELETE SET DEFAULT);
    CREATE TABLE w(a INTEGER REFERENCES p, b TEXT, PRIMARY KEY(b),
        FOREIGN KEY(a) REFERENCES p(id)) WITHOUT ROWID;";

const ROWS: &str = "INSERT INTO p VALUES (1,'a'),(2,'b');
    INSERT INTO c VALUES (10,'x',1,'a',5),(20,'y',99,'zz',6);
    INSERT INTO w VALUES (1,'k'),(7,'l');";

const DUMP: &str = "SELECT * FROM p ORDER BY id; SELECT * FROM c ORDER BY id;
    SELECT * FROM w ORDER BY b; SELECT id FROM c WHERE u = 'y';
    SELECT name FROM sqlite_schema ORDER BY name;";

/// Runs `statements` with db-core on one sqlite3-made file and with sqlite3
/// on another, then checks both files answer the same.
fn same_as_sqlite3(statements: &[&str]) {
    let (ours, theirs) = (TempDb::new(), TempDb::new());
    for db in [&ours, &theirs] {
        if sqlite3(&db.0, SCHEMA).is_none() {
            return;
        }
        sqlite3(&db.0, ROWS);
    }
    let mut engine = RowEngine::open(&ours.0).expect("open");
    for sql in statements {
        engine
            .run_query(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        sqlite3(&theirs.0, sql);
        assert_eq!(
            sqlite3(&ours.0, "PRAGMA integrity_check").unwrap(),
            "ok\n",
            "after {sql}"
        );
        assert_eq!(
            sqlite3(&ours.0, DUMP),
            sqlite3(&theirs.0, DUMP),
            "after {sql}"
        );
    }
}

#[test]
fn writes_are_not_enforced_and_match_sqlite3() {
    same_as_sqlite3(&[
        "INSERT INTO c VALUES (30,'z',42,'none',7)",
        "UPDATE c SET u = 'yy', pid = 123 WHERE id = 20",
        "UPDATE p SET id = 5 WHERE id = 1",
        "DELETE FROM p WHERE id = 2",
        "DELETE FROM c WHERE u = 'x'",
        "INSERT INTO w VALUES (8,'m')",
        "DELETE FROM w WHERE b = 'k'",
    ]);
}

#[test]
fn reads_keep_the_rowid_alias() {
    let db = TempDb::new();
    if sqlite3(&db.0, SCHEMA).is_none() {
        return;
    }
    sqlite3(&db.0, ROWS);
    let mut engine = RowEngine::open(&db.0).expect("open");
    let rows = engine
        .run_query("SELECT id FROM c WHERE unique_id = 6")
        .unwrap()
        .rows;
    assert_eq!(format!("{rows:?}"), "[[Int(20)]]");
}

#[test]
fn dropping_a_table_leaves_a_sound_file() {
    let db = TempDb::new();
    if sqlite3(&db.0, SCHEMA).is_none() {
        return;
    }
    sqlite3(&db.0, ROWS);
    let mut engine = RowEngine::open(&db.0).expect("open");
    engine.run_query("DROP TABLE p").unwrap();
    engine.run_query("DROP TABLE c").unwrap();
    drop(engine);
    assert_eq!(sqlite3(&db.0, "PRAGMA integrity_check").unwrap(), "ok\n");
}

#[test]
fn a_table_created_here_is_stored_as_written_and_readable_by_sqlite3() {
    let db = TempDb::new();
    if sqlite3(&db.0, "CREATE TABLE p(x PRIMARY KEY)").is_none() {
        return;
    }
    let ddl = "CREATE TABLE c(a REFERENCES p(x) ON DELETE NO ACTION, b, \
               FOREIGN KEY(b) REFERENCES missing ON UPDATE RESTRICT)";
    let mut engine = RowEngine::open(&db.0).expect("open");
    engine.run_query(ddl).unwrap();
    drop(engine);
    let stored = sqlite3(&db.0, "SELECT sql FROM sqlite_schema WHERE name = 'c'").unwrap();
    assert_eq!(stored, format!("{ddl}\n"));
    assert_eq!(sqlite3(&db.0, "PRAGMA integrity_check").unwrap(), "ok\n");
}

#[test]
fn declarations_sqlite3_refuses_are_refused_with_its_message() {
    let db = TempDb::new();
    if sqlite3(&db.0, "CREATE TABLE p(x)").is_none() {
        return;
    }
    let mut engine = RowEngine::open(&db.0).expect("open");
    for (sql, message) in [
        (
            "CREATE TABLE c(a REFERENCES p(x, y))",
            "foreign key on a should reference only one column of table p",
        ),
        (
            "CREATE TABLE c(a, FOREIGN KEY(zz) REFERENCES p(x))",
            "unknown column \"zz\" in foreign key definition",
        ),
        (
            "CREATE TABLE c(a, b, FOREIGN KEY(a, b) REFERENCES p(x))",
            "number of columns in foreign key does not match",
        ),
    ] {
        let error = engine.run_query(sql).expect_err(sql).to_string();
        assert!(error.contains(message), "{sql}: {error}");
    }
}

#[test]
fn the_printed_form_parses_back_to_the_same_tree() {
    for sql in [
        "CREATE TABLE c(a REFERENCES p)",
        "CREATE TABLE c(a REFERENCES p(x) ON INSERT CASCADE ON DELETE SET NULL MATCH simple)",
        "CREATE TABLE c(a REFERENCES p ON UPDATE SET DEFAULT ON UPDATE CASCADE)",
        "CREATE TABLE c(a REFERENCES p DEFERRABLE INITIALLY IMMEDIATE NOT NULL)",
        "CREATE TABLE c(a REFERENCES p NOT DEFERRABLE UNIQUE DEFERRABLE)",
        "CREATE TABLE c(a NOT NULL NOT DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE c(a, b, FOREIGN KEY(a, b) REFERENCES p(x, y) NOT DEFERRABLE)",
    ] {
        let ParseOutcome::Accepted(first) = parse_create_table(sql) else {
            panic!("not accepted: {sql}");
        };
        let printed = first.to_string();
        let ParseOutcome::Accepted(second) = parse_create_table(&printed) else {
            panic!("not accepted: {printed}");
        };
        assert_eq!(second.to_string(), printed, "{sql}");
        assert_eq!(second.constraints.len(), first.constraints.len());
    }
}

#[test]
fn malformed_clauses_are_errors() {
    for sql in [
        "CREATE TABLE c(a, FOREIGN KEY() REFERENCES p)",
        "CREATE TABLE c(a, FOREIGN KEY(a DESC) REFERENCES p)",
        "CREATE TABLE c(a REFERENCES p())",
        "CREATE TABLE c(a REFERENCES p ON SELECT CASCADE)",
        "CREATE TABLE c(a REFERENCES p ON DELETE SET)",
        "CREATE TABLE c(a REFERENCES p DEFERRABLE INITIALLY)",
    ] {
        assert!(
            !matches!(parse_create_table(sql), ParseOutcome::Accepted(_)),
            "{sql}"
        );
    }
}
