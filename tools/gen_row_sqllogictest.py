#!/usr/bin/env python3
# Copyright 2026 Schuberg Philis
# SPDX-License-Identifier: Apache-2.0
"""Writes tests/sqllogictest/row/*.test: the row engine's statement matrix
with sqlite3's answers, never typed by hand. `tests/sqllogictest/row.rs`
replays the files without sqlite3.

Usage: gen_row_sqllogictest.py [SQLITE3_BIN]
"""

import itertools
import os
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

SQLITE = sys.argv[1] if len(sys.argv) > 1 else "/opt/homebrew/opt/sqlite/bin/sqlite3"
OUT = os.path.join(os.path.dirname(__file__), "..", "tests", "sqllogictest", "row")

COLS = "id INTEGER PRIMARY KEY, nc TEXT COLLATE NOCASE, rt TEXT COLLATE RTRIM, s TEXT, i INTEGER, r REAL, n NUMERIC, x BLOB"
NAMES = ["nc", "rt", "s", "i", "r", "n", "x"]
T_ROWS = [
    "1,'a','a','a',1,1.0,1,'1'",
    "2,'B','B ','B',2,2.5,'2',2",
    "3,'c ','c','c ',3,3.0,3.0,x'33'",
    "4,NULL,NULL,NULL,NULL,NULL,NULL,NULL",
    "5,'1','1.0',' 2','1','1','abc',1.0",
    "6,'','  ','',0,-1.5,0,''",
    "7,'A','a ','A',-1,2.0,'1.0','a'",
]
U_ROWS = [
    "1,'A','A','A',1,1.0,1,1",
    "2,'b','b','b',2,2.0,'2','2'",
    "3,'C','C ','C',5,5.0,'5','5'",
    "4,'a ','a','a ','2',2.5,2.5,'a'",
    "5,NULL,NULL,NULL,7,NULL,NULL,x'31'",
]


def schema(indexed):
    out = [f"CREATE TABLE t({COLS})", f"CREATE TABLE u({COLS})", "CREATE TABLE e(a, b)"]
    out += [f"INSERT INTO t VALUES ({r})" for r in T_ROWS]
    out += [f"INSERT INTO u VALUES ({r})" for r in U_ROWS]
    if indexed:
        out += [f"CREATE INDEX {t}_{c} ON {t}({c})" for t in "tu" for c in NAMES]
    return out


def select_only(queries, indexed=False):
    return (schema(indexed), queries)


# ----- expression families -----

def comparisons():
    ops = ["=", "<>", "<", "<=", ">", ">=", "IS", "IS NOT"]
    q = []
    for a, b in itertools.product(NAMES, NAMES):
        cols = ", ".join(f"t.{a} {op} u.{b}" for op in ops)
        q.append(f"SELECT t.id, u.id, {cols} FROM t, u")
        q.append(f"SELECT t.id, u.id FROM t JOIN u ON t.{a} = u.{b}")
        q.append(f"SELECT t.id, u.id FROM t JOIN u ON t.{a} < u.{b}")
    for a in NAMES:
        for lit in ["1", "'1'", "'a'", "'A '", "1.0", "x'31'", "NULL", "''", "2.5", "'abc'"]:
            for op in ["=", "<", ">=", "<>", "IS"]:
                q.append(f"SELECT id FROM t WHERE {a} {op} {lit}")
                q.append(f"SELECT id FROM t WHERE {lit} {op} {a}")
        for c in ["BINARY", "NOCASE", "RTRIM"]:
            q.append(f"SELECT id FROM t WHERE {a} COLLATE {c} = 'a'")
            q.append(f"SELECT id FROM t WHERE {a} = 'A' COLLATE {c}")
            q.append(f"SELECT id, {a} FROM t ORDER BY {a} COLLATE {c}, id")
    return q


def operators():
    q = []
    for op in ["+", "-", "*", "/", "%", "||", "&", "|", "<<", ">>", "AND", "OR"]:
        for a, b in [("i", "r"), ("s", "i"), ("x", "n"), ("nc", "rt"), ("r", "x")]:
            q.append(f"SELECT t.id, u.id, t.{a} {op} u.{b}, typeof(t.{a} {op} u.{b}) FROM t, u")
    for a in NAMES:
        q.append(f"SELECT id, -{a}, +{a}, ~{a}, NOT {a}, typeof(-{a}), {a} ISNULL, {a} NOTNULL, {a} IS NOT NULL FROM t")
        for ty in ["INTEGER", "TEXT", "REAL", "BLOB", "NUMERIC", "VARCHAR(2)"]:
            q.append(f"SELECT id, CAST({a} AS {ty}), typeof(CAST({a} AS {ty})) FROM t")
            q.append(f"SELECT id FROM t WHERE CAST({a} AS {ty}) = {a}")
        q.append(f"SELECT id FROM t WHERE +{a} = 1")
        q.append(f"SELECT id FROM t WHERE {a} + 0 = 1")
    return q


