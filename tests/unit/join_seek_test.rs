// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Index seeks on the inner table of a join and of a correlated subquery
//! (db-core#243, db-core#1088), end to end through
//! `engine::row::RowEngine`. Every query runs against indexed tables and
//! unindexed twins holding the same rows, and the two must agree.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code fails fast (db-core#230); clippy.toml's allow-*-in-tests does not reach helper fns outside #[test]"
)]

use std::path::PathBuf;

use db_core::codegen::row::dispatch::compile_statement;
use db_core::codegen::row::TableSchema;
use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine};
use db_core::schema::{IndexSchema, IndexedColumn};
use db_core::value::Collation;
use db_core::vm::row::Opcode;

const FIXTURE: &str = "tests/fixtures/btrees/table_single_page.db";

struct TempDb(PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
        std::fs::remove_file(format!("{}-journal", self.0.display())).ok();
    }
}

/// `p` holds probe values of several types. `k` (indexed) and `s` (not)
/// hold the same rows: a rowid, a composite index, unique and non-unique
/// single-column indexes and a `NOCASE` one.
fn seeded(label: &str) -> (TempDb, RowEngine) {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "db-core-joinseek-{label}-{}.db",
        std::process::id()
    ));
    std::fs::copy(FIXTURE, &path).expect("copy fixture");
    let db = TempDb(path);
    let mut e = RowEngine::open(&db.0).expect("open");
    e.run_query(
        "CREATE TABLE p(id INTEGER PRIMARY KEY, x, t TEXT, n INTEGER); \
         CREATE TABLE k(id INTEGER PRIMARY KEY, src INTEGER, kind TEXT, name TEXT UNIQUE, \
                        num INTEGER UNIQUE, c TEXT COLLATE NOCASE, UNIQUE(src, kind)); \
         CREATE INDEX k_src ON k(src); \
         CREATE INDEX k_c ON k(c); \
         CREATE TABLE s(id INTEGER, src INTEGER, kind TEXT, name TEXT, num INTEGER, \
                        c TEXT COLLATE NOCASE); \
         INSERT INTO p(x, t, n) VALUES \
           (1, '1', 1), (NULL, NULL, NULL), ('2', 'abc', 2), (3.0, '3', 3), \
           (2.5, 'ABC', 9), ('zz', 'b', 1)",
    )
    .expect("create");
    for (id, src, kind, name, num, c) in [
        (1, "1", "'a'", "'1'", "1", "'abc'"),
        (2, "1", "'b'", "'3'", "3", "'b'"),
        (3, "2", "'a'", "'abc'", "2", "'ABC'"),
        (4, "NULL", "'a'", "NULL", "NULL", "NULL"),
        (5, "1", "'c'", "'b'", "9", "'x'"),
        (6, "3", "NULL", "'q'", "4", "'1'"),
    ] {
        for table in ["k", "s"] {
            e.run_query(&format!(
                "INSERT INTO {table} VALUES ({id}, {src}, {kind}, {name}, {num}, {c})"
            ))
            .expect("insert");
        }
    }
    (db, e)
}

