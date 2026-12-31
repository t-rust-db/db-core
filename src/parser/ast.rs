// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! sqlite-rs's own AST (`src/parser/ast.rs`), migrated in unchanged (see
//! `#23`, `ADR 0002` amendment) for the V2 SELECT-core slice plus the V3
//! DML/DDL slice, the V4 join slice, the V4 subquery-expression slice,
//! the V4 GROUP BY/HAVING slice, and the V6 non-recursive `WITH`/CTE
//! slice (`WithClause`/`CommonTableExpr`).
//!
//! **This is the crate's single AST** (`parser::ast`, moved out of
//! `parser::row` in #147), not `row`'s private one. ADR 0002: `row`
//! leads, and both `codegen::row` and `codegen::batch` consume
//! [`Select`] directly (#153 retired the retired `expr::Query` module, the narrow
//! subset type `codegen::batch` used to consume instead).
//!
//! `column`/`batch` enforce their executable subset by validating
//! (`parser::column::validate_select`) rather than by parsing less: a
//! `Select` outside that subset (`WITH`, compound `UNION`, a real
//! multi-way join, expression `LIMIT`, column aliases, ...) is rejected
//! with a `Span`-carrying `ParseError`, not silently misplanned.
//!
//! Scoped to `.openspec/grammar/sqlite.ebnf`'s `(* V2 *)`/`(* V3 *)`/
//! `(* V4 *)`-tagged rules: SELECT with an INNER/LEFT [OUTER]/CROSS join
//! chain (`FromClause`/`Join`/`JoinOp`/`JoinConstraint`), WHERE,
//! GROUP BY, HAVING, ORDER BY, LIMIT/OFFSET, the V2 expression
//! grammar, INSERT/UPDATE/DELETE, and CREATE/DROP TABLE/INDEX, plus the
//! V4 subquery-expression slice (including correlated
//! subqueries): scalar subqueries (`ExprKind::Subquery`), `IN (SELECT
//! ...)` (`ExprKind::InSubquery`), and `EXISTS (SELECT ...)`
//! (`ExprKind::Exists`) — correlation is resolved at codegen time in
//! sqlite-rs, not represented differently in the AST.
//! NATURAL/RIGHT/FULL joins, `USING`, comma-style joins, `ANY`/`ALL`/
//! `SOME` quantified comparisons, and multi-column `IN` do not exist here
//! at all. FOREIGN KEY/REFERENCES are parsed as declarations only: nothing
//! enforces them. Subqueries in FROM are `TableRefKind::Subquery`.
//!
//! Every node carries a [`Span`] and parenthesized expressions are
//! preserved explicitly via `ExprKind::Paren` rather than discarded, so
//! `SELECT (a + b) * c` round-trips its grouping.

use crate::parser::Span;
pub use crate::types::{FrameExclude, FrameUnit};

/// An `UPDATE table SET col = expr, ... [WHERE expr]` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    /// `OR REPLACE`/`OR IGNORE`/etc. conflict resolution, if given.
    pub or_action: Option<ConflictAction>,
    /// Name of the table being updated.
    pub table: String,
    /// The `SET` list — one entry per `col = expr` or expanded tuple
    /// assignment (see [`Assignment::columns`]).
    pub assignments: Vec<Assignment>,
    /// The `WHERE` clause, if given.
    pub where_clause: Option<Expr>,
    /// The `RETURNING` result columns; empty without the clause.
    pub returning: Vec<ResultColumn>,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// One `col = expr` (or expanded tuple-assignment) entry in an
/// [`Update`]'s `SET` list.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// One column for `col = expr`; the tuple form
    /// `(col1, col2) = (expr1, expr2)` is expanded into one [`Assignment`]
    /// per column, each carrying its paired expr from the RHS list.
    pub columns: Vec<String>,
    /// The RHS expression paired with `columns`.
    pub value: Expr,
}

/// A `SELECT` statement, including its `WITH` prefix and any `UNION`
/// compound arms.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// `WITH cte { , cte }` prefix (#375, non-recursive only —
    /// `WITH RECURSIVE` is out of scope here). #376's
    /// `codegen::expand_with_clause` rewrites this away before codegen
    /// proper runs: each CTE reference in `FROM`/`JOIN` becomes a
    /// `TableRefKind::Subquery`, materialized into an ephemeral table
    /// the same way #257's `FROM`-subqueries already are.
    pub with_clause: Option<WithClause>,
    /// `DISTINCT`/`ALL` qualifier on the result columns, if given.
    pub distinct: Option<Distinctness>,
    /// The result-column list (`SELECT a, b, ...`).
    pub columns: Vec<ResultColumn>,
    /// The `FROM` clause, if given.
    pub from: Option<FromClause>,
    /// The `WHERE` clause, if given.
    pub where_clause: Option<Expr>,
    /// The `GROUP BY` expression list.
    pub group_by: Vec<Expr>,
    /// The `HAVING` clause, if given.
    pub having: Option<Expr>,
    /// `UNION ALL` arms (#240) chained after this `Select`'s own
    /// core (`distinct`/`columns`/`from`/`where_clause`/`group_by`/
    /// `having`). `order_by`/`limit` below apply to the whole compound
    /// statement, not to any individual arm — matching SQLite's
    /// grammar, where only the outermost `select-stmt` carries a
    /// trailing ORDER BY/LIMIT.
    pub compound: Vec<CompoundSelect>,
    /// The `ORDER BY` term list, applying to the whole compound statement.
    pub order_by: Vec<OrderingTerm>,
    /// The `LIMIT [OFFSET]` clause, applying to the whole compound statement.
    pub limit: Option<Limit>,
    /// `SINCE`/`UNTIL` (ADR 0018 §Scope and retention): a stream-only
    /// boundary, parsed here so the stream engine enforces its subset by
    /// rejecting rather than by parsing less (ADR 0002). `row`/`batch`
    /// planners reject a `Select` carrying one.
    pub scope: Option<ScopeClause>,
    /// Set by CTE expansion on a recursive CTE (#1077); the parser
    /// never sets it.
    pub recursion: Option<Recursion>,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// The two places a recursive common table expression shows up once it
/// has been expanded into `FROM` subqueries (#1077).
#[derive(Debug, Clone, PartialEq)]
pub enum Recursion {
    /// The CTE's body: a compound whose first `setup` cores (the first
    /// `SELECT` counting as one) seed the queue, the rest recurse.
    Body {
        /// How many leading cores don't refer to the CTE itself.
        setup: usize,
    },
    /// Stands for the CTE's own name inside a recursive core: the one
    /// row taken from the queue.
    Queue,
}