def predicates():
    q = []
    for a in NAMES:
        for neg in ["", "NOT "]:
            for pat in ["'a%'", "'A'", "'_'", "'%1%'", "''"]:
                q.append(f"SELECT id FROM t WHERE {a} {neg}LIKE {pat}")
                q.append(f"SELECT id FROM t WHERE {a} {neg}GLOB {pat.replace('%', '*').replace('_', '?')}")
            q.append(f"SELECT id FROM t WHERE {a} {neg}LIKE 'a!%' ESCAPE '!'")
            for lo, hi in [("1", "2"), ("'a'", "'c'"), ("'A'", "'B'"), ("NULL", "5"), ("u.s", "u.nc")]:
                q.append(f"SELECT t.id, u.id FROM t, u WHERE t.{a} {neg}BETWEEN {lo} AND {hi}")
            for lst in ["1, 2", "'a', 'b'", "'A '", "1.0, '2'", "NULL", "1, NULL", "", "x'31', ''"]:
                q.append(f"SELECT id, {a} {neg}IN ({lst}) FROM t")
                q.append(f"SELECT id FROM t WHERE {a} {neg}IN ({lst})")
        q.append(f"SELECT id, CASE {a} WHEN 1 THEN 'one' WHEN 'a' THEN 'ay' WHEN NULL THEN 'n' ELSE 'other' END FROM t")
        q.append(f"SELECT id, CASE WHEN {a} THEN 1 ELSE 0 END FROM t")
        q.append(f"SELECT id, coalesce({a}, 'z'), ifnull({a}, 0), nullif({a}, 'a'), nullif({a}, 1), iif({a} > 1, 'y', 'n') FROM t")
        q.append(f"SELECT id, {a} IS DISTINCT FROM 1, {a} IS NOT DISTINCT FROM 'a' FROM t")
    return q


def functions():
    q = []
    for a in NAMES:
        q.append(f"SELECT id, typeof({a}), length({a}), upper({a}), lower({a}), quote({a}), hex({a}), unicode({a}) FROM t")
        q.append(f"SELECT id, abs({a}), round({a}), round({a}, 1), sign({a}) FROM t")
        q.append(f"SELECT id, trim({a}), ltrim({a}), rtrim({a}), substr({a}, 1, 1), substr({a}, -1), instr({a}, 'a'), replace({a}, 'a', 'z') FROM t")
        q.append(f"SELECT id, min({a}, 'a'), max({a}, 'a'), min({a}, 1), max({a}, 1), printf('%s|%d', {a}, {a}), concat({a}, 'x'), concat_ws('-', {a}, 'x'), octet_length({a}), unhex({a}), zeroblob(1) FROM t")
    return q


# ----- query clause families -----

def clauses():
    q = []
    for a in NAMES:
        for d in ["", " ASC", " DESC", " NULLS LAST", " DESC NULLS FIRST"]:
            q.append(f"SELECT id, {a} FROM t ORDER BY {a}{d}, id")
        q.append(f"SELECT DISTINCT {a} FROM t")
        q.append(f"SELECT DISTINCT {a} FROM t ORDER BY 1")
        q.append(f"SELECT {a}, count(*), sum(id), min(id), max(id) FROM t GROUP BY {a}")
        q.append(f"SELECT {a}, count(*) FROM t GROUP BY 1 HAVING count(*) > 1")
        q.append(f"SELECT {a} AS k, count(*) FROM t GROUP BY k ORDER BY count(*) DESC, k")
        q.append(f"SELECT count({a}), count(DISTINCT {a}), sum({a}), total({a}), avg({a}), min({a}), max({a}), group_concat({a}), group_concat(DISTINCT {a}) FROM (SELECT * FROM t ORDER BY id) AS o")
        q.append(f"SELECT sum(DISTINCT {a}), avg(DISTINCT {a}), string_agg({a}, '+') FROM (SELECT * FROM t ORDER BY id) AS o")
        q.append(f"SELECT count(*) FILTER (WHERE {a} > 1), sum(id) FILTER (WHERE {a} IS NOT NULL) FROM t")
        q.append(f"SELECT {a}, min(id), max({a}) FROM t GROUP BY {a} HAVING {a} > 0")
        q.append(f"SELECT max({a}), id FROM t")
        q.append(f"SELECT min({a}), id FROM t")
        q.append(f"SELECT id FROM t ORDER BY {a}, id LIMIT 3")
        q.append(f"SELECT id FROM t ORDER BY {a}, id LIMIT 2 OFFSET 2")
        q.append(f"SELECT id FROM t ORDER BY {a}, id LIMIT -1 OFFSET 3")
        q.append(f"SELECT count(*) FROM t WHERE {a} = 'a'")
        q.append(f"SELECT count(*) FROM e GROUP BY a")
    q += [
        "SELECT count(*), sum(a), total(a), avg(a), min(a), max(a), group_concat(a) FROM e",
        "SELECT * FROM t", "SELECT t.*, u.id FROM t, u", "SELECT *, id FROM t ORDER BY 1 DESC",
        "SELECT id FROM t LIMIT 0", "SELECT id FROM t ORDER BY id LIMIT 2, 3",
        "SELECT id FROM t ORDER BY id LIMIT 1+1",
        "SELECT rowid, _rowid_, oid FROM t", "SELECT rowid FROM e", "SELECT 1", "SELECT 1 WHERE 0",
        "SELECT ALL s FROM t", "SELECT s AS id FROM t ORDER BY id", "SELECT i + 1 AS k FROM t WHERE k > 2",
        "SELECT i % 2 AS k, count(*) FROM t GROUP BY i % 2 ORDER BY 1",
        "SELECT id FROM t ORDER BY i % 2, -id", "SELECT i, s FROM t GROUP BY i, s ORDER BY s, i",
    ]
    return q


