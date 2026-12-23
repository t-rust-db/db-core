// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Foreign key enforcement (#1065): with `PRAGMA foreign_keys` on, each
//! statement succeeds or fails as it does in sqlite3 and leaves the same
//! rows. The comparison uses the `sqlite3` CLI; without it they check
//! nothing.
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
use db_core::engine::{Cell, Engine, ErrorKind};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TempDb(PathBuf);

impl TempDb {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "db-core-fke-{}-{}.db",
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

/// `(succeeded, stdout, stderr)`; `None` when the CLI is not installed.
fn cli(path: &Path, sql: &str) -> Option<(bool, String, String)> {
    let out = Command::new("sqlite3").arg(path).arg(sql).output().ok()?;
    Some((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// Builds `setup` twice with sqlite3, then runs each statement with
/// enforcement on: db-core on one file, sqlite3 on the other. They must
/// agree on success, on the error text, and on every table afterwards.
fn differential(setup: &str, tables: &[&str], statements: &[&str]) {
    let (ours, theirs) = (TempDb::new(), TempDb::new());
    for db in [&ours, &theirs] {
        let Some((ok, _, err)) = cli(&db.0, setup) else {
            return;
        };
        assert!(ok, "{setup}: {err}");
    }
    let mut engine = RowEngine::open(&ours.0).expect("open");
    engine.run_query("PRAGMA foreign_keys = ON").unwrap();
    for sql in statements {
        let result = engine.run_query(sql);
        let (ok, _, err) = cli(&theirs.0, &format!("PRAGMA foreign_keys=ON; {sql}")).unwrap();
        match &result {
            Ok(_) => assert!(ok, "{sql}: db-core accepted, sqlite3 said {err}"),
            Err(e) => {
                assert!(!ok, "{sql}: sqlite3 accepted, db-core said {e}");
                let message = e.to_string();
                let reason = [
                    "FOREIGN KEY constraint failed",
                    "foreign key mismatch",
                    "no such table",
                ]
                .into_iter()
                .find(|r| err.contains(r))
                .unwrap_or_else(|| panic!("{sql}: unexpected sqlite3 error {err}"));
                assert!(message.contains(reason), "{sql}: {message} vs {err}");
            }
        }
        for table in tables {
            let query = format!("SELECT * FROM {table} ORDER BY 1, 2");
            assert_eq!(
                cli(&ours.0, &query).unwrap().1,
                cli(&theirs.0, &query).unwrap().1,
                "{table} after {sql}"
            );
        }
        assert_eq!(cli(&ours.0, "PRAGMA integrity_check").unwrap().1, "ok\n");
    }
}

const PARENT_CHILD: &str = "CREATE TABLE p(id INTEGER PRIMARY KEY, code TEXT UNIQUE, n);
    CREATE TABLE c(id INTEGER PRIMARY KEY, pid REFERENCES p, code TEXT REFERENCES p(code));
    INSERT INTO p VALUES (1,'a',0),(2,'b',0),(3,NULL,0);
    INSERT INTO c VALUES (10,1,'A'),(11,NULL,NULL),(12,99,NULL);";

#[test]
fn child_writes_need_a_parent() {
    differential(
        PARENT_CHILD,
        &["p", "c"],
        &[
            "INSERT INTO c VALUES (20,2,'B')",
            "INSERT INTO c VALUES (21,7,NULL)",
            "INSERT INTO c VALUES (22,'2',NULL)",
            "INSERT INTO c VALUES (23,2.0,NULL)",
            "INSERT INTO c VALUES (24,NULL,'zz')",
            "INSERT OR IGNORE INTO c VALUES (25,7,NULL)",
            "INSERT INTO c VALUES (26,1,NULL),(27,8,NULL)",
            "UPDATE c SET pid = 3 WHERE id = 10",
            "UPDATE c SET pid = 50 WHERE id = 10",
            // A row that was already orphaned.
            "UPDATE c SET code = 'a' WHERE id = 12",
            "UPDATE c SET pid = 98 WHERE id = 12",
            "INSERT INTO c VALUES (28,99,NULL)",
            "DELETE FROM c WHERE id = 12",
        ],
    );
}

#[test]
fn parent_writes_may_not_orphan_children() {
    differential(
        PARENT_CHILD,
        &["p", "c"],
        &[
            "DELETE FROM p WHERE id = 1",
            "DELETE FROM p WHERE id = 2",
            "INSERT INTO c VALUES (10,1,NULL) ON CONFLICT(id) DO UPDATE SET pid = 50",
            "INSERT INTO p VALUES (1,'a',0) ON CONFLICT(id) DO UPDATE SET n = 9",
            "INSERT INTO p VALUES (1,'a',0) ON CONFLICT(id) DO UPDATE SET id = 40",
            "UPDATE p SET id = 4 WHERE id = 1",
            "UPDATE p SET n = 1",
            "UPDATE p SET code = 'A' WHERE id = 1",
            "UPDATE p SET code = 'q' WHERE id = 1",
            "INSERT OR REPLACE INTO p VALUES (1,'a',5)",
            "INSERT OR REPLACE INTO p VALUES (1,'z',5)",
            "DELETE FROM p",
            "DROP TABLE p",
            "DELETE FROM c",
            "DROP TABLE p",
            "INSERT INTO c VALUES (30,NULL,NULL)",
            "INSERT INTO c VALUES (31,1,NULL)",
            "DROP TABLE c",
        ],
    );
}

#[test]
fn self_references_are_judged_at_the_end_of_the_statement() {
    for action in ["", "ON DELETE RESTRICT"] {
        differential(
            &format!("CREATE TABLE n(id INTEGER PRIMARY KEY, up REFERENCES n {action});"),
            &["n"],
            &[
                "INSERT INTO n VALUES (2,1),(1,NULL)",
                "INSERT INTO n VALUES (3,3)",
                "INSERT INTO n VALUES (4,9)",
                "DELETE FROM n WHERE id = 1",
                "DELETE FROM n",
            ],
        );
    }
}

#[test]
fn composite_keys_and_unusable_parents() {
    differential(
        "CREATE TABLE p(a, b, x, PRIMARY KEY(a, b));
         CREATE TABLE c(m, n, FOREIGN KEY(n, m) REFERENCES p(b, a));
         CREATE TABLE d(v REFERENCES nowhere);
         CREATE TABLE e(v REFERENCES p(x));
         CREATE TABLE f(v INTEGER REFERENCES w(k));
         CREATE TABLE w(k TEXT, z);
         CREATE UNIQUE INDEX wk ON w(k);
         CREATE TABLE q(k TEXT UNIQUE COLLATE NOCASE);
         CREATE TABLE g(v REFERENCES q(k));
         INSERT INTO q VALUES ('Abc');
         INSERT INTO p VALUES (1,2,0);
         INSERT INTO w VALUES ('5',0);",
        &["p", "c", "d", "e", "f", "g"],
        &[
            "INSERT INTO c VALUES (1,2)",
            "INSERT INTO c VALUES (2,1)",
            "INSERT INTO c VALUES (NULL,1)",
            "DELETE FROM p",
            "INSERT INTO d VALUES (NULL)",
            "DELETE FROM d",
            "INSERT INTO e VALUES (0)",
            "INSERT INTO f VALUES (5)",
            "INSERT INTO f VALUES (6)",
            "INSERT INTO g VALUES ('aBC')",
            "INSERT INTO g VALUES ('abd')",
            "DROP TABLE d",
        ],
    );
}

#[test]
fn other_shapes_of_write_are_checked_too() {
    differential(
        "CREATE TABLE p(k TEXT PRIMARY KEY, n) WITHOUT ROWID;
         CREATE TABLE c(id INTEGER PRIMARY KEY, k REFERENCES p, u UNIQUE) WITHOUT ROWID;
         CREATE TABLE r(k REFERENCES p ON DELETE RESTRICT);
         INSERT INTO p VALUES ('a',0),('b',0),('z',0);
         INSERT INTO c VALUES (1,'a',1);
         INSERT INTO r VALUES ('z');",
        &["p", "c", "r"],
        &[
            "INSERT INTO c VALUES (2,'nope',2)",
            "DELETE FROM p WHERE k = 'a'",
            "INSERT INTO c SELECT 3, k || 'x', 3 FROM p WHERE k = 'b'",
            "WITH x(v) AS (SELECT 'nope') INSERT INTO c SELECT 4, v, 4 FROM x",
            "UPDATE p SET k = 'q' WHERE k = 'a'",
            "UPDATE p SET n = 2 WHERE k = 'a'",
            "DELETE FROM p WHERE k = 'z'",
            "DELETE FROM p WHERE k = 'b'",
            "DROP TABLE p",
        ],
    );
}

#[test]
fn an_attached_database_enforces_its_own_keys() {
    let (_main, mut engine) = created("CREATE TABLE unrelated(x)");
    let (other, _) =
        created("CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(pid REFERENCES p)");
    engine
        .run_query(&format!("ATTACH '{}' AS two", other.0.display()))
        .unwrap();
    engine.run_query("PRAGMA foreign_keys = ON").unwrap();
    let err = engine.run_query("INSERT INTO c VALUES (1)").unwrap_err();
    assert!(
        err.to_string().contains("FOREIGN KEY constraint failed"),
        "{err}"
    );
    assert!(engine.run_query("SELECT * FROM c").unwrap().rows.is_empty());
}

#[test]
fn a_transaction_keeps_its_earlier_statements() {
    let db = TempDb::new();
    let mut engine = RowEngine::open(&db.0)
        .or_else(|_| RowEngine::create(&db.0, Default::default(), ""))
        .unwrap();
    engine
        .run_query("CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(pid REFERENCES p)")
        .unwrap();
    engine.run_query("PRAGMA foreign_keys = ON").unwrap();
    engine
        .run_query("BEGIN; INSERT INTO p VALUES (1); INSERT INTO c VALUES (1)")
        .unwrap();
    assert!(engine.run_query("INSERT INTO c VALUES (1),(2)").is_err());
    engine.run_query("COMMIT").unwrap();
    let rows = engine.run_query("SELECT pid FROM c").unwrap().rows;
    assert_eq!(rows, vec![vec![Cell::Int(1)]]);
}

fn created(schema: &str) -> (TempDb, RowEngine) {
    let db = TempDb::new();
    let mut engine = RowEngine::create(&db.0, Default::default(), "").unwrap();
    engine.run_query(schema).unwrap();
    (db, engine)
}

fn unsupported(engine: &mut RowEngine, sql: &str) {
    let err = engine.run_query(sql).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported, "{sql}: {err}");
}

#[test]
fn actions_and_deferred_violations_are_refused() {
    let (_db, mut engine) = created(
        "CREATE TABLE p(id INTEGER PRIMARY KEY, n);
         CREATE TABLE c(pid REFERENCES p ON DELETE CASCADE ON UPDATE SET NULL);
         CREATE TABLE d(pid REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES (1,0),(2,0); INSERT INTO c VALUES (1);
         PRAGMA foreign_keys = ON",
    );
    unsupported(&mut engine, "DELETE FROM p WHERE id = 1");
    unsupported(&mut engine, "UPDATE p SET id = 3 WHERE id = 1");
    unsupported(&mut engine, "INSERT OR REPLACE INTO p VALUES (1,1)");
    engine
        .run_query("UPDATE p SET n = 1; DELETE FROM p WHERE id = 2")
        .unwrap();
    assert!(engine
        .run_query("INSERT INTO d VALUES (9)")
        .unwrap_err()
        .to_string()
        .contains("FOREIGN KEY constraint failed"));
    engine.run_query("BEGIN").unwrap();
    unsupported(&mut engine, "INSERT INTO d VALUES (9)");
    engine.run_query("ROLLBACK").unwrap();
    // sqlite3 applies RESTRICT to the row a REPLACE removes, even when the
    // same key is written back.
    engine
        .run_query("CREATE TABLE r(pid REFERENCES p ON DELETE RESTRICT); INSERT INTO r VALUES (1)")
        .unwrap();
    unsupported(&mut engine, "INSERT OR REPLACE INTO p VALUES (1,1)");
}

#[test]
fn pragmas_answer_as_sqlite3() {
    let schema = "CREATE TABLE p(id INTEGER PRIMARY KEY, k UNIQUE);
        CREATE TABLE c(a REFERENCES p, b REFERENCES p(k) ON DELETE CASCADE ON UPDATE SET NULL,
            FOREIGN KEY(a, b) REFERENCES p(id, k) MATCH FULL);";
    let db = TempDb::new();
    let Some((ok, _, err)) = cli(&db.0, schema) else {
        return;
    };
    assert!(ok, "{err}");
    let mut engine = RowEngine::open(&db.0).unwrap();
    for sql in [
        "PRAGMA foreign_key_list(c)",
        "PRAGMA foreign_key_list = p",
        "PRAGMA foreign_key_list(missing)",
    ] {
        let ours: String = engine
            .run_query(sql)
            .unwrap()
            .rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .map(|c| match c {
                        Cell::Int(i) => i.to_string(),
                        Cell::Text(s) => s.clone(),
                        _ => String::new(),
                    })
                    .collect();
                format!("{}\n", cells.join("|"))
            })
            .collect();
        assert_eq!(ours, cli(&db.0, sql).unwrap().1, "{sql}");
    }
    let setting = |engine: &mut RowEngine| {
        engine.run_query("PRAGMA foreign_keys").unwrap().rows[0][0].clone()
    };
    assert_eq!(setting(&mut engine), Cell::Int(0));
    for (value, expected) in [
        ("ON", 1),
        ("off", 0),
        ("yes", 1),
        ("no", 0),
        ("true", 1),
        ("0", 0),
    ] {
        engine
            .run_query(&format!("PRAGMA foreign_keys = {value}"))
            .unwrap();
        assert_eq!(setting(&mut engine), Cell::Int(expected), "{value}");
    }
    // Ignored inside a transaction.
    engine.run_query("BEGIN; PRAGMA foreign_keys(1)").unwrap();
    assert_eq!(setting(&mut engine), Cell::Int(0));
}
