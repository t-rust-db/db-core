// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! #1105: `IN (SELECT ...)` compares with sqlite3's collation and type
//! affinity, on every path it compiles to. #1103: a compound's arms read
//! the outer row. Every expected result below is sqlite3 3.55.0's.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230)"
)]

use db_core::engine::row::{CreateOptions, RowEngine};
use db_core::engine::Engine;

const SCHEMA: &str = "
    CREATE TABLE t(id INTEGER, nc TEXT COLLATE NOCASE, bin TEXT, i INTEGER, r REAL, x);
    CREATE TABLE u(id INTEGER, nc TEXT COLLATE NOCASE, bin TEXT, i INTEGER, r REAL, x);
";

const DATA: &[&str] = &[
    "INSERT INTO t VALUES (1,'a','a',1,1.0,'1'), (2,'B','B',2,2.5,2), (3,'c ','c ',3,3.0,x'33'), (4,NULL,NULL,NULL,NULL,NULL)",
    "INSERT INTO u VALUES (1,'A','A',1,1.0,1), (2,'b','b',2,2.0,'2'), (3,'C','C',5,5.0,'5')",
];

const AFFINITY_CASES: &[(&str, &[&str])] = &[
    (
        "SELECT id, nc IN (SELECT nc FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT nc FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT nc FROM u WHERE u.id = 1 UNION ALL SELECT nc FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT bin FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT bin FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT bin FROM u WHERE u.id = 1 UNION ALL SELECT bin FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT i FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT i FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT i FROM u WHERE u.id = 1 UNION ALL SELECT i FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT r FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT r FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT r FROM u WHERE u.id = 1 UNION ALL SELECT r FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT x FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT x FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, nc IN (SELECT x FROM u WHERE u.id = 1 UNION ALL SELECT x FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT nc FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT nc FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT nc FROM u WHERE u.id = 1 UNION ALL SELECT nc FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT bin FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT bin FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT bin FROM u WHERE u.id = 1 UNION ALL SELECT bin FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT i FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT i FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT i FROM u WHERE u.id = 1 UNION ALL SELECT i FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT r FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT r FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT r FROM u WHERE u.id = 1 UNION ALL SELECT r FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT x FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT x FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, bin IN (SELECT x FROM u WHERE u.id = 1 UNION ALL SELECT x FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT nc FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT nc FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT nc FROM u WHERE u.id = 1 UNION ALL SELECT nc FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT bin FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT bin FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT bin FROM u WHERE u.id = 1 UNION ALL SELECT bin FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT i FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT i FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT i FROM u WHERE u.id = 1 UNION ALL SELECT i FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT r FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT r FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT r FROM u WHERE u.id = 1 UNION ALL SELECT r FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT x FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT x FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, i IN (SELECT x FROM u WHERE u.id = 1 UNION ALL SELECT x FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT nc FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT nc FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT nc FROM u WHERE u.id = 1 UNION ALL SELECT nc FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT bin FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT bin FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT bin FROM u WHERE u.id = 1 UNION ALL SELECT bin FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT i FROM u) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT i FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT i FROM u WHERE u.id = 1 UNION ALL SELECT i FROM u) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT r FROM u) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT r FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT r FROM u WHERE u.id = 1 UNION ALL SELECT r FROM u) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT x FROM u) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT x FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, r IN (SELECT x FROM u WHERE u.id = 1 UNION ALL SELECT x FROM u) FROM t",
        &["1|1", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT nc FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT nc FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT nc FROM u WHERE u.id = 1 UNION ALL SELECT nc FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT bin FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT bin FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT bin FROM u WHERE u.id = 1 UNION ALL SELECT bin FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT i FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT i FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT i FROM u WHERE u.id = 1 UNION ALL SELECT i FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT r FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT r FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT r FROM u WHERE u.id = 1 UNION ALL SELECT r FROM u) FROM t",
        &["1|1", "2|1", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT x FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT x FROM u WHERE u.id >= t.id - t.id) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
    (
        "SELECT id, x IN (SELECT x FROM u WHERE u.id = 1 UNION ALL SELECT x FROM u) FROM t",
        &["1|0", "2|0", "3|0", "4|"],
    ),
];

const COLLATION_CASES: &[(&str, &[&str])] = &[
    ("SELECT id FROM t WHERE (id, nc, bin, i, r, x) IN (SELECT 0, 0, 0, 0, 0, 0 UNION ALL SELECT * FROM u)", &[]),
    ("SELECT id FROM t WHERE bin COLLATE RTRIM IN (SELECT bin FROM u WHERE id = 3 UNION SELECT 'c')", &["3"]),
    ("SELECT id FROM t WHERE bin IN (SELECT bin COLLATE NOCASE FROM u)", &["1", "2"]),
    ("SELECT id FROM t WHERE nc IN (SELECT nc COLLATE BINARY FROM u)", &[]),
    ("SELECT id FROM t WHERE nc COLLATE BINARY IN (SELECT nc FROM u)", &[]),
    ("SELECT id FROM t WHERE bin IN (SELECT nc FROM u WHERE 0 UNION ALL SELECT bin FROM u)", &[]),
    ("SELECT id FROM t WHERE bin IN (SELECT bin FROM u UNION ALL SELECT nc FROM u)", &[]),
    ("SELECT id FROM t WHERE nc IN (SELECT 'q' UNION SELECT 'A')", &["1"]),
    ("SELECT id FROM t WHERE nc NOT IN (SELECT bin FROM u)", &["3"]),
    ("SELECT id FROM t WHERE (nc, i) IN (SELECT bin, x FROM u)", &["1", "2"]),
    ("SELECT id FROM t WHERE (bin, i) IN (SELECT nc, r FROM u WHERE u.id = t.id)", &[]),
    ("SELECT id FROM t WHERE i IN (SELECT '1' UNION ALL SELECT '2')", &["1", "2"]),
    ("SELECT id FROM t WHERE '1' IN (SELECT 0 UNION ALL SELECT i FROM u)", &["1", "2", "3", "4"]),
    ("SELECT id FROM t WHERE '1' IN (SELECT i FROM u UNION ALL SELECT 0)", &[]),
    ("SELECT id FROM t WHERE i IN (SELECT bin FROM u UNION ALL SELECT 5)", &[]),
];

const CORRELATED_CASES: &[(&str, &[&str])] = &[
    ("SELECT id FROM t WHERE EXISTS (SELECT i FROM u WHERE u.id = t.id UNION SELECT i + 10 FROM u WHERE u.i = t.i)", &["1", "2", "3"]),
    ("SELECT id FROM t WHERE NOT EXISTS (SELECT i FROM u WHERE u.id = t.id UNION SELECT i + 10 FROM u WHERE u.i = t.i)", &["4"]),
    ("SELECT id FROM t WHERE i IN (SELECT i FROM u WHERE u.id = t.id UNION SELECT i + 10 FROM u WHERE u.i = t.i)", &["1", "2"]),
    ("SELECT id FROM t WHERE i NOT IN (SELECT i FROM u WHERE u.id = t.id UNION SELECT i + 10 FROM u WHERE u.i = t.i)", &["3", "4"]),
    ("SELECT id, (SELECT i FROM u WHERE u.id = t.id UNION SELECT i + 10 FROM u WHERE u.i = t.i) FROM t", &["1|1", "2|2", "3|5", "4|"]),
    ("SELECT id, (SELECT i FROM u WHERE u.id = t.id UNION SELECT i + 10 FROM u WHERE u.i = t.i ORDER BY 1 DESC) FROM t", &["1|11", "2|12", "3|5", "4|"]),
    ("SELECT id, (SELECT i FROM u WHERE u.id = t.id UNION SELECT i + 10 FROM u WHERE u.i = t.i ORDER BY 1 LIMIT 1 OFFSET 1) FROM t", &["1|11", "2|12", "3|", "4|"]),
    ("SELECT id FROM t WHERE EXISTS (SELECT i FROM u WHERE u.id = t.id UNION ALL SELECT i + 10 FROM u WHERE u.i = t.i)", &["1", "2", "3"]),
    ("SELECT id FROM t WHERE NOT EXISTS (SELECT i FROM u WHERE u.id = t.id UNION ALL SELECT i + 10 FROM u WHERE u.i = t.i)", &["4"]),
    ("SELECT id FROM t WHERE i IN (SELECT i FROM u WHERE u.id = t.id UNION ALL SELECT i + 10 FROM u WHERE u.i = t.i)", &["1", "2"]),
    ("SELECT id FROM t WHERE i NOT IN (SELECT i FROM u WHERE u.id = t.id UNION ALL SELECT i + 10 FROM u WHERE u.i = t.i)", &["3", "4"]),
    ("SELECT id, (SELECT i FROM u WHERE u.id = t.id UNION ALL SELECT i + 10 FROM u WHERE u.i = t.i) FROM t", &["1|1", "2|2", "3|5", "4|"]),
    ("SELECT id, (SELECT i FROM u WHERE u.id = t.id UNION ALL SELECT i + 10 FROM u WHERE u.i = t.i ORDER BY 1 DESC) FROM t", &["1|11", "2|12", "3|5", "4|"]),
    ("SELECT id, (SELECT i FROM u WHERE u.id = t.id UNION ALL SELECT i + 10 FROM u WHERE u.i = t.i ORDER BY 1 LIMIT 1 OFFSET 1) FROM t", &["1|11", "2|12", "3|", "4|"]),
    ("SELECT id, (SELECT t.i UNION ALL SELECT 9) FROM t", &["1|1", "2|2", "3|3", "4|"]),
    ("SELECT id, (SELECT i FROM u WHERE 0 UNION SELECT t.i) FROM t", &["1|1", "2|2", "3|3", "4|"]),
    ("SELECT id, t.nc IN (SELECT 'x' UNION SELECT t.bin) FROM t", &["1|1", "2|1", "3|1", "4|"]),
    ("SELECT id FROM t WHERE 'A' IN (SELECT 'x' UNION ALL SELECT t.nc)", &["1"]),
    ("SELECT id FROM t WHERE 1 IN (SELECT 'x' UNION ALL SELECT t.i)", &["1"]),
    ("SELECT id FROM t WHERE '1' IN (SELECT 'x' UNION ALL SELECT t.i)", &["1"]),
    ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.bin = t.nc UNION SELECT 1 WHERE 0)", &[]),
    ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE t.nc = u.bin UNION SELECT 1 WHERE 0)", &["1", "2"]),
    ("SELECT id FROM t WHERE EXISTS (SELECT 1 WHERE t.i > 1 UNION SELECT 1 FROM u WHERE 0)", &["2", "3"]),
    ("SELECT id FROM t WHERE EXISTS (SELECT i FROM u WHERE 0 UNION SELECT COUNT(*) FROM u WHERE u.i > t.i)", &["1", "2", "3", "4"]),
    ("SELECT id, (SELECT COUNT(*) FROM u WHERE u.i <= t.i UNION SELECT -1 WHERE 0) FROM t", &["1|1", "2|2", "3|2", "4|0"]),
    ("SELECT id, (SELECT id FROM u WHERE u.i = t.i GROUP BY id HAVING id = t.id UNION ALL SELECT -1) FROM t", &["1|1", "2|2", "3|-1", "4|-1"]),
    ("SELECT id, (SELECT u.id FROM u JOIN u AS v ON v.id = u.id AND v.id = t.id UNION SELECT 99) FROM t", &["1|1", "2|2", "3|3", "4|99"]),
    ("SELECT id, (SELECT i AS id FROM u WHERE id = 2 UNION ALL SELECT t.id) FROM t", &["1|2", "2|2", "3|2", "4|2"]),
];