fn rows(e: &mut RowEngine, sql: &str) -> Vec<Vec<Cell>> {
    let mut rows = e
        .run_query(sql)
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
        .rows;
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// `sql` names the inner table `{t}`: it must return the same rows from
/// the indexed `k` as from its unindexed twin.
fn check(e: &mut RowEngine, sql: &str) -> usize {
    let seek = rows(e, &sql.replace("{t}", "k"));
    let scan = rows(e, &sql.replace("{t}", "s"));
    assert_eq!(seek, scan, "{sql}");
    seek.len()
}

/// The plan for `sql` over the indexed table.
fn plan(e: &RowEngine, sql: &str) -> String {
    e.explain_plan(&sql.replace("{t}", "k"))
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
        .iter()
        .map(|r| r.detail.clone())
        .collect::<Vec<_>>()
        .join(" | ")
}

#[test]
fn every_probe_type_matches_what_a_scan_matches() {
    let (_db, mut e) = seeded("types");
    for probe in ["p.x", "p.t", "p.n", "p.id"] {
        for column in ["id", "src", "name", "num", "c"] {
            for join in ["JOIN", "LEFT JOIN"] {
                check(
                    &mut e,
                    &format!("SELECT p.id, j.id FROM p {join} {{t}} j ON j.{column} = {probe}"),
                );
                check(
                    &mut e,
                    &format!("SELECT p.id, j.id FROM p {join} {{t}} j ON {probe} = j.{column}"),
                );
            }
        }
    }
}

#[test]
fn inner_table_seeks_a_non_unique_or_composite_index() {
    let (_db, mut e) = seeded("prefix");
    let sql = "SELECT p.id, j.id FROM p JOIN {t} j ON j.src = p.n";
    assert!(plan(&e, sql).ends_with("(src=?)"), "{}", plan(&e, sql));
    // Three rows of `k` have src = 1, and two rows of `p` have n = 1.
    assert_eq!(check(&mut e, sql), 8);
}

#[test]
fn correlated_subqueries_see_every_index_entry() {
    let (_db, mut e) = seeded("subquery");
    for sql in [
        "SELECT p.id FROM p WHERE EXISTS (SELECT 1 FROM {t} j WHERE j.src = p.n)",
        "SELECT p.id FROM p WHERE NOT EXISTS (SELECT 1 FROM {t} j WHERE j.src = p.n)",
        "SELECT p.id, (SELECT j.kind FROM {t} j WHERE j.src = p.n) FROM p",
        "SELECT p.id FROM p WHERE EXISTS (SELECT 1 FROM {t} j WHERE j.src = p.n AND j.kind = 'c')",
        "SELECT p.id FROM p WHERE NOT EXISTS (SELECT 1 FROM {t} j WHERE j.src = p.n AND j.num = p.n)",
        "SELECT p.id, (SELECT j.id FROM {t} j WHERE j.name = p.n) FROM p",
        "SELECT p.id FROM p WHERE EXISTS (SELECT 1 FROM {t} j WHERE j.id = p.x)",
    ] {
        check(&mut e, sql);
    }
}

#[test]
fn seek_terms_come_from_on_and_where_conjunctions() {
    let (_db, mut e) = seeded("terms");
    for sql in [
        "SELECT p.id, j.id FROM p JOIN {t} j ON j.src = p.n AND j.kind = 'a'",
        "SELECT p.id, j.id FROM p JOIN {t} j ON j.kind <> 'a' AND j.src = p.n",
        "SELECT p.id, j.id FROM p CROSS JOIN {t} j WHERE j.src = p.n",
        "SELECT p.id, j.id FROM p, {t} j WHERE p.id > 1 AND p.n = j.src AND j.kind = 'c'",
        "SELECT p.id, j.id FROM p LEFT JOIN {t} j ON j.src = p.n AND j.kind = 'a'",
        "SELECT p.id, j.id FROM p LEFT JOIN {t} j ON j.id = p.id WHERE j.src = p.n",
        "SELECT p.id, j.id FROM p LEFT JOIN {t} j ON j.id = p.id WHERE j.src = 1",
        "SELECT p.id, j.id FROM p LEFT JOIN {t} j ON p.id > 1 WHERE j.src = p.n",
        "SELECT p.id, j.id FROM {t} j RIGHT JOIN p ON j.src = p.n WHERE j.id = p.id",
        "SELECT p.id, j.id, q.id FROM p LEFT JOIN {t} j ON j.src = p.n JOIN p q ON q.id = j.id",
    ] {
        check(&mut e, sql);
    }
}

#[test]
fn arithmetic_probes_and_first_table_seeks() {
    let (_db, mut e) = seeded("arithmetic");
    for sql in [
        "SELECT p.id, j.id FROM p JOIN {t} j ON j.id = p.id + 1",
        "SELECT p.id, j.id FROM p JOIN {t} j ON j.id = -(1 - p.n * 2)",
        "SELECT p.id, j.id FROM p JOIN {t} j ON j.src = p.n / 0",
        "SELECT p.id, j.id FROM p JOIN {t} j ON j.num = p.t + 1",
        "SELECT p.id, j.id FROM p JOIN {t} j ON j.name = p.n + 1",
        "SELECT j.id, p.id FROM {t} j JOIN p ON p.id = j.id WHERE j.id = 3",
        "SELECT j.id, p.id FROM {t} j JOIN p ON p.id = j.id WHERE j.name = '3'",
        "SELECT j.id, p.id FROM {t} j JOIN p ON p.id = j.src WHERE j.src = 1",
        "SELECT j.id, p.id FROM {t} j LEFT JOIN p ON p.id = j.id + 1 WHERE j.src = 2 - 1",
        "SELECT j.id, p.id FROM {t} j JOIN p ON p.id = j.id WHERE j.num = NULL",
    ] {
        check(&mut e, sql);
    }
    for sql in [
        "SELECT p.id, j.id FROM p JOIN {t} j ON j.id = p.id + 1",
        "SELECT j.id, p.id FROM {t} j JOIN p ON p.id = j.id WHERE j.src = 1",
    ] {
        let plan = plan(&e, sql);
        assert!(plan.contains("SEARCH k AS j"), "{sql}: {plan}");
    }
}

#[test]
fn the_plan_names_the_seek_the_program_makes() {
    let (_db, e) = seeded("plan");
    for (sql, expected) in [
        (
            "SELECT p.id FROM p JOIN {t} j ON j.id = p.n",
            "SCAN p | SEARCH k AS j USING INTEGER PRIMARY KEY (rowid=?)",
        ),
        (
            "SELECT p.id FROM p CROSS JOIN {t} j WHERE j.name = p.t",
            "SCAN p | SEARCH k AS j USING INDEX sqlite_autoindex_k_1 (name=?)",
        ),
        (
            "SELECT p.id FROM p LEFT JOIN {t} j ON j.id > 0 WHERE j.id = p.n",
            "SCAN p | SCAN k AS j",
        ),
        // No longer reports a seek on the first table that is not made.
        (
            "SELECT p.id FROM {t} j JOIN p ON p.id = j.id WHERE j.num > 2",
            "SCAN k AS j | SEARCH p USING INTEGER PRIMARY KEY (rowid=?)",
        ),
    ] {
        assert_eq!(plan(&e, sql), expected, "{sql}");
    }
    let full = plan(&e, "SELECT p.id FROM p FULL JOIN {t} j ON j.id = p.n");
    assert!(!full.contains("SEARCH"), "{full}");
}

#[test]
fn where_terms_tested_before_the_inner_loops() {
    let (_db, mut e) = seeded("pushdown");
    for sql in [
        "SELECT a.id, b.id, c.id FROM {t} a JOIN {t} b ON b.src = a.src JOIN p c ON c.id = b.id \
         WHERE a.id < b.id AND a.kind <> 'z'",
        "SELECT p.id, j.id, q.id FROM p JOIN {t} j ON j.src = p.n JOIN p q ON q.id = j.id \
         WHERE p.n = 1 AND j.kind IN ('a', 'c') AND q.id BETWEEN 1 AND 5",
        "SELECT p.id, j.id, q.id FROM p LEFT JOIN {t} j ON j.src = p.n JOIN p q ON q.id = p.id \
         WHERE p.n IS NOT NULL AND j.kind IS NULL",
        "SELECT a.id, b.id, c.id FROM {t} a JOIN p b ON b.n = a.src LEFT JOIN p c ON c.id = a.id \
         WHERE a.num > 1 AND b.id > 1 AND c.n IS NULL",
        "SELECT a.id, b.id FROM {t} a JOIN {t} b ON b.src = a.src WHERE a.rowid > 0 AND a.src = 1",
        "SELECT p.id, j.id FROM {t} j RIGHT JOIN p ON j.src = p.n JOIN p q ON q.id = p.id \
         WHERE p.n > 0",
    ] {
        check(&mut e, sql);
    }
}

#[test]
fn a_sorted_join_keeps_every_column_it_reads() {
    let (_db, mut e) = seeded("sorted");
    for sql in [
        "SELECT j.kind, p.id FROM p JOIN {t} j ON j.src = p.n ORDER BY j.num, p.t",
        "SELECT p.x FROM p JOIN {t} j ON j.src = p.n ORDER BY 1 DESC",
        "SELECT j.name AS z, p.n + j.id FROM p JOIN {t} j ON j.src = p.n ORDER BY z, p.id + j.id",
        "SELECT DISTINCT j.src FROM p LEFT JOIN {t} j ON j.src = p.n ORDER BY j.src",
        "SELECT j.*, p.n FROM p JOIN {t} j ON j.src = p.n ORDER BY p.id",
        "SELECT (j.c) COLLATE NOCASE, j.id FROM p JOIN {t} j ON j.id = p.id ORDER BY j.kind, 2",
    ] {
        check(&mut e, sql);
    }
}

#[test]
fn reads_an_index_covers_match_reads_of_the_table() {
    let (_db, mut e) = seeded("covering");
    e.run_query(
        "CREATE INDEX k_cover ON k(num, c, kind); \
         CREATE TABLE r(a INTEGER, v REAL, w TEXT); CREATE INDEX r_av ON r(a, v); \
         INSERT INTO r VALUES (1, 1, 'x'), (2, 2.5, 'y'), (3, 0.0, NULL), (1, NULL, 'z')",
    )
    .expect("create");
    for sql in [
        "SELECT p.id, j.src, j.id FROM p JOIN {t} j ON j.src = p.n",
        "SELECT p.id, j.rowid, j.num, j.c, j.kind FROM p JOIN {t} j ON j.num = p.n",
        "SELECT p.id, j.num, j.name FROM p JOIN {t} j ON j.num = p.n",
        "SELECT p.id, j.num FROM p LEFT JOIN {t} j ON j.num = p.n ORDER BY j.c, p.id",
        "SELECT p.id, count(j.kind), min(j.c) FROM p JOIN {t} j ON j.num = p.n GROUP BY p.id",
        "SELECT p.id, j.num FROM p JOIN {t} j ON j.num = p.n \
         WHERE EXISTS (SELECT 1 FROM p q WHERE q.n = j.num AND q.t = j.name)",
        "SELECT p.id, (SELECT q.t FROM p q WHERE q.id = j.id) FROM p JOIN {t} j ON j.num = p.n",
        "SELECT p.id, j.* FROM p JOIN {t} j ON j.num = p.n",
    ] {
        check(&mut e, sql);
    }
    let real = rows(
        &mut e,
        "SELECT typeof(r.v), r.v, r.a FROM p JOIN r ON r.a = p.n",
    );
    assert!(real.len() > 2);
    assert_eq!(
        real,
        rows(
            &mut e,
            "SELECT typeof(r.v), r.v, r.a FROM p, r WHERE +r.a = p.n"
        )
    );
}

#[test]
fn a_covered_table_is_never_sought() {
    let table = |name: &str, root_page: u32, index: Option<u32>| TableSchema {
        name: name.to_string(),
        columns: vec!["a".to_string(), "b".to_string()],
        column_types: vec![String::new(); 2],
        root_page,
        indexes: index
            .map(|root_page| IndexSchema {
                name: format!("{name}_a"),
                unique: false,
                columns: vec![IndexedColumn {
                    name: "a".to_string(),
                    desc: false,
                    collation: Collation::Binary,
                }],
                root_page,
            })
            .into_iter()
            .collect(),
        sql: format!("CREATE TABLE {name} (a, b)"),
        ..Default::default()
    };
    let schemas = [table("p", 2, None), table("j", 3, Some(4))];
    let seeks = |sql: &str| {
        compile_statement(sql, &schemas, &[])
            .unwrap_or_else(|err| panic!("{sql}: {err}"))
            .instructions
            .iter()
            .filter(|i| i.opcode == Opcode::SeekRowid)
            .count()
    };
    for sql in [
        "SELECT p.a, j.a FROM p JOIN j ON j.a = p.a",
        "SELECT p.b, j.rowid FROM p JOIN j ON j.a = p.a ORDER BY j.a",
        "SELECT p.a FROM p WHERE NOT EXISTS (SELECT 1 FROM j WHERE j.a = p.a)",
    ] {
        assert_eq!(seeks(sql), 0, "{sql}");
    }
    let uncovered = "SELECT p.a, j.b FROM p JOIN j ON j.a = p.a";
    assert_eq!(seeks(uncovered), 1, "{uncovered}");
}

/// The sorted and grouped joins buffer rows flat, where a rowid no
/// column holds needs a slot of its own.
#[test]
fn a_buffered_join_keeps_the_rowid_no_column_holds() {
    let (_db, mut e) = seeded("buffered_rowid");
    e.run_query(
        "CREATE TABLE u(a INTEGER, b INTEGER); CREATE TABLE w(k INTEGER); \
         INSERT INTO u(rowid, a, b) VALUES (7, 1, 10), (8, 2, 20); \
         INSERT INTO w VALUES (100), (200)",
    )
    .expect("create");
    for sql in [
        "SELECT u.rowid, w.k FROM u JOIN w ON u.a = 1 ORDER BY w.k",
        "SELECT w.rowid, u.oid FROM u JOIN w ON u.a = 1 ORDER BY w.k",
        "SELECT u.a, w.k FROM u JOIN w ON 1 ORDER BY u._rowid_ DESC, w.rowid",
        "SELECT u.rowid, count(w.rowid), max(u.rowid + w.rowid) FROM u JOIN w ON 1 GROUP BY u.rowid",
        "SELECT u.rowid, w.rowid, w.k FROM u FULL JOIN w ON u.a = w.k ORDER BY w.k, u.a",
        "SELECT * FROM u JOIN w ON 1 ORDER BY u.rowid, w.rowid",
    ] {
        check(&mut e, sql);
    }
}

/// `IS` compares two values as `=` does, under their affinity and
/// collation.
#[test]
fn is_compares_under_affinity_and_collation() {
    let (_db, mut e) = seeded("is_compare");
    e.run_query(
        "CREATE TABLE v(b TEXT, c REAL, a INTEGER, n TEXT COLLATE NOCASE); \
         INSERT INTO v VALUES ('1', 1, 1, '1'), ('a', 'a', 'a', 'A'), ('2.0', 2, 2, NULL), \
         (NULL, NULL, 3, 'x')",
    )
    .expect("create");
    for sql in [
        "SELECT a FROM v WHERE b IS c",
        "SELECT a FROM v WHERE b IS NOT a",
        "SELECT a FROM v WHERE n IS 'a'",
        "SELECT a FROM v WHERE 'A' IS b COLLATE NOCASE",
        "SELECT a, b IS c, n IS NOT b FROM v",
        "SELECT x.a, y.a FROM v x JOIN v y ON x.b IS y.c",
        "SELECT a, CASE b WHEN c THEN 1 ELSE 0 END, CASE n WHEN 'a' THEN 1 ELSE 0 END FROM v",
    ] {
        check(&mut e, sql);
    }
}

/// An unqualified name joined by `USING`/`NATURAL` is one column.
#[test]
fn a_using_column_needs_no_qualifier() {
    let (_db, mut e) = seeded("using");
    e.run_query(
        "CREATE TABLE ua(k INTEGER, x INTEGER); CREATE TABLE ub(k INTEGER, y INTEGER); \
         INSERT INTO ua VALUES (1, 10), (2, 20), (3, 30); \
         INSERT INTO ub VALUES (1, 100), (1, 101), (3, 300), (4, 400)",
    )
    .expect("create");
    for sql in [
        "SELECT k, x, y FROM ua JOIN ub USING (k) WHERE k = 1",
        "SELECT k, y FROM ua LEFT JOIN ub USING (k) ORDER BY k, y",
        "SELECT k, count(*) FROM ua NATURAL JOIN ub GROUP BY k HAVING k > 0",
        "SELECT a.k, k FROM ua a JOIN ua b USING (k) JOIN ub c USING (k) WHERE k < 3",
    ] {
        check(&mut e, sql);
    }
    // sqlite3 coalesces these, which is not supported: refused, not wrong.
    for sql in [
        "SELECT k FROM ua RIGHT JOIN ub USING (k)",
        "SELECT k FROM ua FULL JOIN ub USING (k)",
        "SELECT k FROM ua JOIN ub USING (k) JOIN ua z ON 1",
    ] {
        assert!(e.run_query(sql).is_err(), "{sql}");
    }
}
