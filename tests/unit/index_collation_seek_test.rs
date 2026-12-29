// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Seeks on `NOCASE` and `RTRIM` indexes (#1114): an equality seeks an
//! index of its own comparison collation, and no other. sqlite3 runs the
//! same statements over the same file and must answer alike.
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
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine};
use db_core::value::Value;

const FIXTURE: &str = "tests/fixtures/btrees/table_single_page.db";

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "db-core-idx-coll-{label}-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::copy(FIXTURE, &path).expect("copy fixture");
        TempDb(path)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
        std::fs::remove_file(format!("{}-journal", self.0.display())).ok();
    }
}

fn sqlite3(path: &Path, sql: &str) -> Option<Vec<String>> {
    let out = Command::new("sqlite3").arg(path).arg(sql).output().ok()?;
    assert!(
        out.status.success(),
        "sqlite3 failed on {sql}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect(),
    )
}

fn cells(rows: Vec<Vec<Cell>>) -> Vec<String> {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|c| match c {
                    Cell::Null => String::new(),
                    Cell::Int(i) => i.to_string(),
                    Cell::Text(s) => s.clone(),
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn rows(e: &mut RowEngine, sql: &str) -> Vec<String> {
    cells(
        e.run_query(sql)
            .unwrap_or_else(|err| panic!("{sql}: {err}"))
            .rows,
    )
}

/// One table per pairing of the column's and the index's collation.
const COLLATIONS: [&str; 3] = ["BINARY", "NOCASE", "RTRIM"];

const KEYS: &str = "('abc'),('ABC'),('Abc'),('abc  '),('ABC '),('abd'),('ab'),(''),(' '),(NULL)";

fn setup(label: &str) -> (TempDb, RowEngine) {
    let db = TempDb::new(label);
    let mut e = RowEngine::open(&db.0).expect("open fixture copy");
    for column in COLLATIONS {
        for index in COLLATIONS {
            let t = format!("t_{column}_{index}");
            e.run_query(&format!(
                "CREATE TABLE {t}(id INTEGER PRIMARY KEY, x TEXT COLLATE {column}, n INTEGER); \
                 CREATE INDEX i_{t} ON {t}(x COLLATE {index}); \
                 INSERT INTO {t}(x) VALUES {KEYS}; UPDATE {t} SET n = id; \
                 CREATE TABLE c_{t}(id INTEGER PRIMARY KEY, a INTEGER, x TEXT COLLATE {column}); \
                 CREATE INDEX i_c_{t} ON c_{t}(a, x COLLATE {index}); \
                 INSERT INTO c_{t}(id, a, x) SELECT id, id % 2, x FROM {t}"
            ))
            .unwrap_or_else(|err| panic!("{t}: {err}"));
        }
    }
    (db, e)
}

fn probes(t: &str) -> Vec<String> {
    let mut out = Vec::new();
    for lit in ["'abc'", "'ABC'", "'abc '", "'aBd'", "''", "'zz'"] {
        for cond in [
            format!("x = {lit}"),
            format!("{lit} = x"),
            format!("x IN ({lit}, 'ab')"),
            format!("x = {lit} AND n > 1"),
            format!("x = {lit} COLLATE NOCASE"),
            format!("x = {lit} COLLATE BINARY"),
            format!("x COLLATE RTRIM = {lit}"),
            format!("x > {lit}"),
            format!("x < {lit}"),
            format!("x BETWEEN {lit} AND 'abd'"),
        ] {
            out.push(format!("SELECT id FROM {t} WHERE {cond}"));
            out.push(format!("SELECT count(*) FROM {t} WHERE {cond}"));
        }
        out.push(format!("SELECT x FROM {t} WHERE x = {lit}"));
    }
    out.push(format!(
        "SELECT a.id, b.id FROM {t} a JOIN {t} b ON b.x = a.x"
    ));
    out
}

/// Statements whose probes are bound parameters, which reach the covering,
/// `count(*)` and `OR` paths that text literals do not.
fn parameter_probes(t: &str) -> Vec<String> {
    vec![
        format!("SELECT x FROM {t} WHERE x = ?1"),
        format!("SELECT id, x FROM {t} WHERE x = ?1"),
        format!("SELECT count(*) FROM {t} WHERE x = ?1"),
        format!("SELECT id FROM {t} WHERE x = ?1 OR x = ?2"),
        format!("SELECT x FROM {t} WHERE x = ?1 OR x = ?2"),
        format!("SELECT id FROM {t} WHERE x IN (?1, ?2)"),
        format!("SELECT x FROM c_{t} WHERE a = 1 AND x = ?1"),
        format!("SELECT x FROM c_{t} WHERE x = ?1"),
        format!("SELECT id FROM c_{t} WHERE a = 1 AND x = ?1"),
        format!("SELECT count(*) FROM c_{t} WHERE a = 1 AND x = ?1"),
        format!("SELECT x FROM c_{t} WHERE a = 1 AND x IN (?1, ?2)"),
    ]
}

#[test]
fn collated_index_parameter_probes_match_sqlite3() {
    let (db, mut e) = setup("params");
    if sqlite3(&db.0, "SELECT 1").is_none() {
        return;
    }
    e.run_query("ANALYZE").expect("analyze");
    let mut wrong = Vec::new();
    for column in COLLATIONS {
        for index in COLLATIONS {
            for sql in parameter_probes(&format!("t_{column}_{index}")) {
                for (a, b) in [("abc", "ABC"), ("abc ", "abd"), ("ABD", "ABD")] {
                    let want = sorted(
                        sqlite3(
                            &db.0,
                            &sql.replace("?1", &format!("'{a}'"))
                                .replace("?2", &format!("'{b}'")),
                        )
                        .unwrap(),
                    );
                    let params = [Value::Text(a.into()), Value::Text(b.into())];
                    let n = if sql.contains("?2") { 2 } else { 1 };
                    let got = sorted(cells(
                        e.run_query_with(&sql, &params[..n])
                            .unwrap_or_else(|err| panic!("{sql}: {err}"))
                            .rows,
                    ));
                    if got != want {
                        wrong.push(format!("{sql} [{a},{b}]: {got:?} != {want:?}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

#[test]
fn collated_index_probes_match_sqlite3() {
    let (db, mut e) = setup("probes");
    if sqlite3(&db.0, "SELECT 1").is_none() {
        return;
    }
    let mut wrong = Vec::new();
    for column in COLLATIONS {
        for index in COLLATIONS {
            for sql in probes(&format!("t_{column}_{index}")) {
                let want = sorted(sqlite3(&db.0, &sql).unwrap());
                let got = sorted(rows(&mut e, &sql));
                if got != want {
                    wrong.push(format!("{sql}: {got:?} != {want:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}

fn plan(e: &mut RowEngine, sql: &str) -> String {
    rows(e, &format!("EXPLAIN QUERY PLAN {sql}")).join("\n")
}

#[test]
fn an_equality_seeks_an_index_of_its_own_collation_only() {
    let (_db, mut e) = setup("plans");
    for column in COLLATIONS {
        for index in COLLATIONS {
            let t = format!("t_{column}_{index}");
            for (cond, compared_by) in [
                ("x = 'abc'", column),
                ("x IN ('abc', 'ab')", column),
                ("x = 'abc' AND n > 1", column),
                ("x = 'abc' COLLATE NOCASE", "NOCASE"),
                ("'abc' COLLATE RTRIM = x", "RTRIM"),
            ] {
                let sql = format!("SELECT id FROM {t} WHERE {cond}");
                let got = plan(&mut e, &sql);
                assert_eq!(
                    got.contains(&format!("USING INDEX i_{t} ")),
                    compared_by == index,
                    "{sql}: {got}"
                );
            }
        }
    }
}
