// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! #1102: `IN`, `EXISTS` and scalar subqueries run every arm of a compound,
//! and `DELETE` / `UPDATE` change the rows sqlite3 changes. Every expected
//! result below is sqlite3 3.55.0's.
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
    CREATE TABLE a(k);
    CREATE TABLE b(k, w);
";

fn database(label: &str) -> (TempDb, RowEngine) {
    let path = std::env::temp_dir().join(format!(
        "db-core-compound-subquery-{label}-{}.db",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();
    let guard = TempDb(path.clone());
    let mut engine = RowEngine::create(&path, CreateOptions::default(), SCHEMA).unwrap();
    for sql in [
        "INSERT INTO a VALUES (1), (2), (3)",
        "INSERT INTO b VALUES (7, 2)",
    ] {
        engine.run_query(sql).unwrap();
    }
    (guard, engine)
}

fn rows(engine: &mut RowEngine, sql: &str) -> Vec<String> {
    engine
        .run_query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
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

#[track_caller]
fn check(engine: &mut RowEngine, cases: &[(&str, &[&str])]) {
    for (sql, expected) in cases {
        assert_eq!(rows(engine, sql), *expected, "{sql}");
    }
}

#[test]
fn in_runs_every_arm() {
    let (_db, mut engine) = database("in");
    check(
        &mut engine,
        &[
            (
                "SELECT k FROM a WHERE k IN (SELECT w FROM b UNION ALL SELECT 1)",
                &["1", "2"],
            ),
            (
                "SELECT k FROM a WHERE k NOT IN (SELECT w FROM b UNION ALL SELECT 1)",
                &["3"],
            ),
            (
                "SELECT k FROM a WHERE k IN (SELECT w FROM b UNION SELECT 3)",
                &["2", "3"],
            ),
            (
                "SELECT k FROM a WHERE k IN (SELECT 1 UNION ALL SELECT 3)",
                &["1", "3"],
            ),
            (
                "SELECT k IN (SELECT w FROM b UNION SELECT 3) FROM a",
                &["0", "1", "1"],
            ),
            (
                "SELECT k FROM a WHERE (k, k) IN (SELECT w, w FROM b UNION SELECT 3, 3)",
                &["2", "3"],
            ),
            (
                "SELECT k FROM a WHERE k IN (SELECT k FROM a UNION SELECT w FROM b ORDER BY 1 DESC LIMIT 2)",
                &["2", "3"],
            ),
            (
                "SELECT k FROM a WHERE k = 1 OR k IN (SELECT w FROM b UNION SELECT 3)",
                &["1", "2", "3"],
            ),
        ],
    );
}

#[test]
fn exists_runs_every_arm() {
    let (_db, mut engine) = database("exists");
    check(
        &mut engine,
        &[
            (
                "SELECT k FROM a WHERE EXISTS (SELECT w FROM b WHERE 0 UNION ALL SELECT w FROM b)",
                &["1", "2", "3"],
            ),
            (
                "SELECT k FROM a WHERE NOT EXISTS (SELECT w FROM b WHERE 0 UNION SELECT w FROM b)",
                &[],
            ),
            (
                "SELECT EXISTS (SELECT w FROM b WHERE 0 UNION SELECT w FROM b WHERE 0)",
                &["0"],
            ),
        ],
    );
}

#[test]
fn a_scalar_subquery_reads_sqlite3s_row() {
    let (_db, mut engine) = database("scalar");
    check(
        &mut engine,
        &[
            ("SELECT (SELECT w FROM b WHERE 0 UNION SELECT 7)", &["7"]),
            ("SELECT (SELECT 5 UNION SELECT 1)", &["5"]),
            (
                "SELECT (SELECT 5 UNION ALL SELECT 3 UNION SELECT 1)",
                &["5"],
            ),
            (
                "SELECT (SELECT 5 UNION SELECT 3 UNION ALL SELECT 1)",
                &["1"],
            ),
            ("SELECT (SELECT 5 UNION SELECT 1 ORDER BY 1)", &["1"]),
            ("SELECT (SELECT 5 UNION SELECT 1 LIMIT 5)", &["1"]),
            ("SELECT (SELECT 3 UNION SELECT 1 LIMIT 1 OFFSET 1)", &["3"]),
            ("SELECT (SELECT 5 UNION SELECT 1 LIMIT 0)", &[""]),
            (
                "SELECT k, (SELECT w FROM b WHERE 0 UNION SELECT 9) FROM a",
                &["1|9", "2|9", "3|9"],
            ),
            (
                "SELECT k FROM a WHERE k = (SELECT w FROM b WHERE 0 UNION SELECT 2)",
                &["2"],
            ),
        ],
    );
}

#[test]
fn delete_and_update_keep_the_rows_sqlite3_keeps() {
    let (_db, mut engine) = database("write");
    engine
        .run_query("UPDATE a SET k = k + 10 WHERE k IN (SELECT w FROM b UNION SELECT 3)")
        .unwrap();
    check(&mut engine, &[("SELECT k FROM a", &["1", "12", "13"])]);
    engine
        .run_query("DELETE FROM a WHERE k NOT IN (SELECT w FROM b UNION ALL SELECT 1)")
        .unwrap();
    check(&mut engine, &[("SELECT k FROM a", &["1"])]);
}

#[test]
fn what_cannot_run_is_refused() {
    let (_db, mut engine) = database("refused");
    for sql in [
        // Arms of different widths.
        "SELECT 1 IN (SELECT 1 UNION ALL SELECT 1, 2)",
        "SELECT k FROM a WHERE k IN (SELECT w FROM b UNION SELECT w, w FROM b)",
        // Too many columns for the expression.
        "SELECT k FROM a WHERE k IN (SELECT w, w FROM b UNION SELECT 1, 1)",
    ] {
        assert!(engine.run_query(sql).is_err(), "{sql}");
    }
}

/// #1117: an aggregate over a `UNION ALL` in `FROM` reads the arms as they
/// are produced.
#[test]
fn an_aggregate_streams_a_union_all_in_from() {
    let (_db, mut engine) = database("stream");
    check(
        &mut engine,
        &[
            (
                "SELECT count(*), sum(k) FROM (SELECT k FROM a UNION ALL SELECT w FROM b)",
                &["4|8"],
            ),
            (
                "SELECT count(*) FROM (SELECT k FROM a UNION ALL SELECT w FROM b) WHERE k > 1",
                &["3"],
            ),
            // The constant is loaded once and both arms group by it.
            (
                "SELECT k % 2, count(*) FROM (SELECT k FROM a UNION ALL SELECT w FROM b) \
                 GROUP BY k % 2",
                &["0|2", "1|2"],
            ),
            (
                "SELECT k AS v, count(*) AS c FROM (SELECT k FROM a UNION ALL SELECT w FROM b) \
                 GROUP BY v ORDER BY c DESC, v LIMIT 2",
                &["2|2", "1|1"],
            ),
            // An arm that aggregates for itself.
            (
                "SELECT k, count(*) FROM (SELECT count(*) AS k FROM a UNION ALL SELECT k FROM a) \
                 GROUP BY k",
                &["1|1", "2|1", "3|2"],
            ),
        ],
    );
}

/// #1125: a compound `FROM`-subquery's column has no type where its arms
/// disagree, and the outer `WHERE` also filters inside each arm, under
/// that arm's own type.
#[test]
fn compound_columns_of_mixed_type_compare_as_sqlite() {
    let (_db, mut engine) = database("mixed");
    for sql in [
        "DROP TABLE a",
        "DROP TABLE b",
        "CREATE TABLE a(x INTEGER, y TEXT)",
        "CREATE TABLE b(x TEXT, y TEXT)",
        "INSERT INTO a VALUES (1,'a'),(2,'B'),(3,NULL),(NULL,'b'),(2,'b')",
        "INSERT INTO b VALUES ('1','A'),('2','b'),(NULL,NULL),('z','Z')",
    ] {
        engine.run_query(sql).unwrap();
    }
    check(
        &mut engine,
        &[
            (
                "SELECT quote(id), COUNT(*) FROM (SELECT x AS id, y FROM a UNION ALL SELECT x, y FROM b) WHERE id = '2' GROUP BY id ORDER BY 1",
                &["'2'|1"],
            ),
            (
                "SELECT quote(id), COUNT(*) FROM (SELECT x AS id, y FROM a UNION ALL SELECT x, y FROM b) WHERE id > 1 GROUP BY id ORDER BY 1",
                &["'2'|1", "'z'|1", "2|2", "3|1"],
            ),
            (
                "SELECT quote(id), COUNT(*) FROM (SELECT x AS id, y FROM a UNION ALL SELECT x, y FROM b) WHERE id = 2 GROUP BY id ORDER BY 1",
                &["2|2"],
            ),
            (
                "SELECT quote(x) FROM (SELECT * FROM a UNION ALL SELECT * FROM b) WHERE x > 1 ORDER BY 1",
                &["'2'", "'z'", "2", "2", "3"],
            ),
            (
                "SELECT count(*), count(s.id) FROM a LEFT JOIN (SELECT x AS id, y FROM a UNION ALL SELECT x, y FROM b) s ON a.x = s.id WHERE s.id > 1",
                &["7|7"],
            ),
            (
                "SELECT quote(id), COUNT(*) FROM (SELECT x AS id, y FROM b UNION ALL SELECT x, y FROM a) WHERE id = '2' GROUP BY id ORDER BY 1",
                &["'2'|1"],
            ),
            (
                "SELECT quote(id), COUNT(*) FROM (SELECT x AS id, y FROM b UNION ALL SELECT x, y FROM a) WHERE id > 1 GROUP BY id ORDER BY 1",
                &["'2'|1", "'z'|1", "2|2", "3|1"],
            ),
            (
                "SELECT quote(id), COUNT(*) FROM (SELECT x AS id, y FROM b UNION ALL SELECT x, y FROM a) WHERE id = 2 GROUP BY id ORDER BY 1",
                &["2|2"],
            ),
            (
                "SELECT quote(x) FROM (SELECT * FROM b UNION ALL SELECT * FROM a) WHERE x > 1 ORDER BY 1",
                &["'2'", "'z'", "2", "2", "3"],
            ),
            (
                "SELECT count(*), count(s.id) FROM a LEFT JOIN (SELECT x AS id, y FROM b UNION ALL SELECT x, y FROM a) s ON a.x = s.id WHERE s.id > 1",
                &["7|7"],
            ),
        ],
    );
}

/// A term never moves below the side an outer join pads with NULLs.
#[test]
fn where_stays_above_a_left_join() {
    let (_db, mut engine) = database("left-join");
    check(
        &mut engine,
        &[(
            "SELECT count(*), count(s.k) FROM a LEFT JOIN (SELECT k FROM a WHERE k <> 2) s \
             ON a.k = s.k WHERE s.k IS NULL",
            &["1|0"],
        )],
    );
}
