// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Aggregates over a join (#1100): without `GROUP BY` they are stepped as
//! the join produces rows, reading only the columns used. Every query must
//! answer as sqlite3 does on the same file, with and without indexes.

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

use std::path::PathBuf;
use std::process::Command;

use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine};

const FIXTURE: &str = "tests/fixtures/btrees/table_single_page.db";

const TABLES: &str = "DROP TABLE t; \
    CREATE TABLE a(k INT, v REAL, n TEXT COLLATE NOCASE); \
    CREATE TABLE b(k INT, w, m TEXT); \
    CREATE TABLE e(k INT, w);";

const ROWS: &str = "\
    INSERT INTO a VALUES (1, 1, 'x'), (2, 2.5, 'X'), (3, NULL, 'y'), (4, 4, NULL); \
    INSERT INTO b VALUES (1, 5, 'p'), (1, 5.0, 'q'), (2, 6, 'P'), (2, NULL, 'r'), \
        (3, 7, 'p'), (9, 8, 's');";

const INDEXES: &str = "CREATE INDEX a_k ON a(k, v, n); CREATE INDEX b_k ON b(k, w); \
    CREATE INDEX e_k ON e(k);";

const JOINS: &[&str] = &[
    "a JOIN b ON b.k = a.k",
    "a LEFT JOIN b ON b.k = a.k",
    "a RIGHT JOIN b ON b.k = a.k",
    "a FULL JOIN b ON b.k = a.k",
    "a JOIN b USING (k)",
    "a JOIN e ON e.k = a.k",
    "a LEFT JOIN e ON e.k = a.k",
];

const QUERIES: &[&str] = &[
    "SELECT count(*) FROM {j}",
    "SELECT count(a.v), count(a.n), sum(a.v), total(a.v), avg(a.v) FROM {j}",
    "SELECT min(a.n), max(a.n), group_concat(a.n), group_concat(a.v, ';') FROM {j}",
    "SELECT a.v, a.n, count(*) FROM {j}",
    "SELECT a.v, a.n, max(a.v) FROM {j}",
    "SELECT a.v, a.n, min(a.k) FROM {j} WHERE a.k > 1",
    "SELECT * , count(*) FROM {j}",
    "SELECT count(*), count(a.v) FROM {j} WHERE a.k > 100",
    "SELECT sum(a.v), total(a.v), avg(a.v), max(a.n), group_concat(a.n) FROM {j} WHERE a.k > 100",
    "SELECT count(DISTINCT a.n), count(DISTINCT a.v), sum(DISTINCT a.k) FROM {j}",
    "SELECT count(*) FILTER (WHERE a.v > 1), group_concat(a.n) FILTER (WHERE a.k = 2) FROM {j}",
    "SELECT a.n, max(a.v) FILTER (WHERE a.k < 3) FROM {j}",
    "SELECT count(*) FROM {j} HAVING count(*) > 2",
    "SELECT a.n, count(*) FROM {j} HAVING sum(a.k) > 1000",
    "SELECT DISTINCT count(*), max(a.n) FROM {j} ORDER BY max(a.n) LIMIT 1",
    "SELECT count(*) FROM {j} LIMIT 0",
    "SELECT count(*) + max(a.k) FROM {j} WHERE a.n = 'x'",
    "SELECT a.k, count(*), count(DISTINCT a.v), group_concat(a.n, '/') FROM {j} GROUP BY a.k",
    "SELECT a.n, sum(a.k) FILTER (WHERE a.v > 1) FROM {j} GROUP BY a.n ORDER BY a.n",
    "SELECT a.n, count(*) FROM {j} GROUP BY a.n ORDER BY count(*) DESC, a.n",
];

// `b` and `e` columns, for the joins that have them.
const RIGHT_QUERIES: &[&str] = &[
    "SELECT count({r}.w), count(DISTINCT {r}.w), sum(DISTINCT {r}.w), min({r}.w) FROM {j}",
    "SELECT {r}.w, group_concat({r}.w, ' '), count(*) FILTER (WHERE {r}.w = 5) FROM {j}",
    "SELECT max({r}.w), {r}.k, a.v FROM {j}",
    "SELECT {r}.w, count(*) FROM {j} GROUP BY {r}.w",
];

struct TempDb(PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
        std::fs::remove_file(format!("{}-journal", self.0.display())).ok();
    }
}

fn database(label: &str, statements: &[&str]) -> TempDb {
    let path = std::env::temp_dir().join(format!(
        "db-core-join-agg-{label}-{}.db",
        std::process::id()
    ));
    std::fs::copy(FIXTURE, &path).expect("copy fixture");
    let mut e = RowEngine::open(&path).unwrap();
    for sql in statements.iter().flat_map(|s| s.split(';')) {
        if !sql.trim().is_empty() {
            e.run_query(sql)
                .unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
    }
    TempDb(path)
}

/// Each row in sqlite3's default list form.
fn ours(e: &mut RowEngine, sql: &str) -> Result<Vec<String>, String> {
    let result = e.run_query(sql).map_err(|err| err.to_string())?;
    let cell = |c: &Cell| match c {
        Cell::Null => String::new(),
        Cell::Int(i) => i.to_string(),
        Cell::Real(x) => format!("{x:?}"),
        Cell::Text(s) => s.clone(),
        other => panic!("{other:?}"),
    };
    Ok(result
        .rows
        .iter()
        .map(|row| row.iter().map(cell).collect::<Vec<_>>().join("|"))
        .collect())
}

/// `None` without the sqlite3 CLI.
fn theirs(db: &TempDb, sql: &str) -> Option<Result<Vec<String>, String>> {
    let out = Command::new("sqlite3").arg(&db.0).arg(sql).output().ok()?;
    if !out.status.success() {
        return Some(Err(String::from_utf8_lossy(&out.stderr).into_owned()));
    }
    Some(Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()))
}

#[test]
fn aggregates_over_a_join_answer_as_sqlite3_does() {
    let databases = [
        ("plain", database("plain", &[TABLES, ROWS])),
        ("indexed", database("indexed", &[TABLES, ROWS, INDEXES])),
    ];
    let mut wrong = Vec::new();
    for (label, db) in &databases {
        let mut e = RowEngine::open(&db.0).unwrap();
        for join in JOINS {
            let right = if join.contains(" e ") { "e" } else { "b" };
            let merged = join.contains("USING");
            let right_queries = RIGHT_QUERIES
                .iter()
                .filter(|q| !merged || !q.contains(".k"));
            for query in QUERIES.iter().chain(right_queries) {
                let sql = query.replace("{j}", join).replace("{r}", right);
                let Some(expected) = theirs(db, &sql) else {
                    return;
                };
                let got = ours(&mut e, &sql);
                if got != expected {
                    wrong.push(format!(
                        "{label}: {sql}\n  ours {got:?}\n  sqlite3 {expected:?}"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn an_integer_sum_overflowing_over_a_join_is_an_error() {
    let db = database(
        "overflow",
        &[
            TABLES,
            "INSERT INTO a(k) VALUES (1), (1); INSERT INTO b(k, w) VALUES (1, 9223372036854775807);",
        ],
    );
    let mut e = RowEngine::open(&db.0).unwrap();
    let got = ours(&mut e, "SELECT sum(b.w) FROM a JOIN b ON b.k = a.k");
    assert!(got.is_err_and(|err| err.contains("overflow")));
}
