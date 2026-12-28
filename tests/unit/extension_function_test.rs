// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Scalar functions registered from outside the crate (#1091).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230)"
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};

use db_core::engine::column::BatchEngine;
use db_core::engine::row::{CreateOptions, RowEngine};
use db_core::engine::{Cell, Engine};
use db_core::functions::{self, FunctionError};
use db_core::value::Value;

static NEXT: AtomicI64 = AtomicI64::new(0);

fn next_id(_: &[Value]) -> Result<Value, FunctionError> {
    Ok(Value::Integer(NEXT.fetch_add(1, Ordering::Relaxed)))
}

fn twice(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(match args.first() {
        Some(Value::Integer(i)) => Value::Integer(i.saturating_mul(2)),
        _ => Value::Null,
    })
}

fn register() {
    functions::register("ext_next_id", 0, false, next_id).unwrap();
    functions::register("ext_twice", 1, true, twice).unwrap();
}

/// A database file, removed on drop.
struct Db(PathBuf);

impl Db {
    fn new(name: &str) -> (Self, RowEngine) {
        let path =
            std::env::temp_dir().join(format!("db-core-ext-{name}-{}.db", std::process::id()));
        std::fs::remove_file(&path).ok();
        let engine = RowEngine::create(
            &path,
            CreateOptions::default(),
            "CREATE TABLE t(x INTEGER);",
        )
        .unwrap();
        (Db(path), engine)
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

fn column<E: Engine>(engine: &mut E, sql: &str) -> Vec<Cell> {
    engine
        .run_query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
        .into_iter()
        .map(|mut row| row.remove(0))
        .collect()
}

fn error<E: Engine>(engine: &mut E, sql: &str) -> String {
    match engine.run_query(sql) {
        Ok(_) => panic!("{sql}: expected an error"),
        Err(e) => e.to_string(),
    }
}

fn distinct(cells: &[Cell]) -> usize {
    cells
        .iter()
        .map(|c| format!("{c:?}"))
        .collect::<HashSet<_>>()
        .len()
}

#[test]
fn row_engine_calls_registered_functions_once_per_row() {
    register();
    let (_db, mut e) = Db::new("rows");
    e.run_query("INSERT INTO t VALUES (1), (2), (3)").unwrap();
    assert_eq!(
        column(&mut e, "SELECT EXT_Twice(x) FROM t ORDER BY x"),
        [Cell::Int(2), Cell::Int(4), Cell::Int(6)]
    );
    assert_eq!(distinct(&column(&mut e, "SELECT ext_next_id() FROM t")), 3);
    assert!(error(&mut e, "SELECT ext_twice(1, 2)").contains("wrong number of arguments"));
    assert!(error(&mut e, "SELECT ext_missing()").contains("no such function"));
}

#[test]
fn only_deterministic_functions_are_allowed_in_an_index() {
    register();
    let (_db, mut e) = Db::new("index");
    e.run_query("CREATE INDEX i1 ON t(ext_twice(x))").unwrap();
    assert!(error(&mut e, "CREATE INDEX i2 ON t(x + ext_next_id())")
        .contains("non-deterministic functions prohibited"));
}

#[test]
fn column_engine_calls_registered_functions_once_per_row() {
    register();
    let path = Path::new("tests/fixtures/parquet/production.parquet");
    let mut e = BatchEngine::open(path).unwrap();
    assert_eq!(
        column(
            &mut e,
            "SELECT ext_twice(id) FROM production ORDER BY id LIMIT 2"
        ),
        [Cell::Int(2), Cell::Int(4)]
    );
    let ids = column(&mut e, "SELECT ext_next_id() FROM production");
    assert_eq!(distinct(&ids), 5000);
}

#[test]
fn a_built_in_cannot_be_replaced() {
    for name in ["abs", "UPPER", "random", "count", "date_trunc", "__select"] {
        assert!(functions::register(name, 1, true, twice).is_err(), "{name}");
    }
}
