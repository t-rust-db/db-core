// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `INSERT` constraint enforcement and `INSERT ... SELECT`, end to end
//! through `engine::row::RowEngine` -- `codegen::row::stmt::insert` was
//! 59.53% line coverage with none of its `NOT NULL`/`CHECK`/`DEFAULT`/
//! `UNIQUE`/`ON CONFLICT`/`AUTOINCREMENT`/`INSERT ... SELECT` machinery
//! exercised anywhere in the suite.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "test code fails fast (db-core#230); clippy.toml's allow-*-in-tests does not reach helper fns outside #[test]"
)]

use std::path::{Path, PathBuf};

use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine, ErrorKind};

const FIXTURE: &str = "tests/fixtures/btrees/table_single_page.db";

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "db-core-insert-constraints-{label}-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::copy(FIXTURE, &path).expect("copy fixture");
        TempDb(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
        std::fs::remove_file(format!("{}-journal", self.0.display())).ok();
    }
}

fn open(db: &TempDb) -> RowEngine {
    RowEngine::open(db.path()).expect("open fixture copy")
}

fn ints(rows: &[Vec<Cell>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match &r[0] {
            Cell::Int(n) => *n,
            other => panic!("expected Int, got {other:?}"),
        })
        .collect()
}

#[test]
fn not_null_violation_is_a_compile_time_reported_constraint_error() {
    let db = TempDb::new("notnull");
    let mut e = open(&db);
    e.run_query("CREATE TABLE nn(a INTEGER NOT NULL, b INTEGER)")
        .unwrap();
    let err = e.run_query("INSERT INTO nn(b) VALUES (1)").unwrap_err();
    assert!(err.message.contains("NOT NULL"), "{}", err.message);
    // The row was rejected -- the table stays empty.
    let rows = e.run_query("SELECT count(*) FROM nn").unwrap().rows;
    assert_eq!(ints(&rows), vec![0]);
}

#[test]
fn check_constraint_violation_is_reported() {
    let db = TempDb::new("check");
    let mut e = open(&db);
    e.run_query("CREATE TABLE ck(a INTEGER CHECK (a > 0))")
        .unwrap();
    let err = e.run_query("INSERT INTO ck(a) VALUES (-1)").unwrap_err();
    assert!(err.message.contains("CHECK"), "{}", err.message);
    e.run_query("INSERT INTO ck(a) VALUES (1)").unwrap();
    let rows = e.run_query("SELECT a FROM ck").unwrap().rows;
    assert_eq!(ints(&rows), vec![1]);
}

/// #497: a value expression that needs a temporary register (a negative
/// literal compiles as `0 - 1`) in any column after the first used to be
/// recorded as the temporary, so `VALUES (3, -1)` stored `3|1`.
#[test]
fn negative_literal_in_a_non_first_column_is_stored_with_its_sign() {
    let db = TempDb::new("neg-literal");
    let mut e = open(&db);
    e.run_query("CREATE TABLE ng(a INTEGER, b INTEGER, c INTEGER)")
        .unwrap();
    e.run_query("INSERT INTO ng VALUES (3, -1, 2 * 3), (-7, -8, abs(-9)), (1, 2, 3)")
        .unwrap();
    let rows = e
        .run_query("SELECT a, b, c FROM ng ORDER BY a")
        .unwrap()
        .rows;
    let got: Vec<Vec<i64>> = rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|c| match c {
                    Cell::Int(n) => *n,
                    other => panic!("expected Int, got {other:?}"),
                })
                .collect()
        })
        .collect();
    assert_eq!(got, vec![vec![-7, -8, 9], vec![1, 2, 3], vec![3, -1, 6]]);
}

/// #497's symptom as first observed: the corrupted value slipped past a
/// CHECK that the intended value would have failed.
#[test]
fn check_constraint_sees_the_real_value_of_a_non_first_column() {
    let db = TempDb::new("check-non-first");
    let mut e = open(&db);
    e.run_query(
        "CREATE TABLE ck2(id INTEGER PRIMARY KEY, a INTEGER UNIQUE, b INTEGER CHECK (b > 0))",
    )
    .unwrap();
    let err = e
        .run_query("INSERT INTO ck2 VALUES (3, 3, -1)")
        .unwrap_err();
    assert!(err.message.contains("CHECK"), "{}", err.message);
    let rows = e.run_query("SELECT count(*) FROM ck2").unwrap().rows;
    assert_eq!(ints(&rows), vec![0]);
}

