// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! The rowid, covering-index and skip-scan shortcuts enforce one equality:
//! every other term of the `WHERE` must still filter. sqlite3 runs the same
//! statements over the same file and must answer alike.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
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
    fn new() -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "db-core-seek-residual-{}-{}.db",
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
    let mut rows: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    rows.sort();
    Some(rows)
}

fn cells(rows: Vec<Vec<Cell>>) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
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
        .collect();
    out.sort();
    out
}

fn setup() -> (TempDb, RowEngine) {
    let db = TempDb::new();
    let mut e = RowEngine::open(&db.0).expect("open fixture copy");
    e.run_query(
        "CREATE TABLE c(id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, z INTEGER, s TEXT); \
         CREATE INDEX i ON c(a, b); CREATE INDEX i_s ON c(s); \
         INSERT INTO c VALUES(1,1,5,0,'1'),(2,1,6,1,'2'),(3,2,5,0,'1'),(4,5,5,1,'x')",
    )
    .expect("schema");
    (db, e)
}

const WHERES: [&str; 18] = [
    "a = 1",
    "a = 1 AND b = 6",
    "a = 1 AND b > 5",
    "a = 1 AND z = 1",
    "a = 1 AND id = 2",
    "a = 1 AND a = 2",
    "a = b AND b = 5",
    "a = 1 AND b = 5 AND b = 6",
    "a = 1 OR a = 1",
    "b = 5",
    "b = 5 AND z = 1",
    "b = 5 AND a = 2",
    "id = 2 AND a = 2",
    "id = 2 AND z = 0",
    "id = 2 AND z = 1",
    "id = 2 OR id = 2",
    "s = 1",
    "s = 1 OR s = 2",
];

#[test]
fn shortcut_seeks_keep_every_where_term() {
    let (db, mut e) = setup();
    if sqlite3(&db.0, "SELECT 1").is_none() {
        return;
    }
    let mut wrong = Vec::new();
    for analyzed in [false, true] {
        if analyzed {
            e.run_query("ANALYZE").expect("analyze");
        }
        for w in WHERES {
            for cols in ["a", "a, b", "a, z", "id, b", "s", "count(*)", "sum(a)"] {
                let sql = format!("SELECT {cols} FROM c WHERE {w}");
                let want = sqlite3(&db.0, &sql).unwrap();
                let got = cells(e.run_query(&sql).expect(&sql).rows);
                if got != want {
                    wrong.push(format!("{analyzed} {sql}: {got:?} != {want:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn a_repeated_parameter_probe_emits_each_row_once() {
    let (db, mut e) = setup();
    if sqlite3(&db.0, "SELECT 1").is_none() {
        return;
    }
    for sql in [
        "SELECT a FROM c WHERE a = ?1 OR a = ?2",
        "SELECT a, z FROM c WHERE a IN (?1, ?2)",
        "SELECT a, z FROM c WHERE id = ?1 OR id = ?2",
        "SELECT a, z FROM c WHERE id IN (?1, ?2)",
        "SELECT a FROM c WHERE a = ?1 AND z = ?2",
        "SELECT a, z FROM c WHERE id = ?1 AND z = ?2",
    ] {
        let params = [Value::Integer(1), Value::Integer(1)];
        let want = sqlite3(&db.0, &sql.replace("?1", "1").replace("?2", "1")).unwrap();
        let got = cells(e.run_query_with(sql, &params).expect(sql).rows);
        assert_eq!(got, want, "{sql}");
    }
}

#[test]
fn the_query_plan_reports_a_rowid_seek_with_a_residual_as_a_search() {
    let (_db, mut e) = setup();
    for filter in ["id = 2", "id = 2 AND z = 0", "z = 0 AND id = 2"] {
        let rows = e
            .run_query(&format!(
                "EXPLAIN QUERY PLAN SELECT * FROM c WHERE {filter}"
            ))
            .unwrap_or_else(|err| panic!("{filter}: {err}"))
            .rows;
        let plan = cells(rows).join("\n");
        assert!(
            plan.contains("USING INTEGER PRIMARY KEY"),
            "{filter}: {plan}"
        );
    }
}
