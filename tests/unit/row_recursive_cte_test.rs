// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `WITH RECURSIVE` in the row engine (#1077), checked against `sqlite3`.
//! Needs `sqlite3` on `PATH`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code fails fast (db-core#230); clippy.toml's allow-*-in-tests does not reach helper fns outside #[test]"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use db_core::engine::row::RowEngine;
use db_core::engine::{Cell, Engine};

fn sqlite3(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .args(["-batch", "-bail"])
        .arg(db)
        .arg(sql)
        .output()
        .expect("sqlite3 on PATH");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A database file made by sqlite3, removed on drop.
struct Db(PathBuf);

impl Db {
    fn new(sql: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "db-core-recursive-{}-{}.db",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::remove_file(&path).ok();
        sqlite3(&path, sql);
        Db(path)
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

/// Rows as sqlite3's list mode prints them, with `quote()`d columns.
fn rows(e: &mut RowEngine, sql: &str) -> String {
    e.run_query(sql)
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
        .rows
        .iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .map(|cell| match cell {
                    Cell::Int(i) => i.to_string(),
                    Cell::Text(t) => t.to_string(),
                    Cell::Null => String::new(),
                    other => format!("{other:?}"),
                })
                .collect();
            format!("{}\n", cells.join("|"))
        })
        .collect()
}

const GRAPH: &str = "
    CREATE TABLE edge(src INTEGER, dst INTEGER);
    INSERT INTO edge VALUES (1,2),(1,3),(2,4),(3,4),(4,5),(7,8);
    CREATE TABLE cycle(src INTEGER, dst INTEGER);
    INSERT INTO cycle VALUES (1,2),(2,3),(3,1),(3,4),(4,4);
    CREATE INDEX cycle_src ON cycle(src);
    CREATE TABLE names(id INTEGER PRIMARY KEY, name TEXT);
    INSERT INTO names VALUES (1,'a'),(2,'B'),(3,'c'),(4,NULL),(5,'e');
    CREATE VIEW reach AS WITH RECURSIVE r(n) AS
      (SELECT 1 UNION SELECT dst FROM edge, r WHERE src = n) SELECT n FROM r;";

/// Every query returns the same rows, in the same order, as sqlite3.
const SAME: &[&str] = &[
    // Transitive closure, hop distance, cycles.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT dst FROM edge, r WHERE src = n) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT dst FROM r JOIN edge ON src = n) SELECT n FROM r",
    "WITH RECURSIVE r(n, hops) AS (SELECT 1, 0 UNION ALL
       SELECT dst, hops + 1 FROM r JOIN edge ON src = n) SELECT n, min(hops) FROM r GROUP BY n",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT dst FROM cycle, r WHERE src = n) SELECT n FROM r",
    "WITH RECURSIVE r(n, hops) AS (SELECT 1, 0 UNION
       SELECT dst, hops + 1 FROM cycle, r WHERE src = n AND hops < 6) SELECT * FROM r",
    "WITH RECURSIVE r(a, b) AS (SELECT src, dst FROM edge UNION
       SELECT r.a, edge.dst FROM r, edge WHERE edge.src = r.b) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 4 UNION SELECT src FROM edge, r WHERE dst = n) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT dst FROM r LEFT JOIN edge ON src = n
       WHERE n IS NOT NULL) SELECT quote(n) FROM r",
    // RECURSIVE is optional; names and column lists.
    "WITH r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT * FROM r",
    "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT r.n + 1 FROM r WHERE r.n < 3)
       SELECT * FROM r a, r b",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT q.n + 1 FROM r AS q WHERE q.n < 3) SELECT * FROM r",
    "WITH RECURSIVE edge(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM edge WHERE n < 3) SELECT * FROM edge",
    // Several seeds and several recursive cores.
    "WITH RECURSIVE r(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT sum(n) FROM r",
    "WITH RECURSIVE r(n) AS (VALUES (1), (5) UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT 2 UNION
       SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n * 2 FROM r WHERE n < 4
       UNION ALL SELECT n * 2 + 1 FROM r WHERE n < 4) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT src FROM edge WHERE src > 3 UNION
       SELECT dst FROM edge, r WHERE src = n) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 0 WHERE 0 UNION ALL SELECT n + 1 FROM r) SELECT count(*) FROM r",
    // UNION compares under the column's collation and keeps types apart.
    "WITH RECURSIVE r(x) AS (SELECT '1' UNION SELECT 1 UNION SELECT x FROM r) SELECT quote(x) FROM r",
    "WITH RECURSIVE r(x) AS (SELECT 'a' COLLATE NOCASE UNION SELECT 'A' FROM r) SELECT x FROM r",
    "WITH RECURSIVE r(x) AS (SELECT NULL UNION SELECT x FROM r) SELECT quote(x) FROM r",
    "WITH RECURSIVE r(n) AS (SELECT DISTINCT 1 UNION ALL SELECT DISTINCT dst FROM edge, r
       WHERE src = n) SELECT n FROM r",
    // ORDER BY makes the queue a priority queue.
    "WITH RECURSIVE r(n, d) AS (SELECT 1, 0 UNION ALL
       SELECT dst, d + 1 FROM edge, r WHERE src = n ORDER BY 2) SELECT * FROM r",
    "WITH RECURSIVE r(n, d) AS (SELECT 1, 0 UNION ALL
       SELECT dst, d + 1 FROM edge, r WHERE src = n ORDER BY 2 DESC, 1 DESC) SELECT * FROM r",
    "WITH RECURSIVE r(x, d) AS (SELECT name, id FROM names WHERE id = 1 UNION ALL
       SELECT name, names.id FROM names, r WHERE names.id > r.d AND names.id <= r.d + 2 AND d < 4
       ORDER BY 1 COLLATE NOCASE DESC) SELECT quote(x), d FROM r",
    // LIMIT and OFFSET inside the CTE stop the recursion.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r LIMIT 3) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r LIMIT 3 OFFSET 2) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r LIMIT -1 OFFSET 2)
       SELECT n FROM r LIMIT 2",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r LIMIT 0) SELECT count(*) FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 9
       ORDER BY 1 DESC LIMIT 3) SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT dst FROM cycle, r WHERE src = n LIMIT 2)
       SELECT n FROM r",
    // LIMIT on a plain read of an endless CTE stops it.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT n FROM r LIMIT 5",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT n * 10 FROM r LIMIT 3 OFFSET 4",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT n FROM r LIMIT 2, 3",
    // Used from elsewhere in a statement.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3),
       s(m) AS (SELECT n FROM r UNION ALL SELECT m + 10 FROM s WHERE m < 20) SELECT * FROM s",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3)
       SELECT name FROM names WHERE id IN (SELECT n FROM r)",
    "SELECT id, (WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT dst FROM edge, r WHERE src = n)
       SELECT count(*) FROM r) FROM names",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT names.name, r.n FROM r JOIN names ON names.id = r.n WHERE r.n > 1 ORDER BY r.n DESC",
    "SELECT * FROM (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3)
       SELECT n FROM r) WHERE n > 1",
    "SELECT n FROM reach",
    // A `WITH` below a statement that has none.
    "SELECT * FROM (WITH r AS (SELECT src FROM edge) SELECT * FROM r)",
    "SELECT id FROM names WHERE id IN
       (SELECT * FROM (WITH r(n) AS (SELECT 1 UNION ALL SELECT 2) SELECT n FROM r))",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3)
       SELECT n FROM r UNION ALL SELECT n FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL
       SELECT n + 1 FROM r WHERE n < (SELECT max(dst) FROM edge)) SELECT count(*) FROM r",
    "WITH RECURSIVE r(n) AS (WITH s AS (SELECT dst, src FROM edge) SELECT 1 UNION
       SELECT dst FROM s, r WHERE src = n) SELECT n FROM r",
    // The recursion runs only as far as the outer query reads it.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM r WHERE n > 2 LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM r, edge WHERE src = n LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM edge, r WHERE src = n LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n, dst FROM r JOIN edge ON src = n LIMIT 4",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n, dst FROM r LEFT JOIN edge ON src = n LIMIT 8",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM r, edge LIMIT 9",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n, name FROM r, names WHERE id = n LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n, name FROM names, r WHERE id = n LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT count(*) FROM (SELECT n FROM r LIMIT 4)",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT (SELECT n FROM r WHERE n > 3 LIMIT 1)",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT EXISTS (SELECT 1 FROM r WHERE n > 5)",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT src, (SELECT n FROM r WHERE n > src LIMIT 1) FROM edge",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT src FROM edge WHERE EXISTS (SELECT 1 FROM r WHERE n > src)",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT DISTINCT n % 3 FROM r LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM r UNION ALL SELECT 0 LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT 0 UNION ALL SELECT n FROM r LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT m FROM (SELECT n * 2 AS m FROM r) WHERE m > 4 LIMIT 2",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM r LIMIT 0",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM r LIMIT 2 + 1 OFFSET 1 + 1",
    // LIMIT is met by exactly as many rows as there ever will be.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM r WHERE n <= 3 LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT n FROM edge, r WHERE src = n AND n <= 2 LIMIT 3",
    // Subqueries over the CTE are read as far as they are needed too.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r),
                    s(m) AS (SELECT n * 10 FROM r)
       SELECT m FROM s WHERE m > 10 LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT k FROM (SELECT m + 1 AS k FROM (SELECT n * 2 AS m FROM r)) LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)
       SELECT dst FROM (SELECT n AS m FROM r), edge WHERE src = m LIMIT 3",
    // A subquery inside an aggregate's argument keeps its own count.
    "SELECT sum((SELECT count(*) FROM edge x WHERE x.src <= e.dst)) FROM edge e",
    "SELECT src, max((SELECT sum(dst) FROM edge x WHERE x.src < e.src)) FROM edge e GROUP BY src",
    // A CTE read twice, or all at once, still sees every row.
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT x.n, y.n FROM r x, r y",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT x.n, y.n FROM r x, r y WHERE x.n = y.n LIMIT 3",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT x.n, y.n FROM r x LEFT JOIN r y ON y.n = x.n + 1",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT src, n FROM edge LEFT JOIN r ON n = src",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT n FROM r WHERE n IN (SELECT n FROM r) ORDER BY n DESC",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT src, (SELECT count(*) FROM r WHERE n < src) FROM edge",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT count(*), max(n) FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT sum(n) OVER (ORDER BY n) FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
       SELECT n FROM r WHERE n > 1 UNION ALL SELECT n FROM r",
    "WITH RECURSIVE a(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM a WHERE n < 4),
       b(m) AS (SELECT n FROM a WHERE n = 2 UNION ALL SELECT m * 2 FROM b)
       SELECT m FROM b LIMIT 5",
];