/// #503: sqlite3 names a failed CHECK by its `CONSTRAINT` name, or by the
/// verbatim source text between the parentheses (whitespace included) when
/// it has none -- never by the table. Every expectation here is sqlite3
/// 3.53.4's own message.
#[test]
fn check_violation_message_names_the_constraint_like_sqlite3() {
    let db = TempDb::new("check-message");
    let mut e = open(&db);
    e.run_query(
        "CREATE TABLE c1(a INTEGER CHECK(a>0)); \
         CREATE TABLE c2(a INTEGER CONSTRAINT pos CHECK(a>0)); \
         CREATE TABLE c3(a INTEGER, b INTEGER, CHECK(a < b)); \
         CREATE TABLE c4(a INTEGER, b INTEGER, CONSTRAINT ordered CHECK(a < b)); \
         CREATE TABLE c5(a INTEGER CHECK( a  >  0 )); \
         CREATE TABLE c6(a INTEGER CHECK((a) > 0))",
    )
    .unwrap();
    for (sql, expected) in [
        ("INSERT INTO c1 VALUES(-1)", "CHECK constraint failed: a>0"),
        ("INSERT INTO c2 VALUES(-1)", "CHECK constraint failed: pos"),
        (
            "INSERT INTO c3 VALUES(5,1)",
            "CHECK constraint failed: a < b",
        ),
        (
            "INSERT INTO c4 VALUES(5,1)",
            "CHECK constraint failed: ordered",
        ),
        (
            "INSERT INTO c5 VALUES(-1)",
            "CHECK constraint failed: a  >  0",
        ),
        (
            "INSERT INTO c6 VALUES(-1)",
            "CHECK constraint failed: (a) > 0",
        ),
    ] {
        let err = e.run_query(sql).unwrap_err();
        assert!(
            err.message.ends_with(expected),
            "{sql}: expected message ending in {expected:?}, got {:?}",
            err.message
        );
    }
}

/// #503: the UPDATE path builds the same message.
#[test]
fn update_check_violation_message_names_the_constraint_like_sqlite3() {
    let db = TempDb::new("check-message-update");
    let mut e = open(&db);
    e.run_query(
        "CREATE TABLE u1(a INTEGER CHECK(a>0)); INSERT INTO u1 VALUES(1); \
         CREATE TABLE u2(a INTEGER, b INTEGER, CONSTRAINT ordered CHECK(a < b)); \
         INSERT INTO u2 VALUES(1, 5)",
    )
    .unwrap();
    let err = e.run_query("UPDATE u1 SET a = -1").unwrap_err();
    assert!(
        err.message.ends_with("CHECK constraint failed: a>0"),
        "{}",
        err.message
    );
    let err = e.run_query("UPDATE u2 SET a = 9").unwrap_err();
    assert!(
        err.message.ends_with("CHECK constraint failed: ordered"),
        "{}",
        err.message
    );
}

#[test]
fn table_level_check_constraint_sees_every_column() {
    let db = TempDb::new("table-check");
    let mut e = open(&db);
    e.run_query("CREATE TABLE tck(a INTEGER, b INTEGER, CHECK (a < b))")
        .unwrap();
    let err = e
        .run_query("INSERT INTO tck(a, b) VALUES (5, 1)")
        .unwrap_err();
    assert!(err.message.contains("CHECK"), "{}", err.message);
    e.run_query("INSERT INTO tck(a, b) VALUES (1, 5)").unwrap();
}

#[test]
fn default_value_fills_an_omitted_column() {
    let db = TempDb::new("default");
    let mut e = open(&db);
    e.run_query("CREATE TABLE df(a INTEGER, b INTEGER DEFAULT 42)")
        .unwrap();
    e.run_query("INSERT INTO df(a) VALUES (1)").unwrap();
    let rows = e.run_query("SELECT b FROM df").unwrap().rows;
    assert_eq!(ints(&rows), vec![42]);
}

#[test]
fn or_replace_substitutes_default_for_an_explicit_null_literal() {
    let db = TempDb::new("replace-default");
    let mut e = open(&db);
    e.run_query("CREATE TABLE rd(a INTEGER, b INTEGER NOT NULL DEFAULT 9, c DEFAULT 4)")
        .unwrap();
    e.run_query("INSERT OR REPLACE INTO rd(a, b, c) VALUES (1, NULL, NULL)")
        .unwrap();
    let rows = e.run_query("SELECT b, c FROM rd").unwrap().rows;
    // Only a `NOT NULL` column takes it, as in sqlite3.
    assert_eq!(rows, vec![vec![Cell::Int(9), Cell::Null]]);
}

