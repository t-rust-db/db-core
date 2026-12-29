// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Numeric index keys (#1099): integer and real keys order as sqlite3
//! orders them, exactly, also where `f64` can no longer tell them apart.
//! sqlite3 checks every file db-core writes and answers the same probes.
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

const FIXTURE: &str = "tests/fixtures/btrees/table_single_page.db";

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "db-core-idx-num-{label}-{}-{}.db",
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

fn rows(e: &mut RowEngine, sql: &str) -> Vec<String> {
    e.run_query(sql)
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
        .rows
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
        .collect()
}

/// Runs `steps` on db-core and on sqlite3 (each on its own copy of a
/// database built by `setup`), reopening db-core after every statement so
/// sqlite3 can read the file it wrote; `probes` must answer the same on
/// both after each step.
fn run_steps(setup: &str, steps: &[&str], probes: &[&str]) {
    let ours = TempDb::new("ours");
    let theirs = TempDb::new("theirs");
    {
        let mut e = RowEngine::open(&ours.0).unwrap();
        e.run_query("DROP TABLE t").unwrap();
        e.run_query(setup).unwrap();
    }
    sqlite3(&theirs.0, "DROP TABLE t");
    sqlite3(&theirs.0, setup);
    let check = |label: &str| {
        let mut e = RowEngine::open(&ours.0).unwrap();
        assert_eq!(rows(&mut e, "PRAGMA integrity_check"), ["ok"], "{label}");
        if let Some(verdict) = sqlite3(&ours.0, "PRAGMA integrity_check") {
            assert_eq!(verdict, ["ok"], "sqlite3 on db-core's file: {label}");
        }
        for probe in probes {
            if let Some(expected) = sqlite3(&theirs.0, probe) {
                assert_eq!(rows(&mut e, probe), expected, "{probe} {label}");
            }
        }
    };
    check("after setup");
    for step in steps {
        {
            let mut e = RowEngine::open(&ours.0).unwrap();
            e.run_query(step)
                .unwrap_or_else(|err| panic!("{step}: {err}"));
        }
        sqlite3(&theirs.0, step);
        check(step);
    }
}

// Larger integers go in before the real they would tie with through `f64`.
const KEYS: &str = "(1, 9007199254740993), (2, 9007199254740992.0), \
    (3, 9007199254740992), (4, 9007199254740991), (5, -9007199254740993), \
    (6, -9007199254740992.0), (7, 9223372036854775807), (8, 9223372036854775808.0), \
    (9, -9223372036854775808.0), (10, -9223372036854775807 - 1), (11, NULL), (12, 0), \
    (13, 1), (14, -1), (15, 127), (16, -32768), (17, 8388607), (18, -2147483648), \
    (19, 140737488355327), (20, 7.5), (21, 7), (22, 'kind'), (23, x'00')";

const PROBES: &[&str] = &[
    "SELECT id FROM t ORDER BY a, id",
    "SELECT id FROM t ORDER BY a DESC, id",
    "SELECT id FROM t WHERE a = 9007199254740992 ORDER BY id",
    "SELECT id FROM t WHERE a = 9007199254740992.0 ORDER BY id",
    "SELECT id FROM t WHERE a = 9007199254740993",
    "SELECT id FROM t WHERE a > 9007199254740992.0 ORDER BY id",
    "SELECT id FROM t WHERE a < -9007199254740992 ORDER BY id",
    "SELECT id FROM t WHERE a >= 9223372036854775807 ORDER BY id",
    "SELECT id FROM t WHERE a = -9223372036854775808.0 ORDER BY id",
    "SELECT id FROM t WHERE a = 7 ORDER BY id",
    "SELECT x.id, y.id FROM t x JOIN t y ON y.a = x.a ORDER BY x.id, y.id",
];

#[test]
fn integer_and_real_keys_order_exactly_like_sqlite3() {
    for direction in ["", "DESC"] {
        run_steps(
            &format!(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, a); CREATE INDEX t_a ON t(a {direction});"
            ),
            &[
                &format!("INSERT INTO t VALUES {KEYS}"),
                "DELETE FROM t WHERE id IN (2, 7, 10)",
                "INSERT INTO t VALUES (24, 9007199254740992.0), (25, 9223372036854775807)",
            ],
            PROBES,
        );
    }
}