# Not in the matrix, because the row engine refuses them: CREATE TRIGGER
# (db-core#1076), SAVEPOINT / RELEASE / ROLLBACK TO, and more than one
# RIGHT or FULL JOIN in a FROM clause.
def joins():
    q = []
    kinds = ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"]
    for kind in kinds:
        for a in NAMES:
            q.append(f"SELECT t.id, u.id FROM t {kind} u ON t.{a} = u.{a}")
            q.append(f"SELECT t.id, u.id FROM t {kind} u USING ({a})")
            q.append(f"SELECT {a}, t.id, u.id FROM t {kind} u USING ({a})")
        q += [
            f"SELECT * FROM t {kind} u USING (i)",
            f"SELECT * FROM t {kind} u USING (s, i)",
            f"SELECT t.id, u.id FROM t {kind} u ON t.id = u.id AND u.i > 1",
            f"SELECT t.id, u.id FROM t {kind} u ON t.id = u.id WHERE u.i > 1",
            f"SELECT t.id, u.id FROM t {kind} u ON t.id = u.id WHERE u.id IS NULL",
            f"SELECT count(*), count(t.id), count(u.id) FROM t {kind} u ON t.nc = u.nc",
            f"SELECT u.i, count(*) FROM t {kind} u ON t.i = u.i GROUP BY u.i",
            f"SELECT t.id, u.id FROM t {kind} u ON t.i = u.i ORDER BY u.id, t.id LIMIT 4",
        ]
    q += [
        f"SELECT t.id, u.id, v.id FROM t {kind} u ON u.id = t.id {kind} u AS v ON v.i = u.i"
        for kind in ["JOIN", "LEFT JOIN"]
    ]
    q += [
        "SELECT t.id, u.id FROM t CROSS JOIN u", "SELECT * FROM t NATURAL JOIN u",
        "SELECT * FROM t NATURAL LEFT JOIN u", "SELECT a.id, b.id FROM t a, t b WHERE a.i < b.i",
        "SELECT t.id FROM t LEFT JOIN e ON e.a = t.i",
    ]
    return q


def compounds():
    q = []
    for op in ["UNION", "UNION ALL", "INTERSECT", "EXCEPT"]:
        for a, b in itertools.product(NAMES, NAMES):
            q.append(f"SELECT {a} FROM t {op} SELECT {b} FROM u")
        for a in NAMES:
            q.append(f"SELECT {a} FROM t {op} SELECT {a} FROM u ORDER BY 1 DESC LIMIT 3 OFFSET 1")
            q.append(f"SELECT {a}, id FROM t {op} SELECT {a}, id FROM u ORDER BY 1, 2")
        q += [
            f"SELECT 1 {op} SELECT 1.0", f"SELECT '1' {op} SELECT 1", f"SELECT NULL {op} SELECT NULL",
            f"SELECT 'a' COLLATE NOCASE {op} SELECT 'A'",
            f"SELECT i FROM t {op} SELECT i FROM u {op} SELECT 9",
            f"VALUES (1), (2) {op} VALUES (2), (3)",
        ]
    q += ["VALUES (1, 'a'), (2, NULL)", "SELECT * FROM (VALUES (1, 2), (3, 4))"]
    return q


# ----- subquery families -----