#[test]
fn recursive_ctes_match_sqlite3() {
    let db = Db::new(GRAPH);
    let mut e = RowEngine::open(&db.0).unwrap();
    let mut wrong = Vec::new();
    for sql in SAME {
        let want = sqlite3(&db.0, sql);
        let got = e.run_query(sql).map(|_| rows(&mut e, sql));
        match got {
            Ok(got) if got == want => {}
            Ok(got) => wrong.push(format!("{sql}\n  sqlite3: {want:?}\n  db-core: {got:?}")),
            Err(err) => wrong.push(format!("{sql}\n  db-core: {err}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// These need the CTE's last row, which an endless one never produces.
const ENDLESS: &[&str] = &[
    "SELECT n FROM r ORDER BY n DESC LIMIT 3",
    "SELECT max(n) FROM r",
];

#[test]
fn an_endless_recursion_that_must_be_read_to_its_end_fails() {
    let db = Db::new(GRAPH);
    let mut e = RowEngine::open(&db.0).unwrap();
    for select in ENDLESS {
        let sql =
            format!("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) {select}");
        let err = e.run_query(&sql).map(|r| r.rows.len()).unwrap_err();
        assert!(
            err.to_string().contains("maximum row count"),
            "{sql}: {err}"
        );
    }
}

/// A recursion is limited in rows, not in instructions (#968): these run more
/// than `MAX_STEPS` instructions and finish, as in sqlite3.
const LONG: &[&str] = &[
    "WITH RECURSIVE c(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM c LIMIT 900000)
       SELECT COUNT(*), SUM(i) FROM c",
    "WITH RECURSIVE c(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM c LIMIT 10)
       SELECT COUNT(*) FROM t, c WHERE t.n = c.i",
];

#[test]
fn a_long_recursion_matches_sqlite3() {
    let db = Db::new(
        "CREATE TABLE t(n INTEGER);
         WITH RECURSIVE g(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM g LIMIT 300000)
           INSERT INTO t SELECT i FROM g;",
    );
    let mut e = RowEngine::open(&db.0).unwrap();
    for sql in LONG {
        assert_eq!(rows(&mut e, sql), sqlite3(&db.0, sql), "{sql}");
    }
}

/// sqlite3 refuses these, and so does db-core, with the same message.
const REFUSED: &[&str] = &[
    "WITH RECURSIVE r(n) AS (SELECT n FROM r) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT n + 1 FROM r UNION ALL SELECT 1) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 INTERSECT SELECT n + 1 FROM r) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 EXCEPT SELECT n + 1 FROM r) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r UNION SELECT n + 2 FROM r)
       SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT n + 1 FROM r UNION SELECT 2) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT r.n FROM r, r AS q) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT count(*) FROM r) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n FROM r GROUP BY n) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT row_number() OVER () FROM r) SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT 2 FROM edge WHERE src IN (SELECT n FROM r))
       SELECT * FROM r",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT src FROM (SELECT * FROM r), edge)
       SELECT * FROM r",
    "WITH RECURSIVE r(a, b) AS (SELECT 1 UNION ALL SELECT a + 1 FROM r) SELECT * FROM r",
    "WITH RECURSIVE r(a) AS (SELECT 1 UNION ALL SELECT a, 2 FROM r) SELECT * FROM r",
];