#[test]
fn on_conflict_ignore_skips_the_conflicting_row_and_keeps_going() {
    let db = TempDb::new("ignore");
    let mut e = open(&db);
    e.run_query("CREATE TABLE ig(id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    e.run_query("INSERT INTO ig VALUES (1, 100)").unwrap();
    // #1 conflicts on the rowid PK and is silently skipped; #2 still
    // gets inserted -- proof `INSERT OR IGNORE` doesn't abort the whole
    // statement the way plain `INSERT` (`ABORT`) would.
    e.run_query("INSERT OR IGNORE INTO ig VALUES (1, 999), (2, 200)")
        .unwrap();
    let rows = e.run_query("SELECT v FROM ig ORDER BY id").unwrap().rows;
    assert_eq!(ints(&rows), vec![100, 200]);
}

#[test]
fn on_conflict_replace_overwrites_the_conflicting_row() {
    let db = TempDb::new("replace");
    let mut e = open(&db);
    e.run_query("CREATE TABLE rp(id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    e.run_query("INSERT INTO rp VALUES (1, 100)").unwrap();
    e.run_query("INSERT OR REPLACE INTO rp VALUES (1, 999)")
        .unwrap();
    let rows = e.run_query("SELECT v FROM rp WHERE id = 1").unwrap().rows;
    assert_eq!(ints(&rows), vec![999]);
}

#[test]
fn default_insert_conflict_action_undoes_the_whole_statement() {
    // `ABORT` rolls back the whole statement, (2, 200) too, as SQLite
    // does: a statement that fails outside a transaction leaves nothing
    // behind.
    let db = TempDb::new("abort");
    let mut e = open(&db);
    e.run_query("CREATE TABLE ab(id INTEGER PRIMARY KEY, v INTEGER)")
        .unwrap();
    e.run_query("INSERT INTO ab VALUES (1, 100)").unwrap();
    let err = e
        .run_query("INSERT INTO ab VALUES (2, 200), (1, 999)")
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Execute);
    let rows = e.run_query("SELECT v FROM ab ORDER BY id").unwrap().rows;
    assert_eq!(ints(&rows), vec![100]);
}

#[test]
fn unique_index_rejects_a_duplicate_non_pk_value() {
    // An explicit `CREATE UNIQUE INDEX`; the implicit index of an inline
    // `UNIQUE`/`PRIMARY KEY` constraint is covered by `autoindex_test.rs`
    // (#694).
    let db = TempDb::new("unique");
    let mut e = open(&db);
    e.run_query(
        "CREATE TABLE uq(id INTEGER PRIMARY KEY, k INTEGER); \
         CREATE UNIQUE INDEX uq_k ON uq(k); \
         INSERT INTO uq(k) VALUES (1)",
    )
    .unwrap();
    let err = e.run_query("INSERT INTO uq(k) VALUES (1)").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Execute);
    let rows = e.run_query("SELECT count(*) FROM uq").unwrap().rows;
    assert_eq!(ints(&rows), vec![1]);
}

#[test]
fn autoincrement_never_reuses_a_rowid_after_deletion() {
    let db = TempDb::new("autoinc");
    let mut e = open(&db);
    e.run_query("CREATE TABLE ai(id INTEGER PRIMARY KEY AUTOINCREMENT, v INTEGER)")
        .unwrap();
    e.run_query("INSERT INTO ai(v) VALUES (1); DELETE FROM ai WHERE id = 1")
        .unwrap();
    e.run_query("INSERT INTO ai(v) VALUES (2)").unwrap();
    let rows = e.run_query("SELECT id FROM ai").unwrap().rows;
    // A plain (non-autoincrement) rowid alias would reuse id 1 here;
    // AUTOINCREMENT must not.
    assert_eq!(ints(&rows), vec![2]);
}

#[test]
fn insert_select_from_a_single_table_source() {
    let db = TempDb::new("insert-select");
    let mut e = open(&db);
    e.run_query(
        "CREATE TABLE src(a INTEGER); \
         CREATE TABLE dst(a INTEGER); \
         INSERT INTO src VALUES (1), (2), (3)",
    )
    .unwrap();
    e.run_query("INSERT INTO dst SELECT a FROM src WHERE a > 1")
        .unwrap();
    let rows = e.run_query("SELECT a FROM dst ORDER BY a").unwrap().rows;
    assert_eq!(ints(&rows), vec![2, 3]);
}