def in_subqueries():
    q = []
    for a, b in itertools.product(NAMES, NAMES):
        q.append(f"SELECT id, {a} IN (SELECT {b} FROM u), {a} NOT IN (SELECT {b} FROM u) FROM t")
        q.append(f"SELECT id FROM t WHERE {a} IN (SELECT {b} FROM u)")
        q.append(f"SELECT id FROM t WHERE {a} IN (SELECT {b} FROM u WHERE u.id <> t.id)")
    for a in NAMES:
        for op in ["UNION", "UNION ALL", "INTERSECT", "EXCEPT"]:
            q.append(f"SELECT id FROM t WHERE {a} IN (SELECT {a} FROM u {op} SELECT {a} FROM t WHERE id < 3)")
        q += [
            f"SELECT id FROM t WHERE {a} IN (SELECT max({a}) FROM u)",
            f"SELECT id FROM t WHERE {a} IN (SELECT {a} FROM u GROUP BY {a})",
            f"SELECT id FROM t WHERE {a} IN (SELECT DISTINCT {a} FROM u ORDER BY 1 LIMIT 2)",
            f"SELECT id FROM t WHERE ({a}, id) IN (SELECT {a}, id FROM u)",
            f"SELECT id FROM t WHERE {a} IN (SELECT u.{a} FROM u JOIN u v ON u.id = v.id)",
            f"SELECT id FROM t WHERE {a} IN (SELECT {a})",
            f"SELECT id FROM t WHERE {a} IN (SELECT 'a')",
            f"SELECT id FROM t WHERE {a} IN (VALUES ('a'), (1))",
            f"SELECT id FROM t WHERE {a} IN (SELECT * FROM (SELECT {a} FROM u))",
            f"SELECT id FROM t WHERE {a} IN (WITH c AS (SELECT {a} FROM u) SELECT * FROM c)",
            f"SELECT id FROM t WHERE {a} IN (SELECT {a} FROM e AS z, u)",
        ]
    q += [
        "SELECT id FROM t WHERE i IN (SELECT a FROM e)",
        "SELECT id FROM t WHERE i NOT IN (SELECT a FROM e)",
        "SELECT id FROM t WHERE 1 IN (SELECT i FROM u)",
        "SELECT 1 IN (SELECT i FROM u)",
    ]
    return q


def exists_and_scalar():
    q = []
    for a in NAMES:
        corr = f"SELECT u.{a} FROM u WHERE u.{a} = t.{a}"
        q += [
            f"SELECT id FROM t WHERE EXISTS ({corr})",
            f"SELECT id FROM t WHERE NOT EXISTS ({corr})",
            f"SELECT id, EXISTS ({corr}) FROM t",
            f"SELECT id, ({corr} ORDER BY u.id) FROM t",
            f"SELECT id, (SELECT count(*) FROM u WHERE u.{a} < t.{a}) FROM t",
            f"SELECT id, (SELECT max({a}) FROM u WHERE u.id <= t.id) FROM t",
            f"SELECT id FROM t WHERE {a} = (SELECT {a} FROM u WHERE id = 1)",
            f"SELECT id FROM t WHERE {a} < (SELECT max({a}) FROM u)",
            f"SELECT id FROM t WHERE (SELECT {a} FROM u WHERE id = 1) = {a}",
            f"SELECT id, (SELECT {a} FROM u WHERE 0) FROM t",
            f"SELECT id FROM t ORDER BY (SELECT count(*) FROM u WHERE u.{a} = t.{a}), id",
            f"SELECT count(*), (SELECT {a} FROM u WHERE id = 1) FROM t",
            f"SELECT {a}, count(*) FROM t GROUP BY {a} HAVING count(*) > (SELECT count(*) FROM u WHERE u.{a} = t.{a})",
            f"SELECT t.id FROM t JOIN u ON u.id = t.id AND EXISTS (SELECT 1 FROM u v WHERE v.{a} = t.{a})",
            f"SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE EXISTS (SELECT 1 FROM t v WHERE v.{a} = u.{a} AND v.id = t.id))",
            f"SELECT id, (SELECT (SELECT t.{a})) FROM t",
            f"SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.{a} = t.{a} UNION SELECT 1 FROM u WHERE EXISTS (SELECT 1 WHERE u.{a} = t.{a}))",
            f"SELECT id, (SELECT t.{a} FROM u LIMIT 1) FROM t",
            f"SELECT (SELECT {a} FROM t WHERE id = 1)",
            f"SELECT (SELECT count(*) FROM u), EXISTS (SELECT {a} FROM u)",
        ]
    return q