/// A `SINCE <bound>` and/or `UNTIL <bound>` clause on a stream query
/// (ADR 0018 §Scope and retention).
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeClause {
    /// The `SINCE <bound>` boundary, if given.
    pub since: Option<ScopeBound>,
    /// The `UNTIL <bound>` boundary, if given.
    pub until: Option<ScopeBound>,
}

/// One `<amount> <unit>` boundary within a [`ScopeClause`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeBound {
    /// The numeric amount, e.g. `1` in `SINCE 1 HOUR`.
    pub amount: u64,
    /// The unit the amount is measured in.
    pub unit: ScopeUnit,
    /// The source span covering `<amount> <unit>`.
    pub span: Span,
}

/// The unit a [`ScopeBound`]'s amount is measured in — time, line count
/// or byte count (ADR 0018's `Scope::{Time,Lines,Bytes}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeUnit {
    /// Seconds.
    Seconds,
    /// Minutes.
    Minutes,
    /// Hours.
    Hours,
    /// Days.
    Days,
    /// A line count (`N LINES`).
    Lines,
    /// A byte count (`N MB`/`N KB`/`N GB`/`N BYTES`).
    Bytes,
}

/// Non-recursive `WITH` clause (#375): `WITH cte { , cte }`, prefixing a
/// `select-stmt`. `WITH RECURSIVE` is not represented here — a bare
/// `WITH` is parsed, `RECURSIVE` is optional, as in sqlite3.
#[derive(Debug, Clone, PartialEq)]
pub struct WithClause {
    /// Written `WITH RECURSIVE`. A CTE that refers to itself recurses
    /// with or without it, as in sqlite3.
    pub recursive: bool,
    /// The `cte { , cte }` definitions, in source order.
    pub ctes: Vec<CommonTableExpr>,
    /// The source span covering the whole clause.
    pub span: Span,
}

/// One `cte_name [(col, ...)] AS (select-stmt)` definition within a
/// `WithClause`.
#[derive(Debug, Clone, PartialEq)]
pub struct CommonTableExpr {
    /// The CTE's name, referenced from `FROM`/`JOIN` in the enclosing query.
    pub name: String,
    /// Optional explicit column-name list `(col, ...)`.
    pub columns: Option<Vec<String>>,
    /// The CTE's own `select-stmt`, boxed since `Select` recurses.
    pub query: Box<Select>,
    /// The source span covering the whole definition.
    pub span: Span,
}

/// One `UNION ALL SELECT ...` arm of a compound `SELECT` (#240). Same
/// shape as `Select`'s own core, minus `order_by`/`limit` (see
/// [`Select::compound`]).
#[derive(Debug, Clone, PartialEq)]
pub struct CompoundSelect {
    /// `UNION`/`UNION ALL` operator joining this arm to the previous one.
    pub op: CompoundOp,
    /// `DISTINCT`/`ALL` qualifier on this arm's result columns, if given.
    pub distinct: Option<Distinctness>,
    /// This arm's result-column list.
    pub columns: Vec<ResultColumn>,
    /// This arm's `FROM` clause, if given.
    pub from: Option<FromClause>,
    /// This arm's `WHERE` clause, if given.
    pub where_clause: Option<Expr>,
    /// This arm's `GROUP BY` expression list.
    pub group_by: Vec<Expr>,
    /// This arm's `HAVING` clause, if given.
    pub having: Option<Expr>,
    /// The source span covering this arm.
    pub span: Span,
}

/// `UnionAll` (#240) and plain `Union` (#377/#378, dedup via a shared
/// ephemeral index across every arm — see
/// [`crate::codegen::row::subquery::compound::compile_compound_select`],
/// db-core#175) are implemented; `INTERSECT`/`EXCEPT` remain unsupported
/// (deferred to V7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompoundOp {
    /// `UNION ALL` — keeps duplicate rows.
    UnionAll,
    /// `UNION` — dedups rows across every arm.
    Union,
    /// `INTERSECT` — the distinct rows on the left that the arm also has.
    Intersect,
    /// `EXCEPT` — the distinct rows on the left that the arm lacks.
    Except,
}

/// `EXPLAIN [QUERY PLAN] stmt` (#243, widened by #524). `EXPLAIN QUERY
/// PLAN` was pulled forward from its original V7 slot
/// (`.openspec/grammar/sqlite.ebnf`'s `explain-stmt`) because the
/// planner's join equality-index-selection work needs EQP output to be
/// observable now — that acceptance criterion ("EXPLAIN QUERY PLAN
/// shows index usage") is about the join planner, so `query_plan: true`
/// still only makes sense over a `Select` body; a caller compiling EQP
/// for a non-`Select` [`ExplainBody`] should treat it as unsupported.
/// Bare `EXPLAIN` (opcode dump) has no such restriction — [`explain`]
/// (`vm::row`) renders any compiled `Program` regardless of the
/// statement kind that produced it, so #524 widened the body to also
/// accept `UPDATE`/`DELETE` (diagnosing per-row index-maintenance cost
/// needed `EXPLAIN UPDATE ...` runnable from the CLI).
#[derive(Debug, Clone, PartialEq)]
pub struct Explain {
    /// `true` for `EXPLAIN QUERY PLAN`, `false` for bare `EXPLAIN`.
    pub query_plan: bool,
    /// The wrapped statement.
    pub body: ExplainBody,
}

/// The statement kind [`Explain`] wraps.
#[derive(Debug, Clone, PartialEq)]
pub enum ExplainBody {
    /// `EXPLAIN [QUERY PLAN] select-stmt`.
    Select(Box<Select>),
    /// `EXPLAIN update-stmt` (#524) — `EXPLAIN QUERY PLAN` over an
    /// `UPDATE` is not meaningful (no join-planner EQP for a write
    /// statement) and should be rejected by whichever caller handles
    /// `query_plan: true`.
    Update(Box<Update>),
    /// `EXPLAIN delete-stmt` (#524) — same `query_plan` caveat as
    /// [`ExplainBody::Update`].
    Delete(Box<Delete>),
}

/// `DISTINCT`/`ALL` qualifier on a `SELECT`'s result columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Distinctness {
    /// `DISTINCT`.
    Distinct,
    /// `ALL`.
    All,
}