#[test]
fn recursive_ctes_are_refused_as_sqlite3_refuses_them() {
    let db = Db::new(GRAPH);
    let mut e = RowEngine::open(&db.0).unwrap();
    for sql in REFUSED {
        let out = Command::new("sqlite3")
            .arg("-batch")
            .arg(&db.0)
            .arg(sql)
            .output()
            .expect("sqlite3 on PATH");
        let want = String::from_utf8(out.stderr).unwrap();
        let ours = e
            .run_query(sql)
            .map(|r| r.rows.len())
            .map_err(|e| e.to_string());
        let ours = ours.expect_err(sql);
        // `Parse error: <message>` or, in older shells, `Error: in prepare, <message>`.
        let message = want
            .lines()
            .next()
            .and_then(|line| line.split_once(": "))
            .map(|(_, message)| message.strip_prefix("in prepare, ").unwrap_or(message))
            .unwrap_or_else(|| panic!("sqlite3 accepted {sql}"));
        assert!(
            ours.contains(message),
            "{sql}\n sqlite3: {message}\n db-core: {ours}"
        );
    }
}

#[test]
fn insert_from_a_recursive_cte_matches_sqlite3() {
    let ours = Db::new("CREATE TABLE t(n INTEGER);");
    let theirs = Db::new("CREATE TABLE t(n INTEGER);");
    let inserts = [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 4)
         INSERT INTO t SELECT n FROM r",
        "INSERT INTO t WITH RECURSIVE r(n) AS (SELECT 10 UNION ALL SELECT n + 1 FROM r)
         SELECT n FROM r LIMIT 3",
    ];
    let mut e = RowEngine::open(&ours.0).unwrap();
    for sql in inserts {
        e.run_query(sql).unwrap();
        sqlite3(&theirs.0, sql);
    }
    assert_eq!(
        rows(&mut e, "SELECT n FROM t"),
        sqlite3(&theirs.0, "SELECT n FROM t")
    );
}