def derived_tables():
    """FROM subqueries, CTEs and views keep their columns' type and collation."""
    q = []
    for a in NAMES:
        for src in [
            f"(SELECT id, {a} AS k FROM u)",
            f"(SELECT id, {a} AS k FROM u ORDER BY id LIMIT 9)",
            f"(SELECT DISTINCT id, {a} AS k FROM u)",
            f"(SELECT id, {a} AS k FROM u UNION ALL SELECT id, {a} FROM u)",
            f"(SELECT id, +{a} AS k FROM u)",
            f"(SELECT id, CAST({a} AS TEXT) AS k FROM u)",
            f"(SELECT id, {a} COLLATE NOCASE AS k FROM u)",
        ]:
            q += [
                f"SELECT id FROM {src} AS d WHERE k = 'a'",
                f"SELECT id FROM {src} AS d WHERE k = 1",
                f"SELECT t.id, d.id FROM t JOIN {src} AS d ON d.k = t.{a}",
                f"SELECT k FROM {src} AS d ORDER BY k, id",
                f"SELECT k, count(*) FROM {src} AS d GROUP BY k",
                f"SELECT id FROM t WHERE {a} IN (SELECT k FROM {src} AS d)",
            ]
        q += [
            f"WITH c AS (SELECT id, {a} AS k FROM u) SELECT id FROM c WHERE k = 'a'",
            f"WITH c(id, k) AS (SELECT id, {a} FROM u) SELECT t.id, c.id FROM t JOIN c ON t.{a} = c.k",
            f"WITH c AS (SELECT {a} AS k FROM u) SELECT k FROM c UNION SELECT k FROM c",
            f"SELECT DISTINCT k FROM (SELECT {a} AS k FROM t UNION ALL SELECT {a} FROM u)",
        ]
    return q


def views():
    setup = schema(False)
    q = []
    for a in NAMES:
        setup.append(f"CREATE VIEW v_{a} AS SELECT id, {a} AS k FROM u")
        q += [
            f"SELECT id FROM v_{a} WHERE k = 'a'",
            f"SELECT id FROM v_{a} WHERE k = 1",
            f"SELECT t.id, v_{a}.id FROM t JOIN v_{a} ON v_{a}.k = t.{a}",
            f"SELECT k FROM v_{a} ORDER BY k, id",
            f"SELECT id FROM t WHERE {a} IN (SELECT k FROM v_{a})",
        ]
    return (setup, q)