/// One entry in a `SELECT` result-column list.
#[derive(Debug, Clone, PartialEq)]
pub enum ResultColumn {
    /// Bare `*`.
    Star,
    /// `table.*`.
    TableStar {
        /// The table whose columns are expanded.
        table: String,
    },
    /// A single expression, optionally `AS alias`d.
    Expr {
        /// The projected expression.
        expr: Expr,
        /// The `AS alias`, if given.
        alias: Option<String>,
    },
}

/// A `FROM`-clause table entry (#237): either a real catalog table by
/// name, or (#257) a parenthesized `select-stmt` materialized at codegen
/// time into an ephemeral table — `SELECT * FROM (SELECT ...) AS sub`.
#[derive(Debug, Clone, PartialEq)]
pub enum TableRefKind {
    /// A real catalog table, by name.
    Name(String),
    /// A parenthesized `select-stmt`, materialized at codegen time.
    Subquery(Box<Select>),
    /// `UNNEST(expr) [AS alias [(column)]]` (#802): a lateral expansion
    /// of a list expression over the preceding table's rows. Only the
    /// column dialect evaluates it.
    Unnest {
        /// The list expression to expand.
        expr: Box<Expr>,
        /// The optional column alias, from `AS alias(column)`.
        column: Option<String>,
    },
}

/// One `FROM`-clause table entry, along with its optional alias.
#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    /// The table itself: a catalog name or a materialized subquery.
    pub kind: TableRefKind,
    /// The `schema.` a table name is qualified with (#924), if given:
    /// which attached SQLite file of a cross-mode engine reads it.
    pub schema: Option<String>,
    /// The `AS alias`, if given.
    pub alias: Option<String>,
    /// The source span covering this entry.
    pub span: Span,
}

impl TableRef {
    /// The catalog name to resolve this table against, or `None` for a
    /// subquery (which has no catalog entry — codegen materializes it
    /// instead).
    pub fn name(&self) -> Option<&str> {
        match &self.kind {
            TableRefKind::Name(name) => Some(name),
            TableRefKind::Subquery(_) | TableRefKind::Unnest { .. } => None,
        }
    }
}

/// A `FROM` clause (#237): the first table plus zero or more joins,
/// evaluated left-to-right — `a JOIN b ON .. JOIN c ON ..` joins `b`
/// against `a`, then `c` against that result. Bare `Option<TableRef>`
/// (V2 scope) was replaced by this once a second table entered scope;
/// the single-table case is simply `joins: vec![]`.
#[derive(Debug, Clone, PartialEq)]
pub struct FromClause {
    /// The leftmost table.
    pub first: TableRef,
    /// Zero or more joins applied left-to-right against `first`.
    pub joins: Vec<Join>,
}

/// One `[NATURAL] <join_op> <table> [ON <expr> | USING (col, ...)]` step
/// of a [`FromClause`].
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    /// The join kind (`INNER`/`LEFT`/`CROSS`/`RIGHT`/`FULL`).
    pub op: JoinOp,
    /// The table being joined in.
    pub table: TableRef,
    /// `None` for [`JoinOp::Cross`] with no `ON`/`USING`, for
    /// `natural: true` joins (the matching columns are resolved from
    /// same-named columns in both tables — semantic resolution deferred
    /// to codegen), and for a bare `JOIN`/`INNER JOIN` with no `ON` —
    /// rejected by the parser, since this V4 slice requires an explicit
    /// condition for non-natural INNER/LEFT/RIGHT/FULL.
    pub constraint: Option<JoinConstraint>,
    /// `true` for `NATURAL [INNER|LEFT|RIGHT|FULL] JOIN` (#250).
    /// `NATURAL CROSS JOIN` is rejected by the parser (not legal SQLite
    /// grammar); comma-style joins (`FROM a, b`) are synthesized as
    /// `natural: false` `JoinOp::Cross` joins, per #250's design.
    pub natural: bool,
}

/// `INNER`/plain `JOIN`, `LEFT [OUTER] JOIN`, `CROSS JOIN` (#237), and
/// `RIGHT [OUTER] JOIN`/`FULL [OUTER] JOIN` (#250).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOp {
    /// `INNER JOIN`/plain `JOIN`.
    Inner,
    /// `LEFT [OUTER] JOIN`.
    Left,
    /// `CROSS JOIN`.
    Cross,
    /// `RIGHT [OUTER] JOIN`.
    Right,
    /// `FULL [OUTER] JOIN`.
    Full,
}

/// The join's matching condition: `ON <expr>` (#237) or
/// `USING (col, ...)` (#250, at least one column).
#[derive(Debug, Clone, PartialEq)]
pub enum JoinConstraint {
    /// `ON <expr>`.
    On(Expr),
    /// `USING (col, ...)` — at least one column.
    Using(Vec<String>),
}

/// One `ORDER BY` term.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderingTerm {
    /// The expression to order by.
    pub expr: Expr,
    /// `None` = no ASC/DESC given, `Some(true)` = DESC.
    pub desc: Option<bool>,
    /// `None` = no NULLS FIRST/LAST given, `Some(true)` = NULLS LAST.
    pub nulls_last: Option<bool>,
}

/// An inline window: `OVER (...)`, or what a `WINDOW` clause names.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowDef {
    /// `PARTITION BY expr, ...`.
    pub partition_by: Vec<Expr>,
    /// `ORDER BY term, ...`.
    pub order_by: Vec<OrderingTerm>,
    /// `ROWS`/`RANGE`/`GROUPS ...`; `None` is the default frame.
    pub frame: Option<WindowFrame>,
}

/// One end of a frame.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameBound {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `<expr> PRECEDING`.
    Preceding(Box<Expr>),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `<expr> FOLLOWING`.
    Following(Box<Expr>),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

/// `ROWS`/`RANGE`/`GROUPS` with its bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    /// What the offsets count.
    pub unit: FrameUnit,
    /// Where the frame starts.
    pub start: FrameBound,
    /// Where the frame ends.
    pub end: FrameBound,
    /// Which rows are left out, when `EXCLUDE` was written. Left out and
    /// `EXCLUDE NO OTHERS` differ in which of two equal values sqlite3's
    /// `min`/`max` returns.
    pub exclude: Option<FrameExclude>,
}