#[test]
fn insert_select_from_a_joined_source() {
    let db = TempDb::new("insert-select-join");
    let mut e = open(&db);
    e.run_query(
        "CREATE TABLE isj_a(id INTEGER PRIMARY KEY, k INTEGER); \
         CREATE TABLE isj_b(id INTEGER PRIMARY KEY, k INTEGER, w INTEGER); \
         CREATE TABLE isj_dst(k INTEGER, w INTEGER); \
         INSERT INTO isj_a(k) VALUES (1); \
         INSERT INTO isj_b(k, w) VALUES (1, 100)",
    )
    .unwrap();
    e.run_query(
        "INSERT INTO isj_dst SELECT isj_a.k, isj_b.w FROM isj_a JOIN isj_b ON isj_a.k = isj_b.k",
    )
    .unwrap();
    let rows = e
        .run_query("SELECT k, w FROM isj_dst")
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match (&r[0], &r[1]) {
            (Cell::Int(k), Cell::Int(w)) => (*k, *w),
            other => panic!("expected two Ints, got {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(rows, vec![(1, 100)]);
}

#[test]
fn a_without_rowid_table_sqlite3_wrote_takes_an_insert() {
    // A file sqlite3 wrote: this engine does not create such tables yet
    // (`create_table_without_rowid_is_refused`), but it writes them.
    let db = TempDb::new("without-rowid");
    std::fs::copy("tests/fixtures/btrees/without_rowid.db", db.path())
        .expect("copy sqlite3 fixture");
    let mut e = open(&db);
    e.run_query("INSERT INTO t VALUES ('a', 'b')").unwrap();
    let err = e.run_query("INSERT INTO t VALUES ('a', 'c')").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Execute);
    assert!(err.message.contains("UNIQUE"), "{}", err.message);
}

#[test]
fn create_table_without_rowid_is_refused() {
    // #696: the table could be created but not written, so refuse it.
    let db = TempDb::new("create-without-rowid");
    let mut e = open(&db);
    let err = e
        .run_query("CREATE TABLE wr(a INTEGER PRIMARY KEY) WITHOUT ROWID")
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Compile);
    assert!(err.message.contains("WITHOUT ROWID"), "{}", err.message);
    // sqlite3's own definition errors still come first.
    let err = e.run_query("CREATE TABLE wr(a) WITHOUT ROWID").unwrap_err();
    assert!(
        err.message.contains("PRIMARY KEY missing"),
        "{}",
        err.message
    );
}

#[test]
fn a_desc_index_column_is_created_and_enforces_unique() {
    // #945: `DESC` key columns are built, maintained and searched in their
    // own order (end to end against sqlite3 in `index_desc_test.rs`).
    let db = TempDb::new("desc-index");
    let mut e = open(&db);
    e.run_query("CREATE TABLE di(a INTEGER)").unwrap();
    e.run_query("CREATE UNIQUE INDEX di_a ON di(a DESC)")
        .unwrap();
    e.run_query("INSERT INTO di VALUES (1), (2)").unwrap();
    assert!(e.run_query("INSERT INTO di VALUES (2)").is_err());
}

#[test]
fn index_keys_checks_and_unique_probes_see_the_stored_value() {
    let db = TempDb::new("affinity-index");
    let mut e = open(&db);
    e.run_query(
        "CREATE TABLE c(x TEXT UNIQUE, y INTEGER CHECK(typeof(y) = 'integer'), z TEXT); \
         CREATE INDEX cz ON c(z); \
         INSERT INTO c VALUES (1, '2', 3); INSERT INTO c VALUES (4, 5, 6); \
         UPDATE c SET z = 7, y = '8' WHERE x = '4'",
    )
    .unwrap();
    for duplicate in [
        "INSERT INTO c VALUES (1, 0, 0)",
        "UPDATE c SET x = 1 WHERE x = '4'",
    ] {
        let err = e.run_query(duplicate).unwrap_err();
        assert!(err.message.contains("UNIQUE"), "{}", err.message);
    }
    drop(e);
    let check = std::process::Command::new("sqlite3")
        .arg(db.path())
        .arg("PRAGMA integrity_check")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "ok");
}

#[test]
fn a_table_with_a_trigger_takes_no_insert() {
    // A file sqlite3 wrote, so this runs without the CLI.
    let db = TempDb::new("trigger");
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/triggers/trigger.db"
        ),
        db.path(),
    )
    .expect("copy sqlite3 fixture");
    let mut e = RowEngine::open(db.path()).expect("open");
    let err = e.run_query("INSERT INTO t VALUES (1)").unwrap_err();
    assert!(err.message.contains("triggers"), "{}", err.message);
    e.run_query("INSERT INTO log VALUES (2)").unwrap();
}