def windows():
    q = []
    for a in NAMES:
        w = f"OVER (ORDER BY {a}, id)"
        q.append(f"SELECT id, row_number() {w}, rank() OVER (ORDER BY {a}), dense_rank() OVER (ORDER BY {a}), count(*) OVER (ORDER BY {a}) FROM t ORDER BY id")
        q.append(f"SELECT id, count(*) OVER (PARTITION BY {a}), sum(id) OVER (PARTITION BY {a} ORDER BY id) FROM t ORDER BY id")
        q.append(f"SELECT id, percent_rank() {w}, cume_dist() {w}, ntile(3) {w} FROM t ORDER BY id")
        q.append(f"SELECT id, lag({a}) {w}, lead({a}, 2, 'z') {w}, first_value({a}) {w}, last_value({a}) {w}, nth_value({a}, 2) {w} FROM t ORDER BY id")
        for frame in ["ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING", "ROWS UNBOUNDED PRECEDING", "RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING", "GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW"]:
            q.append(f"SELECT id, sum(id) OVER (ORDER BY {a} {frame}), max({a}) OVER (ORDER BY {a} {frame}) FROM t ORDER BY id")
        q.append(f"SELECT id, sum(id) OVER w, min({a}) OVER w FROM t WINDOW w AS (ORDER BY id) ORDER BY id")
        # Which of two equal values a frame's min/max returns.
        both = f"max({a}) OVER {{0}}, min({a}) OVER {{0}}"
        for over in ["()", "(ORDER BY id)", "(ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)", "(ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)", "(ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING)"]:
            q.append(f"SELECT id, {both.format(over)} FROM t ORDER BY id")
        # Frames in each unit, bound and exclusion.
        for order in ["i", "i DESC", "r", "r DESC NULLS FIRST", "i NULLS LAST"]:
            for frame in ["RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING", "RANGE BETWEEN 2 FOLLOWING AND 3 FOLLOWING", "RANGE 1.5 PRECEDING", "ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING", "ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING", "GROUPS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING"]:
                if frame.startswith("ROWS") or frame.startswith("GROUPS"):
                    spec = f"ORDER BY {order}, id {frame}"
                else:
                    spec = f"ORDER BY {order} {frame}"
                q.append(f"SELECT id, sum(id) OVER ({spec}), count({a}) OVER ({spec}), first_value(id) OVER ({spec}), last_value(id) OVER ({spec}), nth_value(id, 2) OVER ({spec}) FROM t ORDER BY id")
        for exclude in ["NO OTHERS", "CURRENT ROW", "GROUP", "TIES"]:
            for frame in ["ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING", "RANGE UNBOUNDED PRECEDING", "GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING"]:
                spec = f"ORDER BY {a} {frame} EXCLUDE {exclude}"
                q.append(f"SELECT id, sum(id) OVER ({spec}), count(*) OVER ({spec}), max({a}) OVER ({spec}), min({a}) OVER ({spec}), first_value(id) OVER ({spec}), last_value(id) OVER ({spec}) FROM t ORDER BY id")
        q.append(f"SELECT id, count(*) FILTER (WHERE id > 2) OVER (ORDER BY id), sum(id) FILTER (WHERE {a} IS NOT NULL) OVER (PARTITION BY {a}) FROM t ORDER BY id")
        q.append(f"SELECT id, avg(i) OVER (ORDER BY id), total({a}) OVER (ORDER BY id), group_concat({a}) OVER (ORDER BY id), group_concat({a}, '|') OVER (ORDER BY id ROWS 2 PRECEDING) FROM t ORDER BY id")
        q.append(f"SELECT {a}, count(*), sum(count(*)) OVER (ORDER BY {a}), rank() OVER (ORDER BY count(*) DESC) FROM t GROUP BY {a} ORDER BY 1, 2")
        q.append(f"SELECT t.id, u.id, row_number() OVER (PARTITION BY t.id ORDER BY u.id) FROM t JOIN u ON u.{a} = t.{a} ORDER BY 1, 2")
        q.append(f"SELECT t.id, count(u.id) OVER (PARTITION BY t.{a}) FROM t LEFT JOIN u ON u.{a} = t.{a} ORDER BY 1, 2")
        q.append(f"SELECT DISTINCT count(*) OVER (PARTITION BY {a}) FROM t ORDER BY 1")
        q.append(f"SELECT id, row_number() OVER (ORDER BY {a}, id) AS rn FROM t WHERE id > 1 ORDER BY rn DESC LIMIT 3 OFFSET 1")
        q.append(f"SELECT id FROM (SELECT id, row_number() OVER (ORDER BY {a}, id) AS rn FROM t) WHERE rn <= 3 ORDER BY id")
        q.append(f"SELECT * , row_number() OVER (ORDER BY {a}, id) + 100 FROM t ORDER BY id")
        q.append(f"SELECT id, sum(id) OVER (ORDER BY id) * 2 + max(i) OVER () FROM t ORDER BY row_number() OVER (ORDER BY {a}, id)")
        q.append(f"SELECT id, sum(id) OVER (w ORDER BY id), count(*) OVER w2 FROM t WINDOW w AS (PARTITION BY {a}), w2 AS (ORDER BY {a}) ORDER BY id")
        # Without an outer ORDER BY the rows come out in window order.
        q.append(f"SELECT id, row_number() OVER (ORDER BY {a}, id DESC) FROM t")
    q.append("SELECT id, lag(id, 0) OVER w, lag(id, -1) OVER w, lead(id, NULL) OVER w, ntile(100) OVER w, nth_value(id, 100) OVER w FROM t WINDOW w AS (ORDER BY id) ORDER BY id")
    q.append("SELECT id, lag(id, id) OVER w, lead(id, 1, id * 10) OVER w FROM t WINDOW w AS (ORDER BY id) ORDER BY id")
    q.append("SELECT count(*) OVER (), sum(id) OVER () FROM t WHERE id > 100")
    q.append("SELECT sum(id), count(*) OVER () FROM t")
    q.append("SELECT row_number() OVER ()")
    for frame in ["ROWS 1+1 PRECEDING", "ROWS BETWEEN 2-1 PRECEDING AND 1*1 FOLLOWING", "RANGE '1' PRECEDING", "ROWS (1) PRECEDING"]:
        q.append(f"SELECT id, sum(id) OVER (ORDER BY id {frame}) FROM t ORDER BY id")
    q.append("SELECT ntile('2') OVER (), ntile(1.5) OVER ()")
    q.append("SELECT nth_value(id, 2.0) OVER (ORDER BY id) FROM t ORDER BY id")
    q.append("SELECT count(*) OVER (), max('a') OVER (ORDER BY 1)")
    for a in NAMES:
        q.append(f"SELECT id, sum(id) OVER (w ORDER BY id), count(*) OVER (w2) FROM t WINDOW w0 AS (PARTITION BY {a}), w AS (w0), w2 AS (w0 ORDER BY id DESC) ORDER BY id")
        q.append(f"SELECT id, row_number() OVER (ORDER BY {a}, id) FROM t UNION ALL SELECT id, rank() OVER (ORDER BY {a}) FROM u ORDER BY 1, 2")
        q.append(f"WITH c AS (SELECT id, row_number() OVER (ORDER BY {a}, id) AS rn FROM t) SELECT c.id, c.rn, d.rn FROM c JOIN c AS d ON d.id = c.id ORDER BY 1")
        q.append(f"SELECT id, (SELECT count(*) OVER () FROM u WHERE u.{a} = t.{a} LIMIT 1) FROM t ORDER BY id")
        q.append(f"SELECT id FROM t WHERE id IN (SELECT row_number() OVER (ORDER BY {a}) FROM u) ORDER BY id")
        q.append(f"INSERT INTO e SELECT id, row_number() OVER (ORDER BY {a}, id) FROM t")
        q.append("SELECT * FROM e ORDER BY a, b")
        q.append("DELETE FROM e")
    return q