/// A `FunctionCall`'s `FILTER (WHERE ...)` and/or `OVER (...)` tail
/// (#67): either, neither, or both may be present -- `FILTER` modifies
/// the aggregate itself and is valid with or without `OVER`.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionTail {
    /// `FILTER (WHERE ...)`'s predicate, if given.
    pub filter: Option<Expr>,
    /// `OVER (...)`'s window spec, if given.
    pub over: Option<WindowDef>,
    /// `[<duration>]` (#308, ADR 0018 §Opcodes' `Window`/`RangeAgg`):
    /// a Loki-style range-vector selector immediately after a function
    /// call, e.g. `count_over_time(message)[5m]`. Stream-only, like
    /// [`Select::scope`] -- `codegen::stream` is the only planner that
    /// interprets it; `row`/`batch` reject a call carrying one.
    pub range: Option<ScopeBound>,
}

/// `LIMIT limit [OFFSET offset]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    /// The `LIMIT` count expression.
    pub limit: Expr,
    /// The `OFFSET` expression, if given.
    pub offset: Option<Expr>,
}

/// A single expression node, carrying its source [`Span`].
#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    /// The expression's kind and payload.
    pub kind: ExprKind,
    /// The source span covering this expression.
    pub span: Span,
}

/// Whether `a` and `b` are the same expression as written, ignoring spans
/// and redundant parentheses: `GROUP BY id / 2` names the select item
/// `id / 2` even though the two were parsed from different places (#869).
/// Function names compare case-insensitively, as SQL does. A kind not
/// listed here is compared with `==`, spans included, so it never matches
/// a copy from elsewhere -- a missed match, never a wrong one.
#[cfg(feature = "parser-column")]
pub(crate) fn same_expr(a: &Expr, b: &Expr) -> bool {
    let (a, b) = (strip_parens(a), strip_parens(b));
    let same = |x: &Expr, y: &Expr| same_expr(x, y);
    let same_opt = |x: &Option<Box<Expr>>, y: &Option<Box<Expr>>| match (x, y) {
        (Some(x), Some(y)) => same_expr(x, y),
        (None, None) => true,
        _ => false,
    };
    match (&a.kind, &b.kind) {
        (ExprKind::Literal(x), ExprKind::Literal(y)) => x == y,
        (ExprKind::Column { .. }, ExprKind::Column { .. }) => a.kind == b.kind,
        (
            ExprKind::FunctionCall {
                name: n1,
                distinct: d1,
                args: a1,
                tail: None,
            },
            ExprKind::FunctionCall {
                name: n2,
                distinct: d2,
                args: a2,
                tail: None,
            },
        ) => {
            n1.eq_ignore_ascii_case(n2)
                && d1 == d2
                && match (a1, a2) {
                    (FunctionArgs::Star, FunctionArgs::Star) => true,
                    (FunctionArgs::List(l1), FunctionArgs::List(l2)) => {
                        l1.len() == l2.len() && l1.iter().zip(l2).all(|(x, y)| same(x, y))
                    }
                    _ => false,
                }
        }
        (ExprKind::Unary { op: o1, expr: e1 }, ExprKind::Unary { op: o2, expr: e2 }) => {
            o1 == o2 && same(e1, e2)
        }
        (
            ExprKind::Binary {
                op: o1,
                lhs: l1,
                rhs: r1,
            },
            ExprKind::Binary {
                op: o2,
                lhs: l2,
                rhs: r2,
            },
        ) => o1 == o2 && same(l1, l2) && same(r1, r2),
        (
            ExprKind::Is {
                lhs: l1,
                rhs: r1,
                negated: n1,
            },
            ExprKind::Is {
                lhs: l2,
                rhs: r2,
                negated: n2,
            },
        ) => n1 == n2 && same(l1, l2) && same(r1, r2),
        (
            ExprKind::IsNull {
                expr: e1,
                negated: n1,
            },
            ExprKind::IsNull {
                expr: e2,
                negated: n2,
            },
        ) => n1 == n2 && same(e1, e2),
        (
            ExprKind::Like {
                expr: e1,
                pattern: p1,
                glob: g1,
                negated: n1,
                escape: x1,
            },
            ExprKind::Like {
                expr: e2,
                pattern: p2,
                glob: g2,
                negated: n2,
                escape: x2,
            },
        ) => g1 == g2 && n1 == n2 && same(e1, e2) && same(p1, p2) && same_opt(x1, x2),
        (
            ExprKind::Cast {
                expr: e1,
                type_name: t1,
            },
            ExprKind::Cast {
                expr: e2,
                type_name: t2,
            },
        ) => t1.eq_ignore_ascii_case(t2) && same(e1, e2),
        _ => a == b,
    }
}

