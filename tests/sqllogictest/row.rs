// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! The row engine's statement matrix: every `.test` file under
//! `tests/sqllogictest/row/` replays through `RowEngine::run_query` against
//! a fresh database. The expected results are sqlite3's, written by
//! `tools/gen_row_sqllogictest.py` -- never typed by hand -- so CI checks
//! the row engine against sqlite3 without running it.
//!
//! Records are sqllogictest's, with a row per line in sqlite3's
//! `.mode quote` form, so a value's type is compared as well:
//!
//! - `statement ok` / `statement error`: the SQL succeeds / is refused.
//! - `query <nosort|rowsort>`, the SQL, `----`, the rows.
//!
//! Set `ROW_SLT_REPORT` to a path to have every difference written there.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    reason = "test code fails fast (db-core#230)"
)]

use std::fmt::Write as _;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use db_core::engine::row::{CreateOptions, RowEngine};
use db_core::engine::{Cell, Engine};

/// sqlite3's `.mode quote`, except that a real prints at round-trip
/// precision and is compared as a number.
fn quote(cell: &Cell) -> String {
    match cell {
        Cell::Null => "NULL".to_string(),
        Cell::Int(i) => i.to_string(),
        Cell::Real(x) => format!("{x:?}"),
        Cell::Bool(b) => i64::from(*b).to_string(),
        Cell::Text(s) => {
            let s = s.split('\0').next().unwrap_or_default();
            format!("'{}'", s.replace('\'', "''"))
        }
        Cell::Blob(b) => {
            let hex = b.iter().fold(String::new(), |mut hex, byte| {
                write!(hex, "{byte:02x}").ok();
                hex
            });
            format!("X'{hex}'")
        }
        other => other.to_string(),
    }
}

/// A row's cells: split at the commas outside quotes.
fn cells(row: &str) -> Vec<&str> {
    let mut quoted = false;
    row.split(|c| {
        quoted ^= c == '\'';
        c == ',' && !quoted
    })
    .collect()
}

fn same_cell(got: &str, want: &str) -> bool {
    if got.eq_ignore_ascii_case(want) && (got.starts_with("X'") || got == want) {
        return true;
    }
    let real = |s: &str| {
        (s.contains(['.', 'e', 'E', 'I']) && !s.starts_with(['\'', 'X']))
            .then(|| s.parse::<f64>().ok())
            .flatten()
    };
    match (real(got), real(want)) {
        (Some(a), Some(b)) => a == b || (a - b).abs() <= a.abs().max(b.abs()) * 1e-12,
        _ => false,
    }
}

fn same_rows(got: &[String], want: &[&str]) -> bool {
    got.len() == want.len()
        && got.iter().zip(want).all(|(g, w)| {
            let (g, w) = (cells(g), cells(w));
            g.len() == w.len() && g.iter().zip(w).all(|(g, w)| same_cell(g, w))
        })
}

/// What went wrong with one record, if anything.
fn check(engine: &mut RowEngine, header: &str, body: &[&str]) -> Option<String> {
    let split = body.iter().position(|l| *l == "----");
    let sql = body.get(..split.unwrap_or(body.len()))?.join("\n");
    let result = panic::catch_unwind(AssertUnwindSafe(|| engine.run_query(&sql)));
    let Ok(result) = result else {
        return Some(format!("{sql}\n  panicked"));
    };
    match (header, result) {
        ("statement ok", Ok(_)) | ("statement error", Err(_)) => None,
        ("statement error", Ok(_)) => Some(format!("{sql}\n  sqlite3 refuses; accepted")),
        (_, Err(e)) => Some(format!("{sql}\n  refused: {e}")),
        (_, Ok(result)) => {
            let mut got: Vec<String> = result
                .rows
                .iter()
                .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
                .collect();
            let want = body.get(split? + 1..)?;
            if header == "query rowsort" {
                // Sorted by the text sqlite3 printed, so order ours alike.
                // Case decides ties, so 'a' and 'A' land in one order on both sides.
                let key = |row: &str| {
                    let row = row.replace(".0,", ",").replace("X'", "x'");
                    (row.to_ascii_lowercase(), row)
                };
                got.sort_by_key(|row| key(row));
                let mut want: Vec<&str> = want.to_vec();
                want.sort_by_key(|row| key(row));
                return (!same_rows(&got, &want))
                    .then(|| format!("{sql}\n  sqlite3 {want:?}\n  got     {got:?}"));
            }
            (!same_rows(&got, want))
                .then(|| format!("{sql}\n  sqlite3 {want:?}\n  got     {got:?}"))
        }
    }
}

fn run_file(path: &Path) -> (usize, Vec<String>) {
    let name = path.file_stem().unwrap().to_string_lossy();
    let db: PathBuf =
        std::env::temp_dir().join(format!("db-core-row-slt-{name}-{}.db", std::process::id()));
    std::fs::remove_file(&db).ok();
    let mut engine = RowEngine::create(&db, CreateOptions::default(), "").unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    let mut records = 0;
    let mut wrong = Vec::new();
    for block in text.split("\n\n") {
        let mut lines = block
            .trim_end_matches('\n')
            .lines()
            .filter(|l| !l.starts_with('#'));
        let Some(header) = lines.find(|l| !l.is_empty()) else {
            continue;
        };
        records += 1;
        let body: Vec<&str> = lines.collect();
        if let Some(difference) = check(&mut engine, header, &body) {
            wrong.push(format!("[{name}] {difference}"));
        }
    }
    std::fs::remove_file(&db).ok();
    (records, wrong)
}

#[test]
fn the_row_engine_answers_as_sqlite3_does() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sqllogictest/row");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    let (mut records, mut wrong) = (0, Vec::new());
    for file in files {
        let (n, mut differences) = run_file(&file);
        records += n;
        wrong.append(&mut differences);
    }
    if let Ok(report) = std::env::var("ROW_SLT_REPORT") {
        std::fs::write(report, wrong.join("\n\n")).unwrap();
    }
    assert!(records > 0, "no records");
    let shown: Vec<&String> = wrong.iter().take(20).collect();
    assert!(
        wrong.is_empty(),
        "{} of {records} differ from sqlite3, the first of them:\n{}",
        wrong.len(),
        shown
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
}