# ----- write families: each file replays in order -----

def writes(indexed):
    dump = "SELECT id, quote(nc), quote(rt), quote(s), quote(i), quote(r), quote(n), quote(x) FROM t ORDER BY id"
    q = []

    def step(sql):
        q.append(sql)
        q.append(dump)

    for a in NAMES:
        step(f"UPDATE t SET i = id WHERE {a} IN (SELECT {a} FROM u)")
        step(f"UPDATE t SET s = 'e' WHERE EXISTS (SELECT 1 FROM u WHERE u.{a} = t.{a})")
        step(f"UPDATE t SET n = (SELECT max({a}) FROM u WHERE u.id <= t.id) WHERE id < 4")
        step(f"DELETE FROM t WHERE {a} = 'a'")
        step(f"INSERT INTO t({a}) SELECT {a} FROM u ORDER BY id")
        step(f"DELETE FROM t WHERE id > 7 AND {a} NOT IN (SELECT {a} FROM u WHERE {a} IS NOT NULL)")
    for v in ["'1'", "'1.0'", "1.0", "1.5", "'abc'", "x'31'", "' 3 '", "'1e2'", "9223372036854775807", "NULL", "''"]:
        step(f"INSERT INTO t(nc, rt, s, i, r, n, x) VALUES ({v}, {v}, {v}, {v}, {v}, {v}, {v})")
    step("UPDATE t SET (i, s) = (r, i) WHERE id < 5")
    step("UPDATE t SET i = i + 1, r = i WHERE i IS NOT NULL")
    step("UPDATE t SET s = u.s FROM u WHERE u.id = t.id")
    step("UPDATE t SET id = id + 100 WHERE id > 8")
    step("INSERT OR IGNORE INTO t(id, s) VALUES (1, 'ig'), (200, 'new')")
    step("INSERT OR REPLACE INTO t(id, s) VALUES (2, 'rep')")
    step("REPLACE INTO t(id, s) VALUES (3, 'rep2')")
    step("INSERT INTO t(id, s) VALUES (1, 'x') ON CONFLICT DO NOTHING")
    step("INSERT INTO t(id, s) VALUES (1, 'x') ON CONFLICT(id) DO UPDATE SET s = excluded.s || t.s")
    step("INSERT INTO t(id, s) VALUES (1, 'x'), (201, 'y')")
    step("INSERT INTO t DEFAULT VALUES")
    q.append("INSERT INTO t(s) VALUES ('ret') RETURNING id, s")
    q.append("UPDATE t SET i = 5 WHERE id = 1 RETURNING *")
    q.append("DELETE FROM t WHERE id = 1 RETURNING id, i")
    step("DELETE FROM t WHERE i IN (1, 2, 5) OR s IN (SELECT s FROM u)")
    step("DELETE FROM t")
    return (schema(indexed), q)


def constraints():
    setup = [
        "CREATE TABLE c(id INTEGER PRIMARY KEY, a TEXT COLLATE NOCASE UNIQUE, b INTEGER NOT NULL DEFAULT 7, d CHECK (d > 0), UNIQUE (b, d))",
        "CREATE TABLE p(k TEXT PRIMARY KEY, v)",
    ]
    q = []
    for sql in [
        "INSERT INTO c(a, d) VALUES ('x', 1)", "INSERT INTO c(a, d) VALUES ('X', 2)",
        "INSERT INTO c(a, b, d) VALUES ('y', NULL, 2)", "INSERT INTO c(a, d) VALUES ('z', 0)",
        "INSERT INTO c(a, d) VALUES ('z', NULL)", "INSERT INTO c(a, d) VALUES ('w', 1)",
        "INSERT OR IGNORE INTO c(a, d) VALUES ('x', 5), ('v', 5)", "INSERT OR REPLACE INTO c(a, b, d) VALUES ('X', 9, 9)",
        "INSERT INTO c(a, d) VALUES ('m', 3), ('m', 4)", "UPDATE c SET a = 'v' WHERE a = 'z'",
        "UPDATE OR IGNORE c SET a = 'v'", "UPDATE c SET b = b + 1", "INSERT INTO p VALUES ('k', 1)",
        "INSERT INTO p VALUES ('K', 2)", "INSERT INTO p VALUES ('k', 3)", "DELETE FROM c WHERE d > 1",
    ]:
        q += [sql, "SELECT * FROM c ORDER BY id", "SELECT * FROM p ORDER BY k"]
    return (setup, q)