/// `expr` without its outer parentheses: `((a))` is `a`.
#[cfg(feature = "parser-column")]
fn strip_parens(mut expr: &Expr) -> &Expr {
    while let ExprKind::Paren(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

/// The kind of expression an [`Expr`] holds.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    /// A literal value.
    Literal(Literal),
    /// A bind parameter (`?`, `?NNN`, `:name`, `@name`, `$name`).
    Param(ParamKind),
    /// A column reference, optionally table- and/or catalog-qualified.
    Column {
        /// Optional `table.` qualifier.
        table: Option<String>,
        /// Optional `catalog.` qualifier.
        catalog: Option<String>,
        /// The column name.
        name: String,
    },
    /// A function call, e.g. `f(a, b)`, `f(DISTINCT a)`, `f(*)`, or a
    /// window function `f(a) OVER (PARTITION BY ... ORDER BY ...)`.
    FunctionCall {
        /// The function name.
        name: String,
        /// `true` for `f(DISTINCT ...)`.
        distinct: bool,
        /// The argument list.
        args: FunctionArgs,
        /// `Some` for `FILTER (WHERE ...)` and/or `OVER (...)` -- one
        /// `Option<Box<_>>` for both rather than two, so the plain-call
        /// case (no `FILTER`/`OVER` at all, e.g. `abs(x)`) stays a single
        /// `None` pointer's worth of size: expression parsing recurses
        /// one frame per nesting level, and `MAX_EXPR_DEPTH` (200) has to
        /// be reachable within a debug build's default thread stack
        /// (t-rust-db/sqlite-rs#17 hit the overflow through its corpus
        /// depth-guard test; adding a second independent `Option<Box<_>>`
        /// field here reproduced it -- see
        /// `deeply_nested_expressions_hit_the_depth_guard_instead_of_
        /// the_stack`).
        tail: Option<Box<FunctionTail>>,
    },
    /// A unary operator applied to an expression, e.g. `-x`, `NOT x`.
    Unary {
        /// The unary operator.
        op: UnaryOp,
        /// The operand.
        expr: Box<Expr>,
    },
    /// A binary operator applied to two expressions, e.g. `a + b`.
    Binary {
        /// The binary operator.
        op: BinaryOp,
        /// The left-hand operand.
        lhs: Box<Expr>,
        /// The right-hand operand.
        rhs: Box<Expr>,
    },
    /// `lhs IS [NOT] rhs`.
    Is {
        /// The left-hand operand.
        lhs: Box<Expr>,
        /// The right-hand operand.
        rhs: Box<Expr>,
        /// `true` for `IS NOT`.
        negated: bool,
    },
    /// `expr IS [NOT] NULL`.
    IsNull {
        /// The tested expression.
        expr: Box<Expr>,
        /// `true` for `IS NOT NULL`.
        negated: bool,
    },
    /// `expr [NOT] BETWEEN lo AND hi`.
    Between {
        /// The tested expression.
        expr: Box<Expr>,
        /// The lower bound.
        lo: Box<Expr>,
        /// The upper bound.
        hi: Box<Expr>,
        /// `true` for `NOT BETWEEN`.
        negated: bool,
    },
    /// `expr [NOT] IN (list, ...)` — the literal-list form.
    In {
        /// The tested expression.
        expr: Box<Expr>,
        /// The literal list to test membership against.
        list: Vec<Expr>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// `expr [NOT] LIKE/GLOB pattern [ESCAPE escape]`.
    Like {
        /// The tested expression.
        expr: Box<Expr>,
        /// The pattern expression.
        pattern: Box<Expr>,
        /// `true` for `GLOB`, `false` for `LIKE`.
        glob: bool,
        /// `true` for `NOT LIKE`/`NOT GLOB`.
        negated: bool,
        /// The `ESCAPE` expression, if given.
        escape: Option<Box<Expr>>,
    },
    /// `CASE [operand] WHEN cond THEN result ... [ELSE else_] END`.
    Case {
        /// The `CASE operand` form's subject, absent for `CASE WHEN cond`.
        operand: Option<Box<Expr>>,
        /// `(condition, result)` pairs, in source order.
        whens: Vec<(Expr, Expr)>,
        /// The `ELSE` result, if given.
        else_: Option<Box<Expr>>,
    },
    /// `CAST(expr AS type_name)`.
    Cast {
        /// The expression being cast.
        expr: Box<Expr>,
        /// The target type name.
        type_name: String,
    },
    /// `expr COLLATE collation`.
    Collate {
        /// The expression being collated.
        expr: Box<Expr>,
        /// The collation sequence name.
        collation: String,
    },
    /// A parenthesized expression, preserved explicitly (Requirement 3's
    /// "preserve parentheses for precedence" scenario).
    Paren(Box<Expr>),
    /// A scalar subquery `(SELECT ...)` (#238) — usable anywhere an
    /// expression is, including correlated (a reference to an enclosing
    /// query's column).
    Subquery(Box<Select>),
    /// `EXISTS (SELECT ...)` / `NOT EXISTS (SELECT ...)` (#238).
    Exists {
        /// The subquery being tested for row existence.
        subquery: Box<Select>,
        /// `true` for `NOT EXISTS`.
        negated: bool,
    },
    /// `expr IN (SELECT ...)` / `expr NOT IN (SELECT ...)` (#238) — kept
    /// separate from [`ExprKind::In`]'s literal-list form rather than a
    /// union, so callers pattern-matching on `In` don't need to handle a
    /// subquery case.
    InSubquery {
        /// The tested expression.
        expr: Box<Expr>,
        /// The subquery to test membership against.
        subquery: Box<Select>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// `(a, b) IN (SELECT x, y FROM ...)` / `... NOT IN (...)` (#251) —
    /// the multi-column form of [`ExprKind::InSubquery`]. `exprs` is the
    /// LHS tuple (arity >= 2); the subquery's own result-column count
    /// must match it, checked at codegen time once the subquery's
    /// projection is known.
    InSubqueryMulti {
        /// The LHS tuple of tested expressions (arity >= 2).
        exprs: Vec<Expr>,
        /// The subquery to test membership against.
        subquery: Box<Select>,
        /// `true` for `NOT IN`.
        negated: bool,
    },
}

/// A function call's argument list.
#[derive(Debug, Clone, PartialEq)]
pub enum FunctionArgs {
    /// `f(*)`.
    Star,
    /// A plain (possibly empty) expression list.
    List(Vec<Expr>),
}

impl FunctionArgs {
    /// The number of arguments; `f(*)` has none.
    #[cfg(feature = "codegen-row")]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Star => 0,
            Self::List(list) => list.len(),
        }
    }
}

/// A literal value.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// An integer literal.
    Integer(i64),
    /// A floating-point literal, with its source text when it came from
    /// SQL: the column dialect types `1.50` as `DECIMAL(3,2)` from it, as
    /// DuckDB does (#1027); the value alone has lost the trailing zero.
    Float(f64, Option<Box<str>>),
    /// A string literal.
    Str(String),
    /// A blob literal (`x'...'`).
    Blob(Vec<u8>),
    /// `NULL`.
    Null,
    /// `TRUE`.
    True,
    /// `FALSE`.
    False,
}

/// A bind parameter's form.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamKind {
    /// Bare `?`.
    Anonymous,
    /// `?NNN`.
    Numbered(u32),
    /// `:name`.
    Colon(String),
    /// `@name`.
    At(String),
    /// `$name`.
    Dollar(String),
}

/// A unary prefix operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `NOT x`.
    Not,
    /// `+x`.
    Plus,
    /// `-x`.
    Minus,
    /// `~x`.
    BitNot,
}

/// An `INSERT INTO table [(cols)] source` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    /// `OR REPLACE`/`OR IGNORE`/etc. conflict resolution, if given.
    pub or_action: Option<ConflictAction>,
    /// Name of the table being inserted into.
    pub table: String,
    /// Optional explicit target column list.
    pub columns: Option<Vec<String>>,
    /// The row source: `VALUES`, a `SELECT`, or `DEFAULT VALUES`.
    pub source: InsertSource,
    /// The `ON CONFLICT` upsert clauses (#696), in source order; empty
    /// when there is none. Only a `VALUES`/`SELECT` source takes them.
    pub upsert: Vec<UpsertClause>,
    /// The `RETURNING` result columns; empty without the clause.
    pub returning: Vec<ResultColumn>,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// One `ON CONFLICT [(target) [WHERE expr]] DO NOTHING | DO UPDATE SET