/// Windows sqlite3 answers row by row, so an outer `LIMIT` ends them.
const STREAMED: [&str; 14] = [
    "row_number() OVER ()",
    "row_number() OVER (ROWS UNBOUNDED PRECEDING)",
    "lag(n) OVER ()",
    "lag(n, 2, -1) OVER ()",
    "sum(n) OVER (ROWS UNBOUNDED PRECEDING)",
    "sum(n) OVER (ROWS 1 PRECEDING)",
    "sum(n) OVER (ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)",
    "max(n) OVER (ROWS BETWEEN CURRENT ROW AND 2 FOLLOWING)",
    "count(*) OVER (ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING)",
    "sum(n) OVER (ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING)",
    "sum(n) FILTER (WHERE n % 2) OVER (ROWS UNBOUNDED PRECEDING)",
    "sum(n) OVER (ROWS UNBOUNDED PRECEDING EXCLUDE CURRENT ROW)",
    "group_concat(n) OVER (ROWS BETWEEN UNBOUNDED PRECEDING AND 1 FOLLOWING EXCLUDE TIES)",
    "row_number() OVER (), sum(n) OVER (ROWS 1 PRECEDING)",
];

/// Windows that need every row first.
const WHOLE: [&str; 12] = [
    "rank() OVER ()",
    "ntile(2) OVER ()",
    "lead(n) OVER ()",
    "lag(n, -1) OVER ()",
    "first_value(n) OVER ()",
    "sum(n) OVER ()",
    "sum(n) OVER (RANGE UNBOUNDED PRECEDING)",
    "sum(n) OVER (GROUPS UNBOUNDED PRECEDING)",
    "sum(n) OVER (ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)",
    "row_number() OVER (ORDER BY n)",
    "row_number() OVER (PARTITION BY n % 2)",
    "row_number() OVER (), sum(n) OVER ()",
];