def transactions():
    q = []
    for sql in [
        "BEGIN", "INSERT INTO e VALUES (1, 2)", "ROLLBACK", "BEGIN", "INSERT INTO e VALUES (3, 4)",
        "INSERT INTO e VALUES (5, 6)", "COMMIT", "COMMIT", "ROLLBACK",
    ]:
        q += [sql, "SELECT * FROM e"]
    return (schema(False), q)


FILES = {
    "comparisons": select_only(comparisons()),
    "comparisons_indexed": select_only(comparisons(), True),
    "operators": select_only(operators()),
    "predicates": select_only(predicates()),
    "predicates_indexed": select_only(predicates(), True),
    "functions": select_only(functions()),
    "clauses": select_only(clauses()),
    "clauses_indexed": select_only(clauses(), True),
    "joins": select_only(joins()),
    "joins_indexed": select_only(joins(), True),
    "compounds": select_only(compounds()),
    "in_subqueries": select_only(in_subqueries()),
    "in_subqueries_indexed": select_only(in_subqueries(), True),
    "exists_and_scalar": select_only(exists_and_scalar()),
    "exists_and_scalar_indexed": select_only(exists_and_scalar(), True),
    "derived_tables": select_only(derived_tables()),
    "views": views(),
    "windows": select_only(windows()),
    "writes": writes(False),
    "writes_indexed": writes(True),
    "constraints": constraints(),
    "transactions": transactions(),
}


def sqlite(db, sql):
    p = subprocess.run([SQLITE, "-batch", "-cmd", ".mode quote", db, sql], capture_output=True)
    if p.returncode:
        return None
    return p.stdout.decode("utf-8", "replace").splitlines()


def is_read(sql):
    return sql.split()[0] in ("SELECT", "WITH", "VALUES")


def generate(item):
    name, (setup, statements) = item
    with tempfile.TemporaryDirectory() as tmp:
        db = os.path.join(tmp, "o.db")
        records = []
        for sql in setup:
            if sqlite(db, sql) is None:
                raise SystemExit(f"{name}: setup failed: {sql}")
            records.append(f"statement ok\n{sql}")
        # A transaction needs one connection: replay the history each time.
        history = []
        for sql in dict.fromkeys(statements) if all(map(is_read, statements)) else statements:
            if name == "transactions":
                rows = transaction_step(tmp, setup, history, sql)
                history.append(sql)
            else:
                rows = sqlite(db, sql)
            if rows is None:
                records.append(f"statement error\n{sql}")
            elif is_read(sql) or " RETURNING " in sql:
                # Without a total ORDER BY the row order is the plan's choice.
                sort = "nosort" if " ORDER BY " in sql.rsplit(")", 1)[-1] else "rowsort"
                if sort == "rowsort":
                    rows = sorted(rows)
                records.append("\n".join([f"query {sort}", sql, "----", *rows]))
            else:
                records.append(f"statement ok\n{sql}")
    header = f"# Generated by tools/gen_row_sqllogictest.py from sqlite3; do not edit.\n"
    with open(os.path.join(OUT, f"{name}.test"), "w") as f:
        f.write(header + "\n" + "\n\n".join(records) + "\n")
    return name, len(records)


def transaction_step(tmp, setup, history, sql):
    """Runs `history` then `sql` on one connection, returning `sql`'s output."""
    script = ".mode quote\n" + "".join(f"{s};\n" for s in setup + history)
    script += ".print --mark--\n" + sql + ";\n"
    db = os.path.join(tmp, f"tx{len(history)}.db")
    p = subprocess.run([SQLITE, "-batch", db], input=script.encode(), capture_output=True)
    out = p.stdout.decode()
    errors = p.stderr.decode()
    if f"line {len(setup + history) + 3}:" in errors:
        return None
    return out.split("--mark--\n", 1)[1].splitlines()


if __name__ == "__main__":
    os.makedirs(OUT, exist_ok=True)
    with ThreadPoolExecutor(os.cpu_count()) as pool:
        for name, count in pool.map(generate, FILES.items()):
            print(f"{name}: {count}")
