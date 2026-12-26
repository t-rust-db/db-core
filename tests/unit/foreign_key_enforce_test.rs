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

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine, ErrorKind};
use db_core::value::Value;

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

/// `cli` with the script on stdin, so an error does not end the run.
fn cli_script(path: &Path, script: &str) -> Option<(bool, String, String)> {
    use std::io::Write;
    let mut child = Command::new("sqlite3")
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(script.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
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
        // Older sqlite3 releases word the depth limit differently.
        let err = err.replace(
            "too many levels of trigger recursion",
            "triggers nested too deep",
        );
        match &result {
            Ok(_) => assert!(ok, "{sql}: db-core accepted, sqlite3 said {err}"),
            Err(e) => {
                assert!(!ok, "{sql}: sqlite3 accepted, db-core said {e}");
                let message = e.to_string();
                let reason = [
                    "FOREIGN KEY constraint failed",
                    "foreign key mismatch",
                    "no such table",
                    "NOT NULL constraint failed",
                    "UNIQUE constraint failed",
                    "CHECK constraint failed",
                    "triggers nested too deep",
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

/// A parent and one child per action, `{rule}` naming the action's event.
fn action_schema(action: &str) -> String {
    format!(
        "CREATE TABLE p(id INTEGER PRIMARY KEY, k TEXT UNIQUE, n);
         CREATE TABLE c(id INTEGER PRIMARY KEY,
             a REFERENCES p ON DELETE {action} ON UPDATE {action},
             b TEXT DEFAULT ('z') REFERENCES p(k) ON DELETE {action} ON UPDATE {action});
         CREATE INDEX ca ON c(a);
         INSERT INTO p VALUES (1,'x',0),(2,'y',0),(3,'z',0),(5,'w',0);
         INSERT INTO c VALUES (10,1,'x'),(11,1,NULL),(12,2,'Y'),(13,NULL,'w');"
    )
}

#[test]
fn delete_and_update_actions_match_sqlite3() {
    for action in ["CASCADE", "SET NULL", "SET DEFAULT"] {
        for statement in [
            "DELETE FROM p WHERE id = 1",
            "DELETE FROM p WHERE id = 3",
            "DELETE FROM p",
            "DROP TABLE p",
            "UPDATE p SET id = 7 WHERE id = 1",
            "UPDATE p SET k = 'q' WHERE id = 2",
            "UPDATE p SET k = 'Y' WHERE id = 2",
            "UPDATE p SET k = NULL WHERE id = 1",
            "UPDATE p SET k = k || k",
            "UPDATE p SET n = 1",
            "UPDATE p SET id = 7, k = 'r' WHERE id = 5",
            "INSERT INTO p VALUES (1,'m',0) ON CONFLICT(id) DO UPDATE SET k = 'm'",
        ] {
            differential(&action_schema(action), &["c"], &[statement]);
        }
    }
}

#[test]
fn actions_chain_through_further_tables() {
    differential(
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE c(id INTEGER PRIMARY KEY, up REFERENCES p ON DELETE CASCADE);
         CREATE TABLE g(id INTEGER PRIMARY KEY, up REFERENCES c ON DELETE SET NULL);
         CREATE TABLE r(up REFERENCES c ON DELETE RESTRICT);
         CREATE TABLE t(id INTEGER PRIMARY KEY, up REFERENCES t ON DELETE CASCADE);
         CREATE TABLE s(id INTEGER PRIMARY KEY, up REFERENCES s ON DELETE SET NULL);
         INSERT INTO p VALUES (1),(2),(3);
         INSERT INTO c VALUES (10,1),(20,2),(30,3);
         INSERT INTO g VALUES (100,10),(200,20);
         INSERT INTO r VALUES (30);
         INSERT INTO t VALUES (1,NULL),(2,1),(3,2),(4,3),(5,NULL);
         INSERT INTO s VALUES (1,NULL),(2,1),(3,2);",
        &["p", "c", "g", "t", "s"],
        &[
            "DELETE FROM p WHERE id = 1",
            "DELETE FROM p WHERE id = 3",
            "DELETE FROM t WHERE id = 1",
            "DELETE FROM s WHERE id = 1",
            "DELETE FROM p WHERE id = 2",
            "DELETE FROM p",
        ],
    );
}

#[test]
fn update_cascades_chain_and_work_on_keyed_tables() {
    differential(
        "CREATE TABLE p(a, b, n, PRIMARY KEY(a, b)) WITHOUT ROWID;
         CREATE TABLE c(a, b, x, PRIMARY KEY(x, a),
             FOREIGN KEY(a, b) REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE) WITHOUT ROWID;
         CREATE TABLE u(k UNIQUE);
         CREATE TABLE v(k UNIQUE REFERENCES u(k) ON UPDATE CASCADE);
         CREATE TABLE w(k REFERENCES v(k) ON UPDATE CASCADE);
         INSERT INTO p VALUES (1,1,0),(1,2,0);
         INSERT INTO c VALUES (1,1,'i'),(1,2,'j');
         INSERT INTO u VALUES (1),(2),(3);
         INSERT INTO v VALUES (1),(2);
         INSERT INTO w VALUES (1),(1),(2);",
        &["p", "c", "u", "v", "w"],
        &[
            "UPDATE p SET b = 9 WHERE b = 1",
            "DELETE FROM p WHERE b = 2",
            "UPDATE u SET k = 8 WHERE k = 1",
            "UPDATE u SET k = k + 10",
            "UPDATE u SET k = 2 WHERE k = 18",
        ],
    );
}

#[test]
fn a_chain_of_actions_is_limited_as_in_sqlite3() {
    for rows in [200, 1200] {
        differential(
            &format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, up REFERENCES t ON DELETE CASCADE);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
                 INSERT INTO t SELECT i, nullif(i - 1, 0) FROM n;"
            ),
            &["t"],
            &["DELETE FROM t WHERE id = 1"],
        );
    }
}

#[test]
fn restrict_applies_to_a_delete_from_a_without_rowid_parent() {
    differential(
        "CREATE TABLE p(k PRIMARY KEY, n) WITHOUT ROWID;
         CREATE TABLE c(a REFERENCES p ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES (1,0),(2,0); INSERT INTO c VALUES (1);",
        &["p", "c"],
        &["DELETE FROM p WHERE k = 1", "DELETE FROM p WHERE k = 2"],
    );
}

#[test]
fn actions_that_break_a_constraint_undo_the_statement() {
    differential(
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE nn(a NOT NULL REFERENCES p ON DELETE SET NULL);
         CREATE TABLE ck(a CHECK(a < 5) REFERENCES p ON UPDATE CASCADE);
         CREATE TABLE dflt(a DEFAULT 99 REFERENCES p ON DELETE SET DEFAULT);
         INSERT INTO p VALUES (1),(2),(3);
         INSERT INTO nn VALUES (1);
         INSERT INTO ck VALUES (2);
         INSERT INTO dflt VALUES (3);",
        &["p", "nn", "ck", "dflt"],
        &[
            "DELETE FROM p WHERE id = 1",
            "UPDATE p SET id = 9 WHERE id = 2",
            "DELETE FROM p WHERE id = 3",
            "DELETE FROM p",
            "DELETE FROM p WHERE id = 2",
        ],
    );
}

#[test]
fn a_transaction_undoes_only_the_statement_whose_action_fails() {
    let (_db, mut engine) = created(
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE c(a REFERENCES p ON DELETE CASCADE);
         CREATE TABLE nn(a NOT NULL REFERENCES p ON DELETE SET NULL);
         INSERT INTO p VALUES (1),(2); INSERT INTO c VALUES (1),(2);
         INSERT INTO nn VALUES (2);
         PRAGMA foreign_keys = ON",
    );
    engine
        .run_query("BEGIN; DELETE FROM p WHERE id = 1")
        .unwrap();
    assert!(engine.run_query("DELETE FROM p WHERE id = 2").is_err());
    engine.run_query("COMMIT").unwrap();
    assert_eq!(
        engine.run_query("SELECT a FROM c").unwrap().rows,
        [vec![Cell::Int(2)]]
    );
}

#[test]
fn an_attached_database_runs_its_own_actions() {
    let (db, mut engine) = created("CREATE TABLE keep(x)");
    let aux = TempDb::new();
    let mut other = RowEngine::create(&aux.0, Default::default(), "").unwrap();
    other
        .run_query(
            "CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(a REFERENCES p ON DELETE CASCADE);
             INSERT INTO p VALUES (1),(2); INSERT INTO c VALUES (1),(2)",
        )
        .unwrap();
    drop(other);
    let attach = format!("ATTACH DATABASE '{}' AS aux", aux.0.display());
    for sql in [
        attach.as_str(),
        "PRAGMA foreign_keys = ON",
        "DELETE FROM aux.p WHERE id = 1",
    ] {
        engine.run_query(sql).unwrap();
    }
    assert_eq!(
        engine.run_query("SELECT a FROM aux.c").unwrap().rows,
        [vec![Cell::Int(2)]]
    );
    drop(engine);
    drop(db);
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
fn a_self_referential_replace_acts_on_the_rows_from_before() {
    for action in ["CASCADE", "SET NULL", "SET DEFAULT", "RESTRICT"] {
        for keys in ["id INTEGER PRIMARY KEY, up", "id INTEGER, up"] {
            let without = if keys.contains("PRIMARY") {
                ""
            } else {
                ", PRIMARY KEY(id)) WITHOUT ROWID; --"
            };
            let setup = format!(
                "CREATE TABLE s({keys} DEFAULT 4 REFERENCES s ON DELETE {action}, v{without});
                 INSERT INTO s VALUES (1,NULL,1),(2,1,2),(3,2,3),(4,NULL,4);"
            );
            for sql in [
                "INSERT OR REPLACE INTO s VALUES (1,NULL,9)",
                "INSERT OR REPLACE INTO s VALUES (1,1,9)",
                "INSERT OR REPLACE INTO s VALUES (1,2,9)",
                "INSERT OR REPLACE INTO s VALUES (2,1,9)",
                "INSERT OR REPLACE INTO s VALUES (7,7,1)",
                "INSERT OR REPLACE INTO s VALUES (7,7,1),(8,7,1)",
            ] {
                differential(&setup, &["s"], &[sql]);
            }
        }
    }
}

#[test]
fn a_self_referential_replace_of_several_rows_acts_row_by_row() {
    for action in ["CASCADE", "SET NULL", "SET DEFAULT"] {
        for keys in ["id INTEGER PRIMARY KEY, up", "id INTEGER, up"] {
            let without = if keys.contains("PRIMARY") {
                ""
            } else {
                ", PRIMARY KEY(id)) WITHOUT ROWID; --"
            };
            let setup = format!(
                "CREATE TABLE s({keys} DEFAULT 3 REFERENCES s ON DELETE {action}, v{without});
                 INSERT INTO s VALUES (1,NULL,1),(2,1,2),(3,NULL,3),(4,3,4);"
            );
            for sql in [
                // The second row removes what the first one refers to.
                "INSERT OR REPLACE INTO s VALUES (5,1,9),(1,NULL,9)",
                // The second removal reaches a row the first one wrote.
                "INSERT OR REPLACE INTO s VALUES (1,NULL,9),(5,1,9),(1,NULL,8)",
                "INSERT OR REPLACE INTO s VALUES (5,1,9),(1,NULL,9),(3,5,9)",
                "INSERT OR REPLACE INTO s VALUES (7,8,1),(8,NULL,1)",
            ] {
                differential(&setup, &["s"], &[sql]);
            }
        }
    }
}

#[test]
fn a_replace_run_row_by_row_counts_and_undoes_as_one_statement() {
    let setup = "CREATE TABLE s(id INTEGER PRIMARY KEY, up REFERENCES s ON DELETE CASCADE);
        INSERT INTO s VALUES (1,NULL),(2,1),(3,NULL)";
    let script = [
        "BEGIN",
        "INSERT OR REPLACE INTO s VALUES (5,1),(1,NULL)",
        "SELECT changes(), total_changes(), last_insert_rowid()",
        // Undone as a whole, leaving the transaction open.
        "INSERT OR REPLACE INTO s VALUES (1,NULL),(6,99)",
        "COMMIT",
        "SELECT id FROM s ORDER BY id",
    ];
    let db = TempDb::new();
    let Some((ok, _, err)) = cli(&db.0, setup) else {
        return;
    };
    assert!(ok, "{err}");
    let mut engine = RowEngine::open(&db.0).unwrap();
    engine.run_query("PRAGMA foreign_keys = ON").unwrap();
    let ours: Vec<String> = script
        .iter()
        .filter_map(|sql| engine.run_query(sql).ok())
        .flat_map(|result| result.rows)
        .map(|row| {
            row.iter()
                .map(|cell| match cell {
                    Cell::Int(i) => i.to_string(),
                    Cell::Text(s) => s.clone(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();

    let theirs = TempDb::new();
    cli(&theirs.0, setup).unwrap();
    let script = format!("PRAGMA foreign_keys=ON;\n{};", script.join(";\n"));
    let (_, out, _) = cli_script(&theirs.0, &script).unwrap();
    assert_eq!(ours, out.lines().collect::<Vec<_>>());
}

// Not differential: under SET NULL, sqlite3 before 3.55 accepts this and
// leaves row 6 without its parent.
#[test]
fn a_replace_run_row_by_row_leaves_no_orphan() {
    for action in ["CASCADE", "SET NULL", "SET DEFAULT"] {
        let (_db, mut engine) = created("PRAGMA foreign_keys = ON");
        engine
            .run_query(&format!(
                "CREATE TABLE s(id INTEGER PRIMARY KEY, up DEFAULT 3 REFERENCES s ON DELETE {action});
                 INSERT INTO s VALUES (1,NULL),(2,1),(3,NULL)"
            ))
            .unwrap();
        let before = engine.run_query("SELECT * FROM s").unwrap().rows;
        let err = engine
            .run_query("INSERT OR REPLACE INTO s VALUES (1,NULL),(6,99)")
            .unwrap_err();
        assert!(err.to_string().contains("FOREIGN KEY"), "{action}: {err}");
        assert_eq!(engine.run_query("SELECT * FROM s").unwrap().rows, before);
    }
}

#[test]
fn a_self_referential_replace_takes_parameters_row_by_row() {
    let (_db, mut engine) = created("PRAGMA foreign_keys = ON");
    engine
        .run_query(
            "CREATE TABLE s(id INTEGER PRIMARY KEY, up REFERENCES s ON DELETE CASCADE);
             INSERT INTO s VALUES (1,NULL),(2,1)",
        )
        .unwrap();
    engine
        .run_query_with(
            "INSERT OR REPLACE INTO s VALUES (?,?),(?,?)",
            &[
                Value::Integer(5),
                Value::Integer(1),
                Value::Integer(1),
                Value::Null,
            ],
        )
        .unwrap();
    let rows = engine.run_query("SELECT id FROM s").unwrap().rows;
    assert_eq!(rows, vec![vec![Cell::Int(1)]]);
}

#[test]
fn a_self_referential_replace_of_selected_rows_is_refused() {
    let (_db, mut engine) = created("PRAGMA foreign_keys = ON");
    // What the second removal reaches depends on where the first row is.
    engine
        .run_query(
            "CREATE TABLE s(id INTEGER PRIMARY KEY, up REFERENCES s ON DELETE CASCADE);
             CREATE TABLE src(id, up);
             INSERT INTO s VALUES (1,NULL),(2,1);
             INSERT INTO src VALUES (5,1),(1,NULL)",
        )
        .unwrap();
    unsupported(
        &mut engine,
        "INSERT OR REPLACE INTO s SELECT id, up FROM src",
    );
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

/// What `sql` returns, printed as the CLI prints it.
fn listed(engine: &mut RowEngine, sql: &str) -> String {
    let rows = engine.run_query(sql).unwrap().rows;
    rows.iter()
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
        .collect()
}

#[test]
fn foreign_key_check_reports_what_sqlite3_reports() {
    // The pragma reads the file, so it does not matter that enforcement is off.
    let schema = "CREATE TABLE p(a INTEGER PRIMARY KEY, k TEXT COLLATE NOCASE UNIQUE);
        CREATE TABLE c(x REFERENCES p, y REFERENCES p(k));
        CREATE TABLE b(x REFERENCES nowhere);
        CREATE TABLE w(k TEXT PRIMARY KEY, x REFERENCES p) WITHOUT ROWID;
        CREATE TABLE m(a, b, FOREIGN KEY(a, b) REFERENCES n(a, b));
        CREATE TABLE n(a, b, PRIMARY KEY(a, b));
        INSERT INTO p VALUES(1,'one'),(2,'two');
        INSERT INTO c VALUES(5,'six'),('1',NULL),(2,'ONE'),(7,'eight');
        INSERT INTO b VALUES(1),(NULL);
        INSERT INTO w VALUES('z',9),('a',1),('b',8);
        INSERT INTO n VALUES(1,1);
        INSERT INTO m VALUES(1,1),(1,NULL),(1,2);";
    let db = TempDb::new();
    let Some((ok, _, err)) = cli(&db.0, schema) else {
        return;
    };
    assert!(ok, "{err}");
    let mut engine = RowEngine::open(&db.0).unwrap();
    for sql in [
        "PRAGMA foreign_key_check",
        "PRAGMA foreign_key_check(c)",
        "PRAGMA foreign_key_check = W",
        "PRAGMA foreign_key_check(p)",
    ] {
        // sqlite3 orders the tables by its hash table; only the order of
        // each table's own rows is compared.
        let by_table = |printed: String| {
            let mut lines: Vec<String> = printed.lines().map(str::to_string).collect();
            lines.sort_by_key(|l| l.split('|').next().map(str::to_string));
            lines
        };
        assert_eq!(
            by_table(listed(&mut engine, sql)),
            by_table(cli(&db.0, sql).unwrap().1),
            "{sql}"
        );
    }
    let missing = engine
        .run_query("PRAGMA foreign_key_check(zzz)")
        .unwrap_err();
    assert!(
        missing.to_string().contains("no such table: zzz"),
        "{missing}"
    );
}

#[test]
fn foreign_key_check_rejects_a_mismatched_key() {
    let (_db, mut engine) =
        created("CREATE TABLE p(a PRIMARY KEY, b); CREATE TABLE c(x REFERENCES p(b));");
    let error = engine.run_query("PRAGMA foreign_key_check").unwrap_err();
    assert!(
        error.to_string().contains("foreign key mismatch"),
        "{error}"
    );
}

#[test]
fn foreign_key_check_finds_a_table_in_an_attached_file() {
    let other = TempDb::new();
    RowEngine::create(&other.0, Default::default(), "")
        .unwrap()
        .run_query(
            "CREATE TABLE q(a INTEGER PRIMARY KEY); CREATE TABLE d(x REFERENCES q);
             INSERT INTO d VALUES(3)",
        )
        .unwrap();
    let (_db, mut engine) = created("CREATE TABLE t(a);");
    engine
        .run_query(&format!("ATTACH '{}' AS aux", other.0.display()))
        .unwrap();
    assert_eq!(
        listed(&mut engine, "PRAGMA foreign_key_check(d)"),
        "d|1|q|0\n"
    );
    // Without a table only `main` is checked, as in sqlite3.
    assert_eq!(listed(&mut engine, "PRAGMA foreign_key_check"), "");
}

/// Runs `script`, one statement a line, on one connection in each engine,
/// carrying on after a failure: the same statements must fail and the
/// tables must end up the same.
fn session(setup: &str, tables: &[&str], script: &[&str]) {
    let (ours, theirs) = (TempDb::new(), TempDb::new());
    for db in [&ours, &theirs] {
        let Some((ok, _, err)) = cli(&db.0, setup) else {
            return;
        };
        assert!(ok, "{setup}: {err}");
    }
    let mut engine = RowEngine::open(&ours.0).expect("open");
    engine.run_query("PRAGMA foreign_keys = ON").unwrap();
    let failed: Vec<usize> = script
        .iter()
        .enumerate()
        .filter(|(_, sql)| engine.run_query(sql).is_err())
        .map(|(i, _)| i)
        .collect();
    drop(engine);

    let mut child = Command::new("sqlite3")
        .arg(&theirs.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = String::from("PRAGMA foreign_keys=ON;\n");
    for sql in script {
        input.push_str(sql);
        input.push_str(";\n");
    }
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let err = String::from_utf8_lossy(&child.wait_with_output().unwrap().stderr).into_owned();
    // "Runtime error near line N: ..."; line 1 is the pragma.
    let theirs_failed: Vec<usize> = err
        .lines()
        .filter_map(|l| {
            l.split_once("near line ")?
                .1
                .split(':')
                .next()?
                .parse()
                .ok()
        })
        .map(|line: usize| line.saturating_sub(2))
        .collect();
    assert_eq!(failed, theirs_failed, "{script:?}: {err}");
    for table in tables {
        let query = format!("SELECT * FROM {table} ORDER BY 1");
        assert_eq!(
            cli(&ours.0, &query).unwrap().1,
            cli(&theirs.0, &query).unwrap().1,
            "{table} after {script:?}"
        );
    }
    assert_eq!(cli(&ours.0, "PRAGMA integrity_check").unwrap().1, "ok\n");
}

const DEFERRED: &str = "CREATE TABLE p(id INTEGER PRIMARY KEY);
    CREATE TABLE d(k INTEGER PRIMARY KEY, pid REFERENCES p DEFERRABLE INITIALLY DEFERRED);
    INSERT INTO p VALUES (1),(2); INSERT INTO d VALUES (1,1),(2,99);";

#[test]
fn deferred_keys_are_checked_at_commit() {
    // Repaired before the commit.
    session(
        DEFERRED,
        &["p", "d"],
        &[
            "BEGIN",
            "INSERT INTO d VALUES (3,7)",
            "INSERT INTO p VALUES (7)",
            "COMMIT",
            // Outside a transaction it is due at once.
            "INSERT INTO d VALUES (4,8)",
        ],
    );
    // A failed commit leaves the transaction open.
    session(
        DEFERRED,
        &["p", "d"],
        &[
            "BEGIN",
            "DELETE FROM p WHERE id = 1",
            "COMMIT",
            "END",
            "DELETE FROM d WHERE k = 1",
            "COMMIT",
        ],
    );
    // Rolled back, and nothing is owed by the next transaction.
    session(
        DEFERRED,
        &["p", "d"],
        &[
            "BEGIN",
            "UPDATE d SET pid = 50 WHERE k = 1",
            "ROLLBACK",
            "BEGIN",
            "INSERT INTO d VALUES (3,2)",
            "COMMIT",
        ],
    );
    // A row that was already orphaned does not block the commit, and a
    // dropped parent does.
    session(
        DEFERRED,
        &["p", "d"],
        &["BEGIN", "UPDATE d SET k = 9 WHERE k = 2", "COMMIT"],
    );
    session(
        DEFERRED,
        &["d"],
        &["BEGIN", "DROP TABLE p", "COMMIT", "DELETE FROM d", "COMMIT"],
    );
}

#[test]
fn defer_foreign_keys_puts_every_key_off() {
    let setup = "CREATE TABLE p(id INTEGER PRIMARY KEY);
        CREATE TABLE c(x REFERENCES p);
        CREATE TABLE r(x REFERENCES p ON DELETE RESTRICT);
        CREATE TABLE d(x REFERENCES p DEFERRABLE INITIALLY DEFERRED);
        INSERT INTO p VALUES (1),(2); INSERT INTO r VALUES (1);";
    let tables = ["p", "c", "r", "d"];
    // RESTRICT waits too, and a failed commit keeps the setting.
    session(
        setup,
        &tables,
        &[
            "BEGIN",
            "PRAGMA defer_foreign_keys = 1",
            "INSERT INTO c VALUES (9)",
            "DELETE FROM p WHERE id = 1",
            "COMMIT",
            "DELETE FROM r",
            "DELETE FROM c",
            "COMMIT",
            // Off again after the commit.
            "BEGIN",
            "INSERT INTO c VALUES (9)",
            "ROLLBACK",
        ],
    );
    // A statement on its own is its own transaction: due at once, and the
    // setting goes with it.
    session(
        setup,
        &tables,
        &[
            "PRAGMA defer_foreign_keys = ON",
            "INSERT INTO c VALUES (9)",
            "BEGIN",
            "INSERT INTO c VALUES (8)",
            "PRAGMA defer_foreign_keys = ON",
            "INSERT INTO p VALUES (3)",
            "COMMIT",
        ],
    );
    let (_db, mut engine) = created("CREATE TABLE t(a);");
    let setting = |engine: &mut RowEngine| {
        engine.run_query("PRAGMA defer_foreign_keys").unwrap().rows[0][0].clone()
    };
    engine.run_query("PRAGMA defer_foreign_keys(1)").unwrap();
    engine.run_query("SELECT * FROM t").unwrap();
    assert_eq!(setting(&mut engine), Cell::Int(1));
    engine.run_query("INSERT INTO t VALUES (1)").unwrap();
    assert_eq!(setting(&mut engine), Cell::Int(0));
}

#[test]
fn turning_defer_foreign_keys_off_keeps_what_is_broken() {
    // sqlite3 commits here and leaves the orphan behind.
    let (_db, mut engine) = created(
        "CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(x REFERENCES p);
         PRAGMA foreign_keys = ON",
    );
    engine
        .run_query("BEGIN; PRAGMA defer_foreign_keys = ON; INSERT INTO c VALUES (9)")
        .unwrap();
    engine.run_query("PRAGMA defer_foreign_keys = OFF").unwrap();
    let error = engine.run_query("COMMIT").unwrap_err();
    assert!(
        error.to_string().contains("FOREIGN KEY constraint failed"),
        "{error}"
    );
    engine.run_query("DELETE FROM c; COMMIT").unwrap();
}

#[test]
fn total_changes_counts_the_rows_actions_write() {
    let setup = "CREATE TABLE p(id INTEGER PRIMARY KEY);
        CREATE TABLE c(x REFERENCES p ON DELETE CASCADE ON UPDATE SET NULL);
        CREATE TABLE g(y INTEGER PRIMARY KEY, x REFERENCES p ON DELETE SET NULL);
        INSERT INTO p VALUES (1),(2),(3); INSERT INTO c VALUES (1),(1),(2),(3);
        INSERT INTO g VALUES (7,1);";
    let (ours, theirs) = (TempDb::new(), TempDb::new());
    for db in [&ours, &theirs] {
        let Some((ok, _, err)) = cli(&db.0, setup) else {
            return;
        };
        assert!(ok, "{err}");
    }
    let mut engine = RowEngine::open(&ours.0).unwrap();
    engine.run_query("PRAGMA foreign_keys = ON").unwrap();
    let counters = "SELECT total_changes(), changes()";
    let mut script = String::from("PRAGMA foreign_keys=ON;");
    let mut reported = String::new();
    for sql in [
        "DELETE FROM p WHERE id = 1",
        "UPDATE p SET id = 20 WHERE id = 2",
        "DELETE FROM p WHERE id = 3",
    ] {
        engine.run_query(sql).unwrap();
        reported.push_str(&listed(&mut engine, counters));
        script.push_str(&format!("{sql}; {counters};"));
    }
    assert_eq!(reported, cli(&theirs.0, &script).unwrap().1);
}

#[test]
fn replace_runs_the_delete_action_of_the_rows_it_removes() {
    let statements = [
        "INSERT OR REPLACE INTO p VALUES (1,'a',5)",
        "INSERT OR REPLACE INTO p VALUES (1,'z',5)",
        "INSERT OR REPLACE INTO p VALUES (9,'b',5)",
        "INSERT OR REPLACE INTO p VALUES (1,'b',5)",
        "INSERT OR REPLACE INTO p VALUES (7,'q',5)",
    ];
    for action in [
        "",
        "ON DELETE CASCADE",
        "ON DELETE SET NULL",
        "ON DELETE SET DEFAULT",
        "ON DELETE RESTRICT",
        "ON UPDATE CASCADE",
        "ON UPDATE CASCADE ON DELETE SET NULL",
    ] {
        let setup = format!(
            "CREATE TABLE p(id INTEGER PRIMARY KEY, k UNIQUE, n);
             CREATE TABLE c(x DEFAULT 2 REFERENCES p {action}, k REFERENCES p(k) {action});
             CREATE TABLE g(y INTEGER PRIMARY KEY, x REFERENCES p {action});
             INSERT INTO p VALUES (1,'a',0),(2,'b',0);
             INSERT INTO c VALUES (1,NULL),(NULL,'b'); INSERT INTO g VALUES (4,2);"
        );
        for sql in statements {
            differential(&setup, &["p", "c", "g"], &[sql]);
        }
    }
    // A cascade two deep, from a rowid and a `WITHOUT ROWID` parent.
    for setup in [
        "CREATE TABLE p(id INTEGER PRIMARY KEY, n);
         CREATE TABLE c(id INTEGER PRIMARY KEY, x REFERENCES p ON DELETE CASCADE);
         CREATE TABLE g(x REFERENCES c ON DELETE SET NULL);
         INSERT INTO p VALUES (1,0),(2,0); INSERT INTO c VALUES (5,1),(6,2);
         INSERT INTO g VALUES (5),(6);",
        "CREATE TABLE p(id TEXT PRIMARY KEY, n) WITHOUT ROWID;
         CREATE TABLE c(id INTEGER PRIMARY KEY, x REFERENCES p ON DELETE CASCADE);
         CREATE TABLE g(x REFERENCES c ON DELETE SET NULL);
         INSERT INTO p VALUES ('1',0),('2',0); INSERT INTO c VALUES (5,'1'),(6,'2');
         INSERT INTO g VALUES (5),(6);",
    ] {
        differential(
            setup,
            &["p", "c", "g"],
            &[
                "INSERT OR REPLACE INTO p VALUES (1,9)",
                "UPDATE OR REPLACE p SET n = 3",
            ],
        );
    }
}

#[test]
fn replace_finds_a_without_rowid_key_that_is_not_stored_first() {
    let setup = "CREATE TABLE p(n, a TEXT, b TEXT, PRIMARY KEY(b, a)) WITHOUT ROWID;
         CREATE TABLE c(id INTEGER PRIMARY KEY, a, b,
             FOREIGN KEY(a, b) REFERENCES p(a, b) ON DELETE CASCADE);
         INSERT INTO p VALUES (0,'1','x'),(0,'2','y'); INSERT INTO c VALUES (5,'1','x'),(6,'2','y');";
    differential(
        setup,
        &["p", "c"],
        &["INSERT OR REPLACE INTO p VALUES (9,'1','x')"],
    );
}

#[test]
fn actions_follow_each_row_an_update_moves() {
    let statements = [
        "UPDATE p SET id = id + 10",
        "UPDATE p SET id = id - 1",
        "UPDATE p SET id = id + 10, k = k + 1 WHERE id > 1",
        "UPDATE p SET k = k - 1",
        "UPDATE p SET k = k + 10",
        "INSERT INTO p VALUES (2,0) ON CONFLICT(id) DO UPDATE SET id = 7, k = 0",
    ];
    for action in [
        "ON UPDATE CASCADE",
        "ON UPDATE SET NULL",
        "ON UPDATE SET DEFAULT",
        "ON UPDATE CASCADE ON DELETE CASCADE",
        "ON UPDATE RESTRICT",
        "",
    ] {
        // `c` is named by its own key column, so a cascade moves its rows
        // too; a rowid cannot be set to `NULL` or to a default.
        let column = if action.contains("SET") {
            "x INTEGER DEFAULT 9 UNIQUE"
        } else {
            "x INTEGER PRIMARY KEY"
        };
        let setup = format!(
            "CREATE TABLE p(id INTEGER PRIMARY KEY, k UNIQUE);
             CREATE TABLE c({column} REFERENCES p {action});
             CREATE TABLE d(id INTEGER PRIMARY KEY, k REFERENCES p(k) {action});
             CREATE TABLE g(y REFERENCES c(x) ON UPDATE CASCADE ON DELETE SET NULL);
             INSERT INTO p VALUES (2,20),(3,21),(4,22);
             INSERT INTO c VALUES (2),(3),(4);
             INSERT INTO d VALUES (1,20),(2,21),(3,22);
             INSERT INTO g VALUES (2),(3),(4);"
        );
        for sql in statements {
            differential(&setup, &["p", "c", "d", "g"], &[sql]);
        }
    }
    let setup = "CREATE TABLE p(n, a INTEGER, b INTEGER, PRIMARY KEY(b, a)) WITHOUT ROWID;
         CREATE TABLE c(id INTEGER PRIMARY KEY, a, b,
             FOREIGN KEY(a, b) REFERENCES p(a, b) ON UPDATE CASCADE);
         INSERT INTO p VALUES (0,1,1),(0,2,1),(0,3,1);
         INSERT INTO c VALUES (1,1,1),(2,2,1),(3,3,1);";
    for sql in [
        "UPDATE p SET a = a + 10",
        "UPDATE p SET a = a - 1",
        "UPDATE OR REPLACE p SET a = 3 WHERE a = 2",
    ] {
        differential(setup, &["p", "c"], &[sql]);
    }
}

/// Children an index finds, and ones whose index would miss rows.
#[test]
fn indexed_children_are_judged_as_scanned_ones() {
    let statements = [
        "DELETE FROM p WHERE id = 1",
        "DELETE FROM p WHERE id = 3",
        "DELETE FROM p",
        "UPDATE p SET id = id + 10",
        "UPDATE p SET k = 'z' WHERE id = 2",
        "UPDATE p SET k = 'A' WHERE id = 1",
        "DROP TABLE p",
    ];
    for action in [
        "",
        "ON DELETE RESTRICT ON UPDATE RESTRICT",
        "ON DELETE CASCADE ON UPDATE CASCADE",
        "ON DELETE SET NULL ON UPDATE SET NULL",
    ] {
        for (x, k, index) in [
            (
                "INTEGER",
                "TEXT",
                "CREATE INDEX ic ON c(x); CREATE INDEX id_ ON d(k);",
            ),
            // Neither child compares as the parent does.
            (
                "TEXT",
                "BLOB",
                "CREATE INDEX ic ON c(x); CREATE INDEX id_ ON d(k);",
            ),
        ] {
            let setup = format!(
                "CREATE TABLE p(id INTEGER PRIMARY KEY, k TEXT UNIQUE);
                 CREATE TABLE c(x {x} REFERENCES p {action});
                 CREATE TABLE d(k {k} REFERENCES p(k) {action});
                 {index}
                 INSERT INTO p VALUES (1,'a'),(2,'b'),(3,'c');
                 INSERT INTO c VALUES (1),(2),(NULL); INSERT INTO d VALUES ('a'),('b');"
            );
            for sql in statements {
                differential(&setup, &["p", "c", "d"], &[sql]);
            }
        }
    }
    // A partial index does not hold every child row. The actions here
    // write no child, which this engine could not do to such an index.
    for action in ["", "ON DELETE RESTRICT ON UPDATE RESTRICT"] {
        let setup = format!(
            "CREATE TABLE p(id INTEGER PRIMARY KEY, k TEXT UNIQUE);
             CREATE TABLE c(x INTEGER REFERENCES p {action});
             CREATE INDEX ic ON c(x) WHERE x > 1;
             INSERT INTO p VALUES (1,'a'),(2,'b'),(3,'c');
             INSERT INTO c VALUES (1),(2),(NULL);"
        );
        for sql in statements {
            differential(&setup, &["p", "c"], &[sql]);
        }
    }
}

#[test]
fn a_table_with_a_trigger_is_not_written() {
    let db = TempDb::new();
    let schema = "CREATE TABLE p(id INTEGER PRIMARY KEY);
        CREATE TABLE c(x REFERENCES p ON DELETE CASCADE);
        CREATE TABLE log(m);
        CREATE TRIGGER tc AFTER DELETE ON c BEGIN INSERT INTO log VALUES (old.x); END;
        INSERT INTO p VALUES (1); INSERT INTO c VALUES (1);";
    if cli(&db.0, schema).is_none() {
        return;
    }
    let mut engine = RowEngine::open(&db.0).expect("open");
    for sql in [
        "INSERT INTO c VALUES (1)",
        "UPDATE c SET x = 1",
        "DELETE FROM c",
        "DROP TABLE c",
    ] {
        unsupported(&mut engine, sql);
    }
    engine.run_query("SELECT * FROM c").unwrap();
    engine.run_query("PRAGMA foreign_keys = ON").unwrap();
    // The cascade would write the triggered table.
    unsupported(&mut engine, "DELETE FROM p");
    assert_eq!(
        cli(&db.0, "SELECT * FROM p; SELECT * FROM c").unwrap().1,
        "1\n1\n"
    );
}

#[test]
fn an_update_beside_a_broken_key_is_not_checked_against_it() {
    let setup = "CREATE TABLE p(id INTEGER PRIMARY KEY, x);
        CREATE TABLE d(v REFERENCES nowhere, y);
        CREATE TABLE e(v REFERENCES p(x), y);
        CREATE TABLE r(id INTEGER PRIMARY KEY REFERENCES nowhere, y);
        INSERT INTO d VALUES (NULL,0);
        INSERT INTO e VALUES (NULL,0);";
    differential(
        setup,
        &["d", "e", "r"],
        &[
            "UPDATE d SET y = 2",
            "UPDATE e SET y = 2",
            "UPDATE r SET y = 2",
            "UPDATE d SET v = 1",
            "UPDATE e SET v = v",
            "UPDATE r SET rowid = 5",
            "DELETE FROM d",
            "DELETE FROM e",
        ],
    );
}

#[test]
fn an_orphan_may_not_be_written_over_itself() {
    for schema in [
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE c(k INTEGER PRIMARY KEY, x REFERENCES p, y);",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE c(y, x REFERENCES p, k INTEGER PRIMARY KEY) WITHOUT ROWID;",
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE c(k INTEGER PRIMARY KEY REFERENCES p, x, y);",
    ] {
        let setup = format!(
            "{schema} INSERT INTO p VALUES (1);
             INSERT INTO c(k, x, y) VALUES (9, 9, 0), (1, 1, 0);"
        );
        for sql in [
            "UPDATE c SET y = 2",
            "UPDATE c SET x = x",
            "UPDATE c SET x = 9 WHERE k = 9",
            "UPDATE c SET k = k",
            "UPDATE c SET x = 1 WHERE k = 9",
            "INSERT OR REPLACE INTO c(k, x, y) VALUES (9, 9, 5)",
            "INSERT OR REPLACE INTO c(k, x, y) VALUES (9, 1, 5)",
            "INSERT INTO c(k, x, y) VALUES (9, 9, 5) ON CONFLICT(k) DO UPDATE SET y = 7",
            "INSERT INTO c(k, x, y) VALUES (9, 9, 5) ON CONFLICT(k) DO UPDATE SET x = 9",
            "DELETE FROM c WHERE k = 9",
        ] {
            // db-core takes no upsert on a `WITHOUT ROWID` table.
            if !(sql.contains("ON CONFLICT") && schema.contains("WITHOUT ROWID")) {
                differential(&setup, &["c"], &[sql]);
            }
        }
    }
    session(
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE c(x REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO c VALUES (9);",
        &["c"],
        &["BEGIN", "UPDATE c SET x = 9", "COMMIT", "ROLLBACK"],
    );
}