fn counting(last: Option<u32>) -> String {
    let bound = last.map_or(String::new(), |n| format!(" WHERE n < {n}"));
    format!("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r{bound}) ")
}

#[test]
fn windows_over_a_finite_recursive_cte_match_sqlite3() {
    let db = Db::new(GRAPH);
    let mut e = RowEngine::open(&db.0).unwrap();
    for window in STREAMED.iter().chain(&WHOLE) {
        // Fewer rows than some frames look ahead, and more.
        for last in [1, 2, 9] {
            let sql = format!("{}SELECT n, {window} FROM r", counting(Some(last)));
            assert_eq!(rows(&mut e, &sql), sqlite3(&db.0, &sql), "{sql}");
        }
    }
}

#[test]
fn an_outer_limit_stops_a_streamed_window_as_in_sqlite3() {
    let db = Db::new(GRAPH);
    let mut e = RowEngine::open(&db.0).unwrap();
    let endless = counting(None);
    let mut queries: Vec<String> = STREAMED
        .iter()
        .map(|w| format!("SELECT n, {w} FROM r LIMIT 5"))
        .collect();
    queries.extend(
        [
            "SELECT n, row_number() OVER () FROM r WHERE n % 2 = 0 LIMIT 3",
            "SELECT row_number() OVER () FROM r LIMIT 2 OFFSET 3",
            "SELECT DISTINCT row_number() OVER () FROM r LIMIT 3",
            "SELECT * FROM (SELECT row_number() OVER () FROM r) LIMIT 3",
            "SELECT * FROM (SELECT n, sum(n) OVER (ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING) FROM r) LIMIT 1",
            "SELECT src, sum(n) OVER (ROWS UNBOUNDED PRECEDING) FROM r, edge
             WHERE src = n LIMIT 4",
        ]
        .map(String::from),
    );
    for query in queries {
        let sql = format!("{endless}{query}");
        assert_eq!(rows(&mut e, &sql), sqlite3(&db.0, &sql), "{sql}");
    }
}

#[test]
fn a_window_needing_every_row_of_an_endless_cte_fails() {
    let db = Db::new(GRAPH);
    let mut e = RowEngine::open(&db.0).unwrap();
    // Each runs to the step limit, so a sample; `lookahead`'s own test has
    // the rest.
    for window in [
        "lag(n, -1) OVER ()",
        "sum(n) OVER ()",
        "row_number() OVER (ORDER BY n)",
        "row_number() OVER (), sum(n) OVER ()",
    ] {
        let sql = format!("{}SELECT n, {window} FROM r LIMIT 3", counting(None));
        let err = e.run_query(&sql).map(|r| r.rows.len()).expect_err(&sql);
        assert!(
            err.to_string().contains("maximum row count"),
            "{sql}: {err}"
        );
    }
}
