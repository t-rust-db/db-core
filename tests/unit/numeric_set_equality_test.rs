// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! #1101: `1` and `1.0` are one value to `IN (SELECT ...)`, `UNION` and
//! `DISTINCT`, as in sqlite3. Every expected result below is sqlite3
//! 3.55.0's.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230)"
)]

use std::path::PathBuf;

use db_core::engine::row::{CreateOptions, RowEngine};
use db_core::engine::{Cell, Engine};

struct TempDb(PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
        std::fs::remove_file(format!("{}-journal", self.0.display())).ok();
    }
}

const SCHEMA: &str = "
    CREATE TABLE t(k, v TEXT);
    CREATE TABLE u(r);
    CREATE TABLE out(x);
";

fn database(label: &str) -> (TempDb, RowEngine) {
    let path = std::env::temp_dir().join(format!(
        "db-core-numeric-set-{label}-{}.db",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();
    let guard = TempDb(path.clone());
    let mut engine = RowEngine::create(&path, CreateOptions::default(), SCHEMA).unwrap();
    for sql in [
        "INSERT INTO t VALUES (1, 'one'), (2, 'two'), ('1', 'text')",
        "INSERT INTO u VALUES (1.0)",
    ] {
        engine.run_query(sql).unwrap();
    }
    (guard, engine)
}

fn show(cell: &Cell) -> String {
    match cell {
        Cell::Null => "NULL".to_string(),
        Cell::Int(i) => i.to_string(),
        Cell::Real(r) => format!("{r:?}"),
        Cell::Text(s) => format!("'{s}'"),
        other => format!("{other:?}"),
    }
}

fn rows(engine: &mut RowEngine, sql: &str) -> Vec<String> {
    engine
        .run_query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
        .iter()
        .map(|row| row.iter().map(show).collect::<Vec<_>>().join("|"))
        .collect()
}

#[track_caller]
fn check(engine: &mut RowEngine, cases: &[(&str, &[&str])]) {
    for (sql, expected) in cases {
        assert_eq!(rows(engine, sql), *expected, "{sql}");
    }
}

#[test]
fn in_subquery_matches_integer_and_real() {
    let (_db, mut engine) = database("in");
    check(
        &mut engine,
        &[
            ("SELECT 1 IN (SELECT r FROM u)", &["1"]),
            ("SELECT v FROM t WHERE k IN (SELECT r FROM u)", &["'one'"]),
            (
                "SELECT v FROM t WHERE k NOT IN (SELECT r FROM u)",
                &["'two'", "'text'"],
            ),
            ("SELECT '1' IN (SELECT r FROM u)", &["0"]),
        ],
    );
}

#[test]
fn distinct_counts_integer_and_real_once() {
    let (_db, mut engine) = database("distinct");
    check(
        &mut engine,
        &[
            (
                "SELECT count(DISTINCT x) FROM (SELECT 1 AS x UNION ALL SELECT 1.0)",
                &["1"],
            ),
            (
                "SELECT DISTINCT x FROM (SELECT 1 AS x UNION ALL SELECT 1.0)",
                &["1"],
            ),
            (
                "SELECT DISTINCT x FROM (SELECT 1.0 AS x UNION ALL SELECT 1)",
                &["1.0"],
            ),
        ],
    );
}

#[test]
fn union_keeps_the_last_duplicate_and_sorts() {
    let (_db, mut engine) = database("union");
    check(
        &mut engine,
        &[
            ("SELECT 1 UNION SELECT 1.0", &["1.0"]),
            ("SELECT 1.0 UNION SELECT 1", &["1"]),
            ("SELECT 1 UNION SELECT 1.0 UNION SELECT 1", &["1"]),
            ("SELECT 2 UNION SELECT 1", &["1", "2"]),
            (
                "SELECT 'b' UNION SELECT NULL UNION SELECT 3 UNION SELECT NULL",
                &["NULL", "3", "'b'"],
            ),
            (
                "SELECT k, v FROM t UNION SELECT k, v FROM t",
                &["1|'one'", "2|'two'", "'1'|'text'"],
            ),
            ("SELECT k FROM t WHERE 0 UNION SELECT r FROM u WHERE 0", &[]),
            ("SELECT 2 UNION SELECT 1 ORDER BY 1 DESC", &["2", "1"]),
            (
                "SELECT 3 UNION SELECT 1 UNION SELECT 2 LIMIT 1 OFFSET 1",
                &["2"],
            ),
            (
                "SELECT * FROM (SELECT 2 AS x UNION SELECT 2.0 UNION SELECT 1)",
                &["1", "2.0"],
            ),
        ],
    );
}

#[test]
fn union_all_after_a_union_keeps_its_duplicates() {
    let (_db, mut engine) = database("mixed");
    check(
        &mut engine,
        &[
            (
                "SELECT 2 UNION SELECT 1 UNION ALL SELECT 1 ORDER BY 1",
                &["1", "1", "2"],
            ),
            ("SELECT 1 UNION ALL SELECT 1 UNION SELECT 2", &["1", "2"]),
            (
                "SELECT 1 UNION SELECT 1.0 UNION ALL SELECT 1 UNION ALL SELECT 1 ORDER BY 1",
                &["1.0", "1", "1"],
            ),
            (
                "SELECT 2 UNION SELECT 1 UNION ALL SELECT 3 ORDER BY 1 DESC LIMIT 2",
                &["3", "2"],
            ),
        ],
    );
}

#[test]
fn union_of_joined_arms() {
    let (_db, mut engine) = database("join");
    check(
        &mut engine,
        &[
            (
                "SELECT t.k, u.r FROM t JOIN u ON t.k = u.r UNION SELECT 1, 1",
                &["1|1"],
            ),
            (
                "SELECT 1, 1 UNION SELECT t.k, u.r FROM t JOIN u ON t.k = u.r",
                &["1|1.0"],
            ),
            (
                "SELECT count(*) FROM (SELECT t.k, u.r FROM t JOIN u ON t.k = u.r UNION SELECT 1, 1)",
                &["1"],
            ),
        ],
    );
    engine
        .run_query("INSERT INTO out SELECT u.r FROM t JOIN u ON t.k = u.r UNION SELECT 7")
        .unwrap();
    check(&mut engine, &[("SELECT x FROM out", &["1.0", "7"])]);
}

#[test]
fn union_feeds_an_insert() {
    let (_db, mut engine) = database("insert");
    engine
        .run_query("INSERT INTO out SELECT 2 UNION SELECT 1 UNION SELECT 1.0")
        .unwrap();
    check(&mut engine, &[("SELECT x FROM out", &["1.0", "2"])]);
}

#[test]
fn large_values_compare_exactly() {
    let (_db, mut engine) = database("edges");
    check(
        &mut engine,
        &[
            ("SELECT 9007199254740993 IN (SELECT y FROM (SELECT 9007199254740992.0 AS y))", &["0"]),
            ("SELECT 9007199254740992 IN (SELECT y FROM (SELECT 9007199254740992.0 AS y))", &["1"]),
            (
                "SELECT 9223372036854775807 IN (SELECT y FROM (SELECT 9223372036854775808.0 AS y))",
                &["0"],
            ),
            (
                "SELECT -9223372036854775807-1 IN (SELECT y FROM (SELECT -9223372036854775808.0 AS y))",
                &["1"],
            ),
            ("SELECT 0 IN (SELECT y FROM (SELECT -0.0 AS y))", &["1"]),
            ("SELECT 1 IN (SELECT y FROM (SELECT 9e999 AS y))", &["0"]),
            ("SELECT 9e999 IN (SELECT y FROM (SELECT 9e999 AS y))", &["1"]),
            ("SELECT 1.5 IN (SELECT y FROM (SELECT 1 AS y))", &["0"]),
        ],
    );
}