/// ...` clause of an [`Insert`] (#696). A clause with a target may be
/// followed by more clauses; one without ends the chain.
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertClause {
    /// The conflict target, `None` for a clause that answers any
    /// uniqueness conflict.
    pub target: Option<UpsertTarget>,
    /// What to do on a conflict.
    pub action: UpsertAction,
}

/// The `(column, ...) [WHERE expr]` of an [`UpsertClause`]: the
/// `PRIMARY KEY` or `UNIQUE` constraint (or partial index) it answers.
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertTarget {
    /// The constraint's columns.
    pub columns: Vec<IndexedColumn>,
    /// The `WHERE` that selects a partial index.
    pub where_clause: Option<Expr>,
}

/// What an [`UpsertClause`] does with the row that conflicts.
#[derive(Debug, Clone, PartialEq)]
pub enum UpsertAction {
    /// `DO NOTHING`: skip the new row.
    DoNothing,
    /// `DO UPDATE SET ... [WHERE expr]`: update the existing row; the new
    /// row's values are `excluded.<column>`.
    DoUpdate {
        /// The `SET` list.
        assignments: Vec<Assignment>,
        /// The `WHERE` that gates the update.
        where_clause: Option<Expr>,
    },
}

/// `INSERT OR <action>` / `ON CONFLICT` resolution strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    /// `OR REPLACE`.
    Replace,
    /// `OR IGNORE`.
    Ignore,
    /// `OR ABORT`.
    Abort,
    /// `OR ROLLBACK`.
    Rollback,
    /// `OR FAIL`.
    Fail,
}

/// The row source of an [`Insert`].
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `VALUES (row), (row), ...`.
    Values(Vec<Vec<Expr>>),
    /// `INSERT ... SELECT ...`.
    Select(Box<Select>),
    /// `DEFAULT VALUES`.
    DefaultValues,
}

/// A `DELETE FROM table [WHERE expr]` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    /// Name of the table being deleted from.
    pub table: String,
    /// The `WHERE` clause, if given.
    pub where_clause: Option<Expr>,
    /// The `RETURNING` result columns; empty without the clause.
    pub returning: Vec<ResultColumn>,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// A `CREATE TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    /// `IF NOT EXISTS`.
    pub if_not_exists: bool,
    /// The new table's name.
    pub name: String,
    /// The column definitions, in source order.
    pub columns: Vec<ColumnDef>,
    /// Table-level constraints (`PRIMARY KEY`/`UNIQUE`/`CHECK`/`FOREIGN KEY`).
    pub constraints: Vec<TableConstraint>,
    /// `WITHOUT ROWID`.
    pub without_rowid: bool,
    /// `STRICT`.
    pub strict: bool,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// A single column definition within a [`CreateTable`].
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// The column's name.
    pub name: String,
    /// The declared type name, if given.
    pub type_name: Option<String>,
    /// Column-level constraints (`NOT NULL`, `PRIMARY KEY`, etc.).
    pub constraints: Vec<ColumnConstraint>,
}

/// A column-level constraint on a [`ColumnDef`].
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnConstraint {
    /// `NOT NULL`.
    NotNull,
    /// `PRIMARY KEY [ASC|DESC] [AUTOINCREMENT]`.
    PrimaryKey {
        /// `None` = no ASC/DESC given, `Some(true)` = DESC.
        desc: Option<bool>,
        /// `AUTOINCREMENT`.
        autoincrement: bool,
    },
    /// `UNIQUE`.
    Unique,
    /// `DEFAULT value`.
    Default(DefaultValue),
    /// `[CONSTRAINT name] CHECK (expr)`. `name` is the declared constraint
    /// name; `body` spans the source text between the parentheses, which
    /// is what sqlite3 names an unnamed constraint by in its
    /// `CHECK constraint failed: ...` message (#503).
    Check {
        /// The check expression.
        expr: Expr,
        /// `CONSTRAINT <name>`, if declared.
        name: Option<String>,
        /// Source span of the text between `(` and `)`.
        body: Span,
    },
    /// `COLLATE collation`.
    Collate(String),
    /// `REFERENCES parent[(column, ...)] ...`.
    References(ForeignKeyClause),
    /// A `[NOT] DEFERRABLE` clause written apart from its `REFERENCES`
    /// clause. sqlite3 accepts it even with no foreign key before it.
    Deferrable(Deferrability),
}

/// The `REFERENCES` part of a foreign key, shared by the column and table
/// forms.
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKeyClause {
    /// The parent table.
    pub table: String,
    /// The parent columns; empty means the parent's primary key.
    pub columns: Vec<String>,
    /// `ON DELETE action`.
    pub on_delete: Option<ForeignKeyAction>,
    /// `ON UPDATE action`.
    pub on_update: Option<ForeignKeyAction>,
    /// `MATCH name`, which sqlite3 parses and ignores.
    pub match_name: Option<String>,
    /// A `[NOT] DEFERRABLE` clause directly after the reference.
    pub deferrable: Option<Deferrability>,
}

/// What a foreign key does to child rows when its parent row changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignKeyAction {
    /// `NO ACTION`.
    NoAction,
    /// `RESTRICT`.
    Restrict,
    /// `SET NULL`.
    SetNull,
    /// `SET DEFAULT`.
    SetDefault,
    /// `CASCADE`.
    Cascade,
}

/// `[NOT] DEFERRABLE [INITIALLY DEFERRED|IMMEDIATE]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deferrability {
    /// `NOT DEFERRABLE`.
    pub not: bool,
    /// `None` = no `INITIALLY`, `Some(true)` = `INITIALLY DEFERRED`.
    pub initially_deferred: Option<bool>,
}

/// `DEFAULT` accepts either a bare literal or a parenthesized expression
/// (never a bare non-literal expression) — kept as separate variants so
/// the printer knows which form reparses correctly.
#[derive(Debug, Clone, PartialEq)]
pub enum DefaultValue {
    /// A bare literal, e.g. `DEFAULT 0`.
    Literal(Expr),
    /// A parenthesized expression, e.g. `DEFAULT (1 + 1)`.
    Paren(Expr),
}

