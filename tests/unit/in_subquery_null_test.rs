// Copyright 2026 Ilja Heitlager
// SPDX-License-Identifier: Apache-2.0

//! `IN`/`NOT IN` over a subquery is three-valued (db-core#1104). Expected
//! values are sqlite3's.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230)"
)]

use std::path::PathBuf;

use db_core::engine::row::{CreateOptions, RowEngine};
use db_core::engine::Engine;

struct TempDb(PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
        std::fs::remove_file(format!("{}-journal", self.0.display())).ok();
    }
}

const SCHEMA: &str = "
CREATE TABLE a(k INTEGER);
CREATE TABLE n(w INTEGER);
CREATE TABLE plain(w INTEGER);
CREATE TABLE e(w INTEGER);
";

fn database(label: &str) -> (TempDb, RowEngine) {
    let path = std::env::temp_dir().join(format!(
        "db-core-in-subquery-null-{label}-{}.db",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();
    let guard = TempDb(path.clone());
    let mut engine = RowEngine::create(&path, CreateOptions::default(), SCHEMA).unwrap();
    for sql in [
        "INSERT INTO a VALUES (1), (2), (3)",
        "INSERT INTO n VALUES (2), (NULL)",
        "INSERT INTO plain VALUES (2)",
    ] {
        engine.run_query(sql).unwrap();
    }
    (guard, engine)
}

fn rows(engine: &mut RowEngine, sql: &str) -> Vec<String> {
    engine
        .run_query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn check(label: &str, cases: &[(&str, &[&str])]) {
    let (_guard, mut engine) = database(label);
    for (sql, expected) in cases {
        assert_eq!(rows(&mut engine, sql), *expected, "{sql}");
    }
}

/// The same set written so that it is hoisted, correlated and compound.
const SETS: [&str; 3] = [
    "SELECT w FROM n",
    "SELECT w FROM n WHERE a.k > 0",
    "SELECT w FROM n UNION ALL SELECT w FROM e",
];

#[test]
fn a_null_in_the_set_makes_a_miss_unknown() {
    let (_guard, mut engine) = database("miss");
    for set in SETS {
        let cases: [(String, &[&str]); 6] = [
            (format!("SELECT k FROM a WHERE k IN ({set})"), &["2"]),
            (format!("SELECT k FROM a WHERE k NOT IN ({set})"), &[]),
            (format!("SELECT k FROM a WHERE NOT (k IN ({set}))"), &[]),
            (
                format!("SELECT k, k IN ({set}), k NOT IN ({set}) FROM a"),
                &["1||", "2|1|0", "3||"],
            ),
            (
                format!("SELECT k FROM a WHERE k NOT IN ({set}) OR k = 1"),
                &["1"],
            ),
            (
                format!("SELECT CASE WHEN k NOT IN ({set}) THEN 'y' ELSE 'n' END FROM a"),
                &["n", "n", "n"],
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(rows(&mut engine, &sql), expected, "{sql}");
        }
    }
}

#[test]
fn an_empty_set_is_false_even_for_null() {
    check(
        "empty",
        &[
            ("SELECT NULL IN (SELECT w FROM e)", &["0"]),
            ("SELECT NULL NOT IN (SELECT w FROM e)", &["1"]),
            ("SELECT NULL NOT IN (SELECT w FROM n)", &[""]),
            (
                "SELECT k FROM a WHERE NULL NOT IN (SELECT w FROM e)",
                &["1", "2", "3"],
            ),
            (
                "SELECT k FROM a WHERE NULL NOT IN (SELECT w FROM e WHERE a.k > 0)",
                &["1", "2", "3"],
            ),
            (
                "SELECT k FROM a WHERE NULL NOT IN (SELECT w FROM plain)",
                &[],
            ),
        ],
    );
}

#[test]
fn a_set_without_null_stays_two_valued() {
    check(
        "plain",
        &[
            (
                "SELECT k FROM a WHERE k NOT IN (SELECT w FROM plain)",
                &["1", "3"],
            ),
            (
                "SELECT k, k IN (SELECT w FROM plain) FROM a",
                &["1|0", "2|1", "3|0"],
            ),
        ],
    );
}

#[test]
fn row_values_are_unknown_only_where_a_null_decides() {
    check("rows", &[
        ("SELECT (1,1) IN (SELECT w, w FROM n)", &[""]),
        ("SELECT (2,2) IN (SELECT w, w FROM n)", &["1"]),
        ("SELECT (2,NULL) IN (SELECT w, w FROM plain)", &[""]),
        ("SELECT (1,NULL) IN (SELECT w, w FROM plain)", &["0"]),
        ("SELECT (1,NULL) NOT IN (SELECT w, w FROM plain)", &["1"]),
        ("SELECT (NULL,NULL) IN (SELECT w, w FROM e)", &["0"]),
        ("SELECT k FROM a WHERE (k,k) NOT IN (SELECT w, w FROM n)", &[]),
        (
            "SELECT k FROM a WHERE (k,k) NOT IN (SELECT w, w FROM n UNION ALL SELECT w, w FROM e)",
            &[],
        ),
    ]);
}

#[test]
fn delete_and_update_follow_the_same_rule() {
    let (_guard, mut engine) = database("dml");
    engine
        .run_query("DELETE FROM a WHERE k NOT IN (SELECT w FROM n)")
        .unwrap();
    engine
        .run_query("UPDATE a SET k = k + 10 WHERE k NOT IN (SELECT w FROM n)")
        .unwrap();
    assert_eq!(rows(&mut engine, "SELECT k FROM a"), ["1", "2", "3"]);
}