const WRITES: &[&str] = &[
    "UPDATE t SET i = i + 100 WHERE EXISTS (SELECT 1 FROM u WHERE u.id = t.id AND u.i = t.i UNION SELECT 1 FROM u WHERE 0)",
    "DELETE FROM t WHERE id IN (SELECT id FROM u WHERE u.nc = t.bin UNION SELECT 4 WHERE t.i IS NULL)",
];
const AFTER_WRITES: &[&str] = &["3|3"];

fn check(label: &str, cases: &[(&str, &[&str])]) {
    let (path, mut engine) = database(label);
    let mut wrong = Vec::new();
    for (sql, expected) in cases {
        match rows(&mut engine, sql) {
            Ok(got) if got == *expected => {}
            got => wrong.push(format!("{sql}\n  sqlite3 {expected:?}\n  got {got:?}")),
        }
    }
    std::fs::remove_file(path).ok();
    assert!(
        wrong.is_empty(),
        "{} differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

fn database(label: &str) -> (std::path::PathBuf, RowEngine) {
    let path = std::env::temp_dir().join(format!(
        "db-core-subquery-semantics-{label}-{}.db",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();
    let mut engine = RowEngine::create(&path, CreateOptions::default(), SCHEMA).unwrap();
    for sql in DATA {
        engine.run_query(sql).unwrap();
    }
    (path, engine)
}

fn rows(engine: &mut RowEngine, sql: &str) -> Result<Vec<String>, String> {
    let result = engine.run_query(sql).map_err(|e| e.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect())
}

#[test]
fn in_applies_type_affinity() {
    check("affinity", AFFINITY_CASES);
}

#[test]
fn in_applies_collation() {
    check("collation", COLLATION_CASES);
}

#[test]
fn a_compound_arm_reads_the_outer_row() {
    check("correlated", CORRELATED_CASES);
}

#[test]
fn delete_and_update_read_the_outer_row_in_every_arm() {
    let (path, mut engine) = database("writes");
    for sql in WRITES {
        engine.run_query(sql).unwrap();
    }
    let after = rows(&mut engine, "SELECT id, i FROM t").unwrap();
    std::fs::remove_file(path).ok();
    assert_eq!(after, AFTER_WRITES);
}