/// A table-level constraint on a [`CreateTable`].
#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    /// `PRIMARY KEY (col, ...)`.
    PrimaryKey(Vec<IndexedColumn>),
    /// `UNIQUE (col, ...)`.
    Unique(Vec<IndexedColumn>),
    /// `[CONSTRAINT name] CHECK (expr)` -- see
    /// [`ColumnConstraint::Check`] for `name`/`body`.
    Check {
        /// The check expression.
        expr: Expr,
        /// `CONSTRAINT <name>`, if declared.
        name: Option<String>,
        /// Source span of the text between `(` and `)`.
        body: Span,
    },
    /// `FOREIGN KEY (column, ...) REFERENCES ...`.
    ForeignKey {
        /// The child columns.
        columns: Vec<String>,
        /// The `REFERENCES` clause.
        clause: ForeignKeyClause,
    },
}

/// An indexed-column: an expression (bare column ref, `COLLATE`-qualified,
/// or a general expression for functional indexes), plus optional
/// ASC/DESC. Shared by `CREATE INDEX` and `PRIMARY KEY`/`UNIQUE` table
/// constraints — unlike [`OrderingTerm`], NULLS FIRST/LAST doesn't apply.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexedColumn {
    /// The indexed expression (bare column ref, `COLLATE`-qualified, or a
    /// general expression for functional indexes).
    pub expr: Expr,
    /// `None` = no ASC/DESC given, `Some(true)` = DESC.
    pub desc: Option<bool>,
}

/// A `CREATE INDEX` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    /// `UNIQUE`.
    pub unique: bool,
    /// `IF NOT EXISTS`.
    pub if_not_exists: bool,
    /// The new index's name.
    pub name: String,
    /// The table being indexed.
    pub table: String,
    /// The indexed columns/expressions.
    pub columns: Vec<IndexedColumn>,
    /// The partial-index `WHERE` clause, if given.
    pub where_clause: Option<Expr>,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// A `DROP TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DropTable {
    /// `IF EXISTS`.
    pub if_exists: bool,
    /// The table being dropped.
    pub name: String,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// `CREATE VIEW view_name ['(' column_list ')'] AS select_stmt` (#379,
/// grammar V6 block). `query` is boxed for the same reason
/// [`CommonTableExpr::query`] is: it recurses through the full `Select`
/// AST, so an unboxed field would make [`super::ast`]'s types
/// infinitely-sized.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateView {
    /// `IF NOT EXISTS`.
    pub if_not_exists: bool,
    /// The new view's name.
    pub name: String,
    /// Optional explicit column-name list.
    pub columns: Option<Vec<String>>,
    /// The view's defining `select-stmt`.
    pub query: Box<Select>,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// `DROP VIEW [IF EXISTS] view_name` (#379).
#[derive(Debug, Clone, PartialEq)]
pub struct DropView {
    /// `IF EXISTS`.
    pub if_exists: bool,
    /// The view being dropped.
    pub name: String,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// A `DROP INDEX` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DropIndex {
    /// `IF EXISTS`.
    pub if_exists: bool,
    /// The index being dropped.
    pub name: String,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// `BEGIN [DEFERRED|IMMEDIATE|EXCLUSIVE]` locking mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionMode {
    /// `DEFERRED`.
    Deferred,
    /// `IMMEDIATE`.
    Immediate,
    /// `EXCLUSIVE`.
    Exclusive,
}

/// A `BEGIN [mode] [TRANSACTION]` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Begin {
    /// The locking mode, if given.
    pub mode: Option<TransactionMode>,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// `ATTACH [DATABASE] expr AS schema-name` (#924, ADR 0043): opens the
/// SQLite file `file` names under `name`.
#[derive(Debug, Clone, PartialEq)]
pub struct Attach {
    /// The file to attach: an expression, a string literal in practice.
    pub file: Expr,
    /// The schema name the file's tables are qualified with.
    pub name: String,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// `DETACH [DATABASE] schema-name` (#924, ADR 0043).
#[derive(Debug, Clone, PartialEq)]
pub struct Detach {
    /// The schema name of the attached file to close.
    pub name: String,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// A `COMMIT [TRANSACTION]` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Commit {
    /// The source span covering the whole statement.
    pub span: Span,
}

/// A `ROLLBACK [TRANSACTION]` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Rollback {
    /// The source span covering the whole statement.
    pub span: Span,
}

/// The only two `journal_mode` values `pragma-stmt` (grammar V6
/// carve-out, #388) accepts — stock SQLite's `journal_mode` pragma also
/// takes MEMORY/OFF/TRUNCATE/PERSIST, all deferred to V7's general
/// PRAGMA support alongside every other pragma name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PragmaJournalMode {
    /// `PRAGMA journal_mode = WAL`.
    Wal,
    /// `PRAGMA journal_mode = DELETE`.
    Delete,
}

/// The three `synchronous` levels `pragma-stmt` (grammar V7 carve-out,
/// #645) accepts — stock SQLite's `synchronous` pragma also takes
/// `EXTRA` and the `ON`/boolean aliases, plus arbitrary integers beyond
/// 0-2 (with its own legacy masking quirks), all deferred to general
/// PRAGMA support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PragmaSynchronous {
    /// `PRAGMA synchronous = OFF` (or `= 0`).
    Off,
    /// `PRAGMA synchronous = NORMAL` (or `= 1`).
    Normal,
    /// `PRAGMA synchronous = FULL` (or `= 2`).
    Full,
}

/// The mode argument of `PRAGMA wal_checkpoint(mode)` (#896); stock
/// SQLite's default, with no argument, is `PASSIVE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PragmaCheckpointMode {
    /// `PASSIVE`: never waits on a reader.
    Passive,
    /// `FULL`.
    Full,
    /// `RESTART`.
    Restart,
    /// `TRUNCATE`.
    Truncate,
}

/// A parsed `PRAGMA` statement: the narrow V6 `journal_mode` carve-out
/// (#388), the V7 `integrity_check`/`quick_check` carve-out (#540,
/// #541), and the V7 `synchronous` carve-out (#645). Every other pragma
/// name stays `Unsupported` at the parser (see `parse_pragma_stmt`).
#[derive(Debug, Clone, PartialEq)]
pub enum Pragma {
    /// `PRAGMA journal_mode = WAL|DELETE` (#388); see [`PragmaJournalMode`].
    JournalMode {
        /// The requested `journal_mode` value.
        journal_mode: PragmaJournalMode,
        /// The source span covering the whole statement.
        span: Span,
    },
    /// `PRAGMA integrity_check` / `PRAGMA quick_check` (#540, #541).
    /// `quick_check` (`quick: true`) skips the exhaustive index-vs-table
    /// cross-check pass that `integrity_check` performs.
    IntegrityCheck {
        /// `true` for `quick_check`, `false` for `integrity_check`.
        quick: bool,
        /// The source span covering the whole statement.
        span: Span,
    },
    /// `PRAGMA synchronous [= OFF|NORMAL|FULL|0|1|2]` (#645). `level =
    /// None` is the bare query form (`PRAGMA synchronous`, no `=`),
    /// which reports the connection's current level as a result row
    /// instead of changing it — unlike `journal_mode`, whose bare query
    /// form the parser still rejects as `Unsupported`.
    Synchronous {
        /// The requested level, or `None` to query the current one.
        level: Option<PragmaSynchronous>,
        /// The source span covering the whole statement.
        span: Span,
    },
    /// `PRAGMA wal_autocheckpoint [= N]` (#896). `frames = None` is the
    /// query form; `N <= 0` disables automatic checkpoints.
    WalAutocheckpoint {
        /// The requested threshold, or `None` to query the current one.
        frames: Option<i32>,
        /// The source span covering the whole statement.
        span: Span,
    },
    /// `PRAGMA foreign_keys [= value]` (#1065). `value = None` is the
    /// query form.
    ForeignKeys {
        /// The requested setting, or `None` to query the current one.
        value: Option<bool>,
        /// The source span covering the whole statement.
        span: Span,
    },
    /// `PRAGMA defer_foreign_keys [= value]` (#1065). `value = None` is
    /// the query form.
    DeferForeignKeys {
        /// The requested setting, or `None` to query the current one.
        value: Option<bool>,
        /// The source span covering the whole statement.
        span: Span,
    },
    /// `PRAGMA foreign_key_list(table)` (#1065).
    ForeignKeyList {
        /// The table whose foreign keys are listed.
        table: String,
        /// The source span covering the whole statement.
        span: Span,
    },
    /// `PRAGMA foreign_key_check [(table)]` (#1065).
    ForeignKeyCheck {
        /// The table to check, or `None` for every table.
        table: Option<String>,
        /// The source span covering the whole statement.
        span: Span,
    },
    /// `PRAGMA wal_checkpoint [(mode)]` (#896).
    WalCheckpoint {
        /// The requested mode (`PASSIVE` when omitted).
        mode: PragmaCheckpointMode,
        /// The source span covering the whole statement.
        span: Span,
    },
}

impl Pragma {
    /// The source span covering the whole statement, whichever variant.
    pub fn span(&self) -> Span {
        match self {
            Pragma::JournalMode { span, .. }
            | Pragma::IntegrityCheck { span, .. }
            | Pragma::Synchronous { span, .. }
            | Pragma::WalAutocheckpoint { span, .. }
            | Pragma::ForeignKeys { span, .. }
            | Pragma::DeferForeignKeys { span, .. }
            | Pragma::ForeignKeyList { span, .. }
            | Pragma::ForeignKeyCheck { span, .. }
            | Pragma::WalCheckpoint { span, .. } => *span,
        }
    }
}

/// `ANALYZE` / `ANALYZE table-name` (#461, grammar V7 carve-out): `target
/// = None` analyzes every user table; `Some(name)` scopes to one table.
/// A qualified `schema-name.table-name` form, or an index name, is out
/// of this MVP's scope and rejected by the parser as `Unsupported`
/// before this struct is ever built.
#[derive(Debug, Clone, PartialEq)]
pub struct Analyze {
    /// The table to analyze, or `None` to analyze every user table.
    pub target: Option<String>,
    /// The source span covering the whole statement.
    pub span: Span,
}

/// A binary infix operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    /// `OR`.
    Or,
    /// `AND`.
    And,
    /// `=`/`==`.
    Eq,
    /// `!=`/`<>`.
    Ne,
    /// `<`.
    Lt,
    /// `<=`.
    Le,
    /// `>`.
    Gt,
    /// `>=`.
    Ge,
    /// `&`.
    BitAnd,
    /// `|`.
    BitOr,
    /// `<<`.
    Shl,
    /// `>>`.
    Shr,
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `//`: integer division (#647). Column dialect only, as DuckDB's
    /// operator; sqlite3 has none.
    IntDiv,
    /// `%`.
    Mod,
    /// `||`.
    Concat,
}

#[cfg(all(test, feature = "parser-column"))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

    use super::*;

    /// The select list of `SELECT <a>, <b> FROM t`, as parsed: two
    /// expressions at different offsets, so with different spans.
    fn pair(a: &str, b: &str) -> (Expr, Expr) {
        let select = crate::parser::column::parse(&format!("SELECT {a}, {b} FROM t")).unwrap();
        let expr = |i: usize| match &select.columns[i] {
            ResultColumn::Expr { expr, .. } => expr.clone(),
            other => panic!("expected an expression, got {other:?}"),
        };
        (expr(0), expr(1))
    }

    /// #869: same expression at another place, parentheses and function
    /// name case aside.
    #[test]
    fn same_expr_ignores_spans_parens_and_function_name_case() {
        for (a, b) in [
            ("id / 1000", "id / 1000"),
            ("id / 1000", "((id / 1000))"),
            ("regexp_extract(r, '(n)', 1)", "REGEXP_EXTRACT(r, '(n)', 1)"),
            ("-id", "-(id)"),
            ("r IS NULL", "r IS NULL"),
            ("r LIKE 'a%'", "r LIKE 'a%'"),
            ("count(*)", "COUNT(*)"),
        ] {
            let (x, y) = pair(a, b);
            assert_ne!(x.span, y.span, "{a} / {b}");
            assert!(same_expr(&x, &y), "{a} / {b}");
        }
    }

    #[test]
    fn same_expr_tells_different_expressions_apart() {
        for (a, b) in [
            ("id / 1000", "id / 100"),
            ("id / 1000", "id * 1000"),
            ("id / 1000", "x / 1000"),
            ("regexp_extract(r, '(n)', 1)", "regexp_extract(r, '(n)', 0)"),
            ("r IS NULL", "r IS NOT NULL"),
            ("r LIKE 'a%'", "r NOT LIKE 'a%'"),
            ("count(*)", "count(id)"),
            ("count(id)", "count(DISTINCT id)"),
            ("-id", "NOT id"),
        ] {
            let (x, y) = pair(a, b);
            assert!(!same_expr(&x, &y), "{a} / {b}");
        }
    }
}
