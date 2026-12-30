// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! sqlite-rs's recursive-descent parser (`src/parser/grammar.rs`),
//! migrated in unchanged (see `#23`, `ADR 0002` amendment): SELECT-core,
//! joins, subqueries, GROUP BY/HAVING, compound SELECT, `WITH`/CTEs,
//! INSERT/UPDATE/DELETE, CREATE/DROP TABLE/INDEX/VIEW, transactions, and
//! the narrow `PRAGMA`/`ANALYZE` carve-outs `crate::parser::ast` represents.
//! Hand-written rather than pomelo/lemon-generated.
//!
//! Operator precedence (lowest to highest) mirrors sqlite-rs's own
//! `parse.y`-derived table exactly. Descending-precedence call order:
//! `expr` (guarded) -> `bool_expr` (OR/AND, precedence-climbing) ->
//! `not_expr` (guarded) -> `equality_expr` -> `binary_expr` (relational/
//! bitwise/additive/multiplicative/concat, precedence-climbing) ->
//! `arrow_expr` -> `collate_expr` -> `unary_expr` (guarded) ->
//! `primary_expr`.
//!
//! `bool_expr` and `binary_expr` each collapse several historically
//! separate pass-through levels (OR+AND; relational/bitwise/additive/
//! multiplicative/concat) into one precedence-climbing function apiece —
//! one stack frame per nesting level instead of one per former level,
//! which is what lets `MAX_EXPR_DEPTH` actually be reached (rather than
//! stack-overflowing first) within a debug build's default thread stack.
//!
//! Uses this crate's own [`crate::parser::Span`], shared with [`crate::parser::ast`] and
//! [`super::tokenizer`] -- not a duplicate `Span` type.

use super::error::{PResult, ParseFail};
use super::tokenizer::{Keyword, Param, Token, TokenKind};
use crate::parser::ast::*;
use crate::parser::Span;

/// Recursive-descent parser state: the token stream, a cursor into it, and
/// the current expression-nesting depth (see [`MAX_EXPR_DEPTH`]).
pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
    /// An expression grew past [`MAX_EXPR_HEIGHT`]; reported by
    /// [`Self::expect_end`], which every statement parse ends with.
    too_tall: bool,
    /// Column dialect (#839): `->` / `->>` parse as JSON calls.
    column: bool,
    /// The last non-`main` schema a FROM-clause table was qualified with;
    /// `CREATE VIEW` refuses one in its body (#946).
    foreign_schema: Option<String>,
}

/// Recursion-depth cap for `expr`/`not_expr`/`unary_expr`, so pathological
/// input (many nested `(`, or repeated `NOT`/unary operators) returns a
/// clean `ParseFail::Invalid` instead of overflowing the stack.
const MAX_EXPR_DEPTH: usize = 200;

/// Most tables one FROM clause may join in the row dialect: sqlite3's
/// "at most 64 tables in a join" (#877).
const MAX_JOIN_TABLES: usize = 64;

/// Most terms one compound SELECT may have: sqlite3's
/// `SQLITE_MAX_COMPOUND_SELECT` (500), "too many terms in compound SELECT"
/// past it (#940).
const MAX_COMPOUND_SELECT: usize = 500;

/// sqlite3's `SQLITE_MAX_COLUMN`.
const MAX_RESULT_COLUMNS: usize = 2000;

/// Height cap for a parsed expression tree, sqlite3's
/// `SQLITE_MAX_EXPR_DEPTH` (#655). `MAX_EXPR_DEPTH` bounds the parser's
/// own recursion, but a flat operator chain (`1+1+...`, `a AND b AND
/// ...`) is parsed by a loop into a left-deep tree as tall as the chain,
/// and everything after the parser (validation, planning, the VMs, even
/// `Drop`) recurses over that tree.
const MAX_EXPR_HEIGHT: usize = 1000;

/// The name the row engine lists table `table` of schema `schema` under
/// (#924, ADR 0043): `main` is the default schema, so `main.t` is `t`.
fn qualified_name(schema: &str, table: String) -> String {
    if schema.eq_ignore_ascii_case("main") {
        table
    } else {
        format!("{schema}.{table}")
    }
}

/// Case-insensitive `SINCE`/`UNTIL` unit name -> `(ScopeUnit, multiplier)`.
/// Byte units fold their multiplier into the returned amount so
/// [`ScopeUnit::Bytes`] always means "bytes", not "the unit as written".
fn match_scope_unit(name: &str) -> Option<(ScopeUnit, u64)> {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => Some((ScopeUnit::Seconds, 1)),
        "m" | "min" | "mins" | "minute" | "minutes" => Some((ScopeUnit::Minutes, 1)),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some((ScopeUnit::Hours, 1)),
        "d" | "day" | "days" => Some((ScopeUnit::Days, 1)),
        "line" | "lines" => Some((ScopeUnit::Lines, 1)),
        "b" | "byte" | "bytes" => Some((ScopeUnit::Bytes, 1)),
        "kb" => Some((ScopeUnit::Bytes, KB)),
        "mb" => Some((ScopeUnit::Bytes, MB)),
        "gb" => Some((ScopeUnit::Bytes, GB)),
        _ => None,
    }
}

/// How the last arm of a compound was written: only after a `SELECT` may
/// `ORDER BY` or `LIMIT` follow.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LastArm {
    Select,
    Values,
}

/// The rows of a `VALUES` that is a query or a compound operand: one set, so
/// more than one row is read as `SELECT * FROM (VALUES ...)`.
fn one_operand(values: Select) -> Select {
    if values.compound.is_empty() {
        return values;
    }
    let span = values.span;
    let first = TableRef {
        kind: TableRefKind::Subquery(Box::new(values)),
        schema: None,
        alias: None,
        span,
    };
    Select {
        with_clause: None,
        distinct: None,
        columns: vec![ResultColumn::Star],
        from: Some(FromClause {
            first,
            joins: Vec::new(),
        }),
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        compound: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        scope: None,
        recursion: None,
        span,
    }
}

/// Whether `table` is known in its `FROM` clause as `name`.
fn binds(table: &TableRef, name: &str) -> bool {
    let bound = match (&table.alias, &table.kind) {
        (Some(alias), _) => Some(alias),
        (None, TableRefKind::Name(name)) => Some(name),
        (None, _) => None,
    };
    bound.is_some_and(|b| b.eq_ignore_ascii_case(name))
}

/// `UPDATE … SET c = e … FROM f WHERE w` as correlated subqueries: each
/// value is `(SELECT e FROM f WHERE w LIMIT 1)`, and the rows updated are
/// those where `EXISTS (SELECT 1 FROM f WHERE w)`. sqlite3 likewise takes
/// one of the matching rows.
fn correlate_update_from(
    assignments: &mut [Assignment],
    where_clause: &mut Option<Expr>,
    from: &FromClause,
) {
    let condition = where_clause.take();
    let one_row = |value: Expr, limit: Option<Limit>| {
        let span = value.span;
        Box::new(Select {
            with_clause: None,
            distinct: None,
            columns: vec![ResultColumn::Expr {
                expr: value,
                alias: None,
            }],
            from: Some(from.clone()),
            where_clause: condition.clone(),
            group_by: Vec::new(),
            having: None,
            compound: Vec::new(),
            order_by: Vec::new(),
            limit,
            scope: None,
            recursion: None,
            span,
        })
    };
    let integer = |span: Span| Expr {
        kind: ExprKind::Literal(Literal::Integer(1)),
        span,
    };
    for assignment in assignments.iter_mut() {
        let span = assignment.value.span;
        let limit = Limit {
            limit: integer(span),
            offset: None,
        };
        let value = std::mem::replace(&mut assignment.value, integer(span));
        assignment.value = Expr {
            kind: ExprKind::Subquery(one_row(value, Some(limit))),
            span,
        };
    }
    let span = from.first.span;
    *where_clause = Some(Expr {
        kind: ExprKind::Exists {
            subquery: one_row(integer(span), None),
            negated: false,
        },
        span,
    });
}

/// `VALUES (…), (…)` as `SELECT … UNION ALL SELECT …` (#940), for a
/// `WITH … INSERT … VALUES`: one FROM-less arm per row.
fn values_as_select(rows: Vec<Vec<Expr>>, span: Span) -> Select {
    let columns = |row: Vec<Expr>| -> Vec<ResultColumn> {
        row.into_iter()
            .map(|expr| ResultColumn::Expr { expr, alias: None })
            .collect()
    };
    let mut rows = rows.into_iter();
    let first = rows.next().unwrap_or_default();
    Select {
        with_clause: None,
        distinct: None,
        columns: columns(first),
        from: None,
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        compound: rows
            .map(|row| CompoundSelect {
                op: CompoundOp::UnionAll,
                distinct: None,
                columns: columns(row),
                from: None,
                where_clause: None,
                group_by: Vec::new(),
                having: None,
                span,
            })
            .collect(),
        order_by: Vec::new(),
        limit: None,
        scope: None,
        recursion: None,
        span,
    }
}

/// Gives a `WITH … UPDATE/DELETE`'s CTEs to every subquery in `expr`
/// (#940), as [`attach_leading_with`] gives them to an INSERT's SELECT;
/// the codegen expands them there.
fn give_ctes(expr: &mut Expr, outer: &WithClause) {
    match &mut expr.kind {
        ExprKind::Subquery(subquery) | ExprKind::Exists { subquery, .. } => {
            attach_leading_with(subquery, outer.clone());
        }
        ExprKind::InSubquery { expr, subquery, .. } => {
            give_ctes(expr, outer);
            attach_leading_with(subquery, outer.clone());
        }
        ExprKind::InSubqueryMulti {
            exprs, subquery, ..
        } => {
            exprs.iter_mut().for_each(|e| give_ctes(e, outer));
            attach_leading_with(subquery, outer.clone());
        }
        ExprKind::Literal(_) | ExprKind::Param(_) | ExprKind::Column { .. } => {}
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. }
        | ExprKind::Collate { expr, .. }
        | ExprKind::Paren(expr) => give_ctes(expr, outer),
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            give_ctes(lhs, outer);
            give_ctes(rhs, outer);
        }
        ExprKind::Between { expr, lo, hi, .. } => {
            give_ctes(expr, outer);
            give_ctes(lo, outer);
            give_ctes(hi, outer);
        }
        ExprKind::In { expr, list, .. } => {
            give_ctes(expr, outer);
            list.iter_mut().for_each(|e| give_ctes(e, outer));
        }
        ExprKind::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            give_ctes(expr, outer);
            give_ctes(pattern, outer);
            escape.iter_mut().for_each(|e| give_ctes(e, outer));
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            operand.iter_mut().for_each(|e| give_ctes(e, outer));
            for (w, t) in whens {
                give_ctes(w, outer);
                give_ctes(t, outer);
            }
            else_.iter_mut().for_each(|e| give_ctes(e, outer));
        }
        ExprKind::FunctionCall { args, tail, .. } => {
            if let FunctionArgs::List(list) = args {
                list.iter_mut().for_each(|e| give_ctes(e, outer));
            }
            if let Some(tail) = tail {
                tail.filter.iter_mut().for_each(|e| give_ctes(e, outer));
            }
        }
    }
}

/// Gives a `WITH … INSERT … SELECT`'s leading CTEs to the SELECT (#939).
/// They go in front of its own CTEs, which may use them. When a name is
/// defined in both, the SELECT's own one must shadow the outer one inside
/// it, so the SELECT becomes a FROM-subquery of `WITH outer SELECT * FROM
/// (…)`, keeping the two scopes apart as sqlite3 does.
fn attach_leading_with(select: &mut Select, outer: WithClause) {
    let Some(inner) = select.with_clause.take() else {
        select.with_clause = Some(outer);
        return;
    };
    let clash = inner.ctes.iter().any(|cte| {
        outer
            .ctes
            .iter()
            .any(|o| o.name.eq_ignore_ascii_case(&cte.name))
    });
    if clash {
        select.with_clause = Some(inner);
        let span = select.span;
        let source = std::mem::replace(
            select,
            Select {
                with_clause: Some(outer),
                distinct: None,
                columns: vec![ResultColumn::Star],
                from: None,
                where_clause: None,
                group_by: Vec::new(),
                having: None,
                compound: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                scope: None,
                recursion: None,
                span,
            },
        );
        select.from = Some(FromClause {
            first: TableRef {
                kind: TableRefKind::Subquery(Box::new(source)),
                schema: None,
                alias: None,
                span,
            },
            joins: Vec::new(),
        });
        return;
    }
    let mut ctes = outer.ctes;
    ctes.extend(inner.ctes);
    select.with_clause = Some(WithClause {
        recursive: outer.recursive || inner.recursive,
        ctes,
        span: outer.span,
    });
}

fn join_span(a: Span, b: Span) -> Span {
    Span {
        line: a.line,
        column: a.column,
        offset: a.offset,
        len: b.offset.saturating_add(b.len).saturating_sub(a.offset),
    }
}

impl Parser {
    /// Creates a parser positioned at the start of `tokens`, with an
    /// empty expression-nesting depth.
    pub fn new(tokens: Vec<Token>) -> Self {
        Parser {
            tokens,
            pos: 0,
            depth: 0,
            too_tall: false,
            foreign_schema: None,
            column: false,
        }
    }

    /// A parser for the column dialect, where `->` / `->>` are JSON
    /// extraction (#839) rather than `Unsupported`.
    pub(crate) fn column_dialect(mut self) -> Self {
        self.column = true;
        self
    }

    /// Guards a recursive-descent entry point: increments the depth
    /// counter, fails with `Invalid` past `MAX_EXPR_DEPTH` instead of
    /// recursing further, and always decrements again afterward
    /// (including on error) so sibling subtrees aren't penalized.
    fn with_depth_guard<T>(&mut self, f: impl FnOnce(&mut Self) -> PResult<T>) -> PResult<T> {
        self.depth = self.depth.saturating_add(1);
        if self.depth > MAX_EXPR_DEPTH {
            self.depth = self.depth.saturating_sub(1);
            return self.invalid("expression nesting too deep");
        }
        let result = f(self);
        self.depth = self.depth.saturating_sub(1);
        result
    }

    // ---- token stream helpers ----------------------------------------

    fn peek(&self) -> &Token {
        self.peek_at(0)
    }

    fn peek_at(&self, offset: usize) -> &Token {
        let idx = self.pos.saturating_add(offset);
        self.tokens.get(idx).unwrap_or_else(|| {
            // The tokenizer always terminates its stream with `Eof`, so
            // any in-range index resolves; out-of-range only happens by
            // peeking past `Eof`, which we handle by returning the last
            // (`Eof`) token itself.
            self.tokens.last().unwrap_or(&Token {
                kind: TokenKind::Eof,
                span: Span {
                    line: 1,
                    column: 1,
                    offset: 0,
                    len: 0,
                },
            })
        })
    }

    /// Consumes the current token. Nothing reads the consumed token
    /// back through this method (callers that need it `peek` first), so
    /// it clones nothing (#253) -- the old by-value return copied every
    /// identifier/string payload a second time on the parser's hottest
    /// path.
    fn advance(&mut self) {
        if !matches!(self.peek().kind, TokenKind::Eof) {
            self.pos = self.pos.saturating_add(1);
        }
    }

    /// Consumes the current token and returns only its [`Span`], without
    /// cloning its `kind` — for the many call sites that only need the
    /// span (e.g. to anchor an AST node), this skips a heap-allocating
    /// clone of the token's payload (`String`/`Identifier`/boxed
    /// `Blob`/`Param`) that `advance().span` would otherwise pay for and
    /// immediately discard.
    fn advance_span(&mut self) -> Span {
        let span = self.peek().span;
        if !matches!(self.peek().kind, TokenKind::Eof) {
            self.pos = self.pos.saturating_add(1);
        }
        span
    }

    fn at_kw(&self, kw: Keyword) -> bool {
        matches!(&self.peek().kind, TokenKind::Keyword(k) if *k == kw)
    }

    fn eat_kw(&mut self, kw: Keyword) -> bool {
        if self.at_kw(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: Keyword) -> PResult<Span> {
        if self.at_kw(kw) {
            Ok(self.advance_span())
        } else {
            let tok = self.peek().clone();
            Err(ParseFail::Invalid {
                message: format!("expected {kw:?}, found {:?}", tok.kind),
                span: tok.span,
            })
        }
    }

    /// Consume an identifier-shaped token matching `word` case-insensitively
    /// -- for `KEY` (in `PRIMARY KEY`), which isn't a reserved keyword token
    /// (#71): it's tokenized as a plain `Identifier` so it stays usable as a
    /// column name (e.g. `regions.key`) everywhere else.
    fn expect_bareword_ci(&mut self, word: &str) -> PResult<Span> {
        if let TokenKind::Identifier(name) = &self.peek().kind {
            if name.eq_ignore_ascii_case(word) {
                return Ok(self.advance_span());
            }
        }
        let tok = self.peek().clone();
        Err(ParseFail::Invalid {
            message: format!("expected {word}, found {:?}", tok.kind),
            span: tok.span,
        })
    }

    fn eat_punct(&mut self, kind: &TokenKind) -> bool {
        if &self.peek().kind == kind {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, kind: TokenKind, what: &str) -> PResult<Span> {
        if self.peek().kind == kind {
            Ok(self.advance_span())
        } else {
            let tok = self.peek().clone();
            Err(ParseFail::Invalid {
                message: format!("expected {what}, found {:?}", tok.kind),
                span: tok.span,
            })
        }
    }

    fn invalid<T>(&self, message: impl Into<String>) -> PResult<T> {
        Err(ParseFail::Invalid {
            message: message.into(),
            span: self.peek().span,
        })
    }

    fn unsupported<T>(&self, message: impl Into<String>) -> PResult<T> {
        Err(ParseFail::Unsupported {
            message: message.into(),
            span: self.peek().span,
        })
    }

    /// After a full statement is parsed, only a trailing `;` (optionally
    /// repeated) and EOF are allowed.
    pub(super) fn expect_end(&mut self) -> PResult<()> {
        if self.too_tall {
            return self.invalid(format!(
                "Expression tree is too large (maximum depth {MAX_EXPR_HEIGHT})"
            ));
        }
        while self.eat_punct(&TokenKind::Semicolon) {}
        match &self.peek().kind {
            TokenKind::Eof => Ok(()),
            TokenKind::Keyword(Keyword::UNION)
            | TokenKind::Keyword(Keyword::INTERSECT)
            | TokenKind::Keyword(Keyword::EXCEPT) => {
                self.unsupported("compound SELECT (UNION/INTERSECT/EXCEPT) not yet supported")
            }
            other => {
                let tok = other.clone();
                Err(ParseFail::Invalid {
                    message: format!("unexpected trailing token {tok:?}"),
                    span: self.peek().span,
                })
            }
        }
    }

    fn identifier(&mut self) -> PResult<(String, Span)> {
        match self.peek().kind.clone() {
            // SQLite accepts a string literal wherever an identifier is
            // required (`CREATE TABLE 't'(...)`, as FTS5 writes its shadow
            // tables) -- "a string constant used as an identifier" in its
            // keyword docs. Only positions that *require* a name reach here,
            // so expression-position strings still parse as literals.
            TokenKind::Identifier(name) | TokenKind::String(name) => {
                let span = self.advance_span();
                Ok((name, span))
            }
            _ => {
                let tok = self.peek().clone();
                Err(ParseFail::Invalid {
                    message: format!("expected identifier, found {:?}", tok.kind),
                    span: tok.span,
                })
            }
        }
    }

    // ---- statement -----------------------------------------------------

    /// An `INSERT`'s source query, under the statement's leading `WITH`.
    fn insert_query(
        &mut self,
        with_clause: &mut Option<WithClause>,
    ) -> PResult<(InsertSource, Span)> {
        let mut select = self.parse_select_stmt()?;
        let end = select.span;
        if let Some(outer) = with_clause.take() {
            attach_leading_with(&mut select, outer);
        }
        Ok((InsertSource::Select(Box::new(select)), end))
    }

    pub(super) fn parse_insert_stmt(&mut self) -> PResult<Insert> {
        // #939: `WITH … INSERT`. The CTEs feed the SELECT source; see below.
        let mut with_clause = if self.at_kw(Keyword::WITH) {
            Some(self.parse_with_clause()?)
        } else {
            None
        };
        // `REPLACE INTO` is `INSERT OR REPLACE INTO`.
        let replace = self.at_kw(Keyword::REPLACE);
        let insert_kw = if replace {
            self.advance_span()
        } else {
            self.expect_kw(Keyword::INSERT)?
        };
        let start = with_clause.as_ref().map_or(insert_kw, |w| w.span);
        let or_action = if replace {
            Some(ConflictAction::Replace)
        } else if self.eat_kw(Keyword::OR) {
            Some(self.conflict_action()?)
        } else {
            None
        };
        self.expect_kw(Keyword::INTO)?;
        let (table, _) = self.qualified_table_name()?;

        let columns = if self.eat_punct(&TokenKind::LParen) {
            let mut cols = vec![self.identifier()?.0];
            while self.eat_punct(&TokenKind::Comma) {
                cols.push(self.identifier()?.0);
            }
            self.expect_punct(TokenKind::RParen, "')'")?;
            Some(cols)
        } else {
            None
        };

        let (source, end) = if self.eat_kw(Keyword::DEFAULT) {
            let end = self.expect_kw(Keyword::VALUES)?;
            (InsertSource::DefaultValues, end)
        } else if self.eat_kw(Keyword::VALUES) {
            let values_at = self.pos.saturating_sub(1);
            let first_row = self.value_row()?;
            let mut end = first_row.last().map_or(start, |e| e.span);
            let mut rows = vec![first_row];
            while self.eat_punct(&TokenKind::Comma) {
                let row = self.value_row()?;
                if let Some(last) = row.last() {
                    end = last.span;
                }
                rows.push(row);
            }
            if self.at_kw(Keyword::UNION)
                || self.at_kw(Keyword::INTERSECT)
                || self.at_kw(Keyword::EXCEPT)
            {
                // The `VALUES` heads a compound: read it all as a query.
                self.pos = values_at;
                self.insert_query(&mut with_clause)?
            } else {
                (InsertSource::Values(rows), end)
            }
        } else if self.at_kw(Keyword::SELECT) || self.at_kw(Keyword::WITH) {
            self.insert_query(&mut with_clause)?
        } else {
            return self.invalid("expected VALUES, DEFAULT VALUES, or SELECT after INSERT INTO");
        };

        // #940: WITH before VALUES -- the rows become `SELECT … UNION ALL
        // SELECT …`, so the CTEs reach the subqueries in them, as sqlite3's
        // do. DEFAULT VALUES has no expression a CTE could feed.
        let source = match (with_clause.take(), source) {
            (Some(outer), InsertSource::Values(rows)) => {
                let mut select = values_as_select(rows, start);
                attach_leading_with(&mut select, outer);
                InsertSource::Select(Box::new(select))
            }
            (_, source) => source,
        };
        // `DEFAULT VALUES` takes no upsert clause (sqlite3's grammar).
        let upsert = if matches!(source, InsertSource::DefaultValues) {
            Vec::new()
        } else {
            self.upsert_clauses()?
        };
        let end = if upsert.is_empty() {
            end
        } else {
            self.tokens
                .get(self.pos.saturating_sub(1))
                .map_or(end, |t| t.span)
        };

        let returning = self.returning_clause()?;
        let end = if returning.is_empty() {
            end
        } else {
            self.tokens
                .get(self.pos.saturating_sub(1))
                .map_or(end, |t| t.span)
        };

        Ok(Insert {
            returning,
            or_action,
            table,
            columns,
            source,
            upsert,
            span: join_span(start, end),
        })
    }

    /// The `upsert-clause` chain after an INSERT's source (#696):
    /// `ON CONFLICT [ "(" indexed-column { "," indexed-column } ")" [ WHERE
    /// expr ] ] DO NOTHING`, or `... DO UPDATE SET assignment { ","
    /// assignment } [ WHERE expr ]`. Only a clause with a target may be
    /// followed by another, as in sqlite3's `parse.y`.
    fn upsert_clauses(&mut self) -> PResult<Vec<UpsertClause>> {
        let mut clauses = Vec::new();
        while self.eat_kw(Keyword::ON) {
            self.expect_kw(Keyword::CONFLICT)?;
            let target = if matches!(self.peek().kind, TokenKind::LParen) {
                let columns = self.indexed_column_list()?;
                let where_clause = if self.eat_kw(Keyword::WHERE) {
                    Some(self.expr_collated()?)
                } else {
                    None
                };
                Some(UpsertTarget {
                    columns,
                    where_clause,
                })
            } else {
                None
            };
            self.expect_kw(Keyword::DO)?;
            let action = if self.eat_kw(Keyword::NOTHING) {
                UpsertAction::DoNothing
            } else if self.eat_kw(Keyword::UPDATE) {
                self.expect_kw(Keyword::SET)?;
                let mut assignments = self.assignment()?;
                while self.eat_punct(&TokenKind::Comma) {
                    assignments.extend(self.assignment()?);
                }
                let where_clause = if self.eat_kw(Keyword::WHERE) {
                    Some(self.expr_collated()?)
                } else {
                    None
                };
                UpsertAction::DoUpdate {
                    assignments,
                    where_clause,
                }
            } else {
                return self.invalid("expected NOTHING or UPDATE after DO");
            };
            let ends_chain = target.is_none();
            clauses.push(UpsertClause { target, action });
            if ends_chain {
                break;
            }
        }
        Ok(clauses)
    }

    pub(super) fn parse_delete_stmt(&mut self) -> PResult<Delete> {
        // #940: `WITH … DELETE`; the CTEs feed the WHERE's subqueries.
        let with_clause = if self.at_kw(Keyword::WITH) {
            Some(self.parse_with_clause()?)
        } else {
            None
        };
        let delete_kw = self.expect_kw(Keyword::DELETE)?;
        let start = with_clause.as_ref().map_or(delete_kw, |w| w.span);
        self.expect_kw(Keyword::FROM)?;
        let (table, table_span) = self.qualified_table_name()?;

        let mut end = table_span;
        let mut where_clause = if self.eat_kw(Keyword::WHERE) {
            let expr = self.expr_collated()?;
            end = expr.span;
            Some(expr)
        } else {
            None
        };
        if let Some(outer) = &with_clause {
            where_clause.iter_mut().for_each(|e| give_ctes(e, outer));
        }

        let returning = self.returning_clause()?;
        if !returning.is_empty() {
            end = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map_or(end, |t| t.span);
        }

        Ok(Delete {
            returning,
            table,
            where_clause,
            span: join_span(start, end),
        })
    }

    /// `[ RETURNING result-column { "," result-column } ]`.
    fn returning_clause(&mut self) -> PResult<Vec<ResultColumn>> {
        if !self.eat_kw(Keyword::RETURNING) {
            return Ok(Vec::new());
        }
        let mut columns = vec![self.result_column()?];
        while self.eat_punct(&TokenKind::Comma) {
            columns.push(self.result_column()?);
        }
        Ok(columns)
    }

    fn conflict_action(&mut self) -> PResult<ConflictAction> {
        if self.eat_kw(Keyword::REPLACE) {
            Ok(ConflictAction::Replace)
        } else if self.eat_kw(Keyword::IGNORE) {
            Ok(ConflictAction::Ignore)
        } else if self.eat_kw(Keyword::ABORT) {
            Ok(ConflictAction::Abort)
        } else if self.eat_kw(Keyword::ROLLBACK) {
            Ok(ConflictAction::Rollback)
        } else if self.eat_kw(Keyword::FAIL) {
            Ok(ConflictAction::Fail)
        } else {
            self.invalid("expected REPLACE, IGNORE, ABORT, ROLLBACK, or FAIL after OR")
        }
    }

    fn value_row(&mut self) -> PResult<Vec<Expr>> {
        self.expect_punct(TokenKind::LParen, "'('")?;
        let list = self.expr_list()?;
        self.expect_punct(TokenKind::RParen, "')'")?;
        Ok(list)
    }

    /// `update-stmt` (grammar V3 block): `UPDATE [OR conflict-action]
    /// table-name SET assignment { "," assignment } [ WHERE expr ]`, where
    /// `assignment` is either `column-name "=" expr` or the tuple form
    /// `"(" column-name { "," column-name } ")" "=" "(" expr-list ")"`.
    pub(super) fn parse_update_stmt(&mut self) -> PResult<Update> {
        // #940: `WITH … UPDATE`; the CTEs feed the SET and WHERE subqueries.
        let with_clause = if self.at_kw(Keyword::WITH) {
            Some(self.parse_with_clause()?)
        } else {
            None
        };
        let update_kw = self.expect_kw(Keyword::UPDATE)?;
        let start = with_clause.as_ref().map_or(update_kw, |w| w.span);

        let or_action = if self.eat_kw(Keyword::OR) {
            Some(self.conflict_action()?)
        } else {
            None
        };

        let (table, _) = self.qualified_table_name()?;

        self.expect_kw(Keyword::SET)?;

        let mut assignments = self.assignment()?;
        while self.eat_punct(&TokenKind::Comma) {
            assignments.extend(self.assignment()?);
        }

        let from = if self.eat_kw(Keyword::FROM) {
            let from = self.parse_from_clause()?;
            if std::iter::once(&from.first)
                .chain(from.joins.iter().map(|join| &join.table))
                .any(|t| binds(t, &table))
            {
                return self.invalid("the target table may not appear in the FROM clause");
            }
            Some(from)
        } else {
            None
        };

        let mut where_clause = if self.eat_kw(Keyword::WHERE) {
            Some(self.expr_collated()?)
        } else {
            None
        };
        if let Some(from) = from {
            correlate_update_from(&mut assignments, &mut where_clause, &from);
        }
        if let Some(outer) = &with_clause {
            for assignment in &mut assignments {
                give_ctes(&mut assignment.value, outer);
            }
            where_clause.iter_mut().for_each(|e| give_ctes(e, outer));
        }

        let returning = self.returning_clause()?;
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map_or(start, |t| t.span);
        Ok(Update {
            returning,
            or_action,
            table,
            assignments,
            where_clause,
            span: join_span(start, end),
        })
    }

    /// One assignment "slot": `column-name "=" expr` (yields one
    /// [`Assignment`]), or the tuple form
    /// `"(" column-name { "," column-name } ")" "=" "(" expr-list ")"`,
    /// which requires a matching-arity parenthesized RHS expr-list (a
    /// scalar-subquery RHS is not yet supported) and expands into one
    /// [`Assignment`] per column, each paired with its RHS expr.
    fn assignment(&mut self) -> PResult<Vec<Assignment>> {
        if matches!(self.peek().kind, TokenKind::LParen) {
            self.advance();
            let mut columns = vec![self.identifier()?.0];
            while self.eat_punct(&TokenKind::Comma) {
                columns.push(self.identifier()?.0);
            }
            self.expect_punct(TokenKind::RParen, "')' to close column list")?;
            self.expect_punct(TokenKind::Eq, "'=' in tuple assignment")?;
            if !matches!(self.peek().kind, TokenKind::LParen) {
                return self.unsupported("tuple assignment RHS must be a parenthesized expr-list");
            }
            self.advance();
            if self.at_kw(Keyword::SELECT) {
                return self.unsupported("tuple assignment RHS subquery not yet supported");
            }
            let values = self.expr_list()?;
            self.expect_punct(TokenKind::RParen, "')' to close tuple assignment")?;
            if values.len() != columns.len() {
                return self.invalid("tuple assignment column/value count mismatch");
            }
            return Ok(columns
                .into_iter()
                .zip(values)
                .map(|(name, value)| Assignment {
                    columns: vec![name],
                    value,
                })
                .collect());
        }

        let (name, _) = self.identifier()?;
        self.expect_punct(TokenKind::Eq, "'=' in assignment")?;
        let value = self.expr_collated()?;
        Ok(vec![Assignment {
            columns: vec![name],
            value,
        }])
    }

    // ---- DDL: CREATE/DROP TABLE, CREATE/DROP INDEX -----------------------

    fn opt_if_not_exists(&mut self) -> PResult<bool> {
        if self.eat_kw(Keyword::IF) {
            self.expect_kw(Keyword::NOT)?;
            self.expect_kw(Keyword::EXISTS)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn opt_if_exists(&mut self) -> PResult<bool> {
        if self.eat_kw(Keyword::IF) {
            self.expect_kw(Keyword::EXISTS)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// SQLite treats `ROWID`/`STRICT` as contextual keywords (unreserved
    /// words, not `Keyword` tokens) — matched case-insensitively against a
    /// bare identifier.
    fn eat_contextual_kw(&mut self, word: &str) -> bool {
        if matches!(&self.peek().kind, TokenKind::Identifier(id) if id.eq_ignore_ascii_case(word)) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// `[schema-name "."] table-name` as the row engine names a table
    /// (#924, ADR 0043): `main.t` is `t`, any other `s.t` is `s.t`.
    fn qualified_table_name(&mut self) -> PResult<(String, Span)> {
        let (name, span) = self.schema_or_identifier()?;
        if !matches!(self.peek().kind, TokenKind::Dot) {
            return Ok((name, span));
        }
        self.advance();
        let (table, end) = self.identifier()?;
        Ok((qualified_name(&name, table), join_span(span, end)))
    }

    /// An identifier, or the keyword `temp` when a `.` follows: sqlite3's
    /// temp schema name (#924, ADR 0043).
    fn schema_or_identifier(&mut self) -> PResult<(String, Span)> {
        if self.at_kw(Keyword::TEMP) && matches!(self.peek_at(1).kind, TokenKind::Dot) {
            let span = self.expect_kw(Keyword::TEMP)?;
            return Ok(("temp".to_string(), span));
        }
        self.identifier()
    }

    /// `ATTACH [DATABASE] expr AS schema-name` (#924, ADR 0043).
    pub(super) fn parse_attach_stmt(&mut self) -> PResult<Attach> {
        let start = self.expect_kw(Keyword::ATTACH)?;
        self.eat_kw(Keyword::DATABASE);
        let file = self.expr()?;
        self.expect_kw(Keyword::AS)?;
        // `temp` is a keyword, and a name sqlite3 refuses as in use.
        if let Some(end) = self.opt_kw_span(Keyword::TEMP) {
            return Ok(Attach {
                file,
                name: "temp".to_string(),
                span: join_span(start, end),
            });
        }
        let (name, end) = self.identifier()?;
        Ok(Attach {
            file,
            name,
            span: join_span(start, end),
        })
    }

    /// `DETACH [DATABASE] schema-name` (#924, ADR 0043).
    pub(super) fn parse_detach_stmt(&mut self) -> PResult<Detach> {
        let start = self.expect_kw(Keyword::DETACH)?;
        self.eat_kw(Keyword::DATABASE);
        let (name, end) = self.identifier()?;
        Ok(Detach {
            name,
            span: join_span(start, end),
        })
    }

    /// Bails with `Unsupported` (schema-qualified names not yet supported)
    /// if a `.` follows, mirroring `table_ref`'s existing behavior.
    fn check_no_schema_qualifier(&mut self) -> PResult<()> {
        if matches!(self.peek().kind, TokenKind::Dot) {
            return self.unsupported("schema-qualified names not yet supported");
        }
        Ok(())
    }

    /// Bails with `Unsupported` if an `ON CONFLICT` resolution clause
    /// follows — real SQLite allows one after NOT NULL/PRIMARY KEY/UNIQUE,
    /// but representing it isn't in this ticket's scope.
    fn check_no_conflict_clause(&mut self) -> PResult<()> {
        if self.at_kw(Keyword::ON)
            && matches!(self.peek_at(1).kind, TokenKind::Keyword(Keyword::CONFLICT))
        {
            return self.unsupported("ON CONFLICT resolution clause not yet supported");
        }
        Ok(())
    }

    pub(super) fn parse_create_table_stmt(&mut self) -> PResult<CreateTable> {
        let start = self.expect_kw(Keyword::CREATE)?;
        if self.at_kw(Keyword::TEMP) || self.at_kw(Keyword::TEMPORARY) {
            return self.unsupported("CREATE TEMP/TEMPORARY TABLE not yet supported");
        }
        if self.at_kw(Keyword::VIRTUAL) {
            return self.unsupported("CREATE VIRTUAL TABLE not yet supported");
        }
        self.expect_kw(Keyword::TABLE)?;
        let if_not_exists = self.opt_if_not_exists()?;
        let (name, _) = self.identifier()?;
        self.check_no_schema_qualifier()?;
        if self.at_kw(Keyword::AS) {
            return self.unsupported("CREATE TABLE ... AS select-stmt not yet supported");
        }
        self.expect_punct(TokenKind::LParen, "'(' after table name")?;

        let mut columns = vec![self.column_def()?];
        let mut constraints = Vec::new();
        while self.eat_punct(&TokenKind::Comma) {
            if self.at_table_constraint_start() {
                constraints.push(self.table_constraint()?);
                while self.eat_punct(&TokenKind::Comma) {
                    constraints.push(self.table_constraint()?);
                }
                break;
            }
            columns.push(self.column_def()?);
        }
        let mut end = self.expect_punct(TokenKind::RParen, "')' to close column list")?;

        let mut without_rowid = false;
        let mut strict = false;
        if self.eat_kw(Keyword::WITHOUT) {
            if !self.eat_contextual_kw("ROWID") {
                return self.invalid("expected ROWID after WITHOUT");
            }
            end = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map_or(end, |t| t.span);
            without_rowid = true;
        } else if matches!(&self.peek().kind, TokenKind::Identifier(id) if id.eq_ignore_ascii_case("STRICT"))
        {
            end = self.advance_span();
            strict = true;
        }

        Ok(CreateTable {
            if_not_exists,
            name,
            columns,
            constraints,
            without_rowid,
            strict,
            span: join_span(start, end),
        })
    }

    fn at_table_constraint_start(&self) -> bool {
        self.at_kw(Keyword::CONSTRAINT)
            || self.at_kw(Keyword::PRIMARY)
            || self.at_kw(Keyword::UNIQUE)
            || self.at_kw(Keyword::CHECK)
            || self.at_kw(Keyword::FOREIGN)
    }

    fn column_def(&mut self) -> PResult<ColumnDef> {
        let (name, _) = self.identifier()?;
        let type_name = if matches!(self.peek().kind, TokenKind::Identifier(_)) {
            Some(self.type_name()?)
        } else {
            None
        };
        let mut constraints = Vec::new();
        while let Some(c) = self.opt_column_constraint()? {
            constraints.push(c);
        }
        Ok(ColumnDef {
            name,
            type_name,
            constraints,
        })
    }

    fn opt_column_constraint(&mut self) -> PResult<Option<ColumnConstraint>> {
        // #503: the constraint name is kept for `CHECK` (it is what the
        // violation message names); the other constraint kinds still
        // discard it.
        let name = if self.eat_kw(Keyword::CONSTRAINT) {
            Some(self.identifier()?.0)
        } else {
            None
        };
        if self.eat_kw(Keyword::NOT) {
            if self.at_kw(Keyword::DEFERRABLE) {
                let defer = self.deferrability(true)?;
                return Ok(Some(ColumnConstraint::Deferrable(defer)));
            }
            self.expect_punct(TokenKind::Null, "NULL")?;
            self.check_no_conflict_clause()?;
            return Ok(Some(ColumnConstraint::NotNull));
        }
        if self.at_kw(Keyword::DEFERRABLE) {
            let defer = self.deferrability(false)?;
            return Ok(Some(ColumnConstraint::Deferrable(defer)));
        }
        if matches!(self.peek().kind, TokenKind::Null) {
            return self.unsupported("bare NULL column constraint not yet supported");
        }
        if self.eat_kw(Keyword::PRIMARY) {
            self.expect_bareword_ci("KEY")?;
            let desc = if self.eat_kw(Keyword::ASC) {
                Some(false)
            } else if self.eat_kw(Keyword::DESC) {
                Some(true)
            } else {
                None
            };
            self.check_no_conflict_clause()?;
            let autoincrement = self.eat_kw(Keyword::AUTOINCREMENT);
            return Ok(Some(ColumnConstraint::PrimaryKey {
                desc,
                autoincrement,
            }));
        }
        if self.eat_kw(Keyword::UNIQUE) {
            self.check_no_conflict_clause()?;
            return Ok(Some(ColumnConstraint::Unique));
        }
        if self.eat_kw(Keyword::CHECK) {
            let (expr, body) = self.check_body()?;
            return Ok(Some(ColumnConstraint::Check { expr, name, body }));
        }
        if self.eat_kw(Keyword::DEFAULT) {
            return Ok(Some(ColumnConstraint::Default(self.default_value()?)));
        }
        if self.eat_kw(Keyword::COLLATE) {
            let (name, _) = self.identifier()?;
            return Ok(Some(ColumnConstraint::Collate(name)));
        }
        if self.at_kw(Keyword::REFERENCES) {
            let clause = self.foreign_key_clause()?;
            return Ok(Some(ColumnConstraint::References(clause)));
        }
        if self.at_kw(Keyword::GENERATED)
            || (self.at_kw(Keyword::AS) && matches!(self.peek_at(1).kind, TokenKind::LParen))
        {
            return self.unsupported("GENERATED ALWAYS AS not yet supported");
        }
        if name.is_some() {
            return self.invalid("expected column constraint after CONSTRAINT name");
        }
        Ok(None)
    }

    fn default_value(&mut self) -> PResult<DefaultValue> {
        if self.eat_punct(&TokenKind::LParen) {
            let expr = self.expr()?;
            self.expect_punct(TokenKind::RParen, "')' to close DEFAULT expression")?;
            return Ok(DefaultValue::Paren(expr));
        }
        if matches!(self.peek().kind, TokenKind::Plus | TokenKind::Minus) {
            let op = if matches!(self.peek().kind, TokenKind::Minus) {
                UnaryOp::Minus
            } else {
                UnaryOp::Plus
            };
            let start = self.advance_span();
            let inner = self.literal_value()?;
            let span = join_span(start, inner.span);
            return Ok(DefaultValue::Literal(Expr {
                kind: ExprKind::Unary {
                    op,
                    expr: Box::new(inner),
                },
                span,
            }));
        }
        Ok(DefaultValue::Literal(self.literal_value()?))
    }

    /// `literal-value` only (no columns, params, or general expressions) —
    /// the bare (non-parenthesized) form `DEFAULT` accepts.
    fn literal_value(&mut self) -> PResult<Expr> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Integer(v) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Integer(v)),
                    span: tok.span,
                })
            }
            TokenKind::Float(v, text) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Float(v, Some(text))),
                    span: tok.span,
                })
            }
            TokenKind::String(s) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Str(s)),
                    span: tok.span,
                })
            }
            TokenKind::Blob(b) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Blob(*b)),
                    span: tok.span,
                })
            }
            TokenKind::Null => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Null),
                    span: tok.span,
                })
            }
            TokenKind::True => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::True),
                    span: tok.span,
                })
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::False),
                    span: tok.span,
                })
            }
            TokenKind::Keyword(Keyword::CURRENT_TIME)
            | TokenKind::Keyword(Keyword::CURRENT_DATE)
            | TokenKind::Keyword(Keyword::CURRENT_TIMESTAMP) => {
                self.unsupported("CURRENT_TIME/CURRENT_DATE/CURRENT_TIMESTAMP not yet supported")
            }
            _ => self.invalid("expected literal value after DEFAULT"),
        }
    }

    /// `( expr )` after `CHECK`: the expression plus the span of the raw
    /// source between the two parentheses (#503). sqlite3 reports an
    /// unnamed CHECK by exactly that text, whitespace included, so the
    /// span is kept rather than a re-rendering of the expression; the
    /// DDL it indexes is `TableSchema::sql`.
    fn check_body(&mut self) -> PResult<(Expr, Span)> {
        let open = self.expect_punct(TokenKind::LParen, "'(' after CHECK")?;
        let expr = self.expr()?;
        let close = self.expect_punct(TokenKind::RParen, "')' to close CHECK")?;
        let start = open.offset.saturating_add(open.len);
        let body = Span {
            line: open.line,
            column: open.column.saturating_add(open.len),
            offset: start,
            len: close.offset.saturating_sub(start),
        };
        Ok((expr, body))
    }

    fn table_constraint(&mut self) -> PResult<TableConstraint> {
        let name = if self.eat_kw(Keyword::CONSTRAINT) {
            Some(self.identifier()?.0)
        } else {
            None
        };
        if self.eat_kw(Keyword::PRIMARY) {
            self.expect_bareword_ci("KEY")?;
            let cols = self.indexed_column_list()?;
            self.check_no_conflict_clause()?;
            return Ok(TableConstraint::PrimaryKey(cols));
        }
        if self.eat_kw(Keyword::UNIQUE) {
            let cols = self.indexed_column_list()?;
            self.check_no_conflict_clause()?;
            return Ok(TableConstraint::Unique(cols));
        }
        if self.eat_kw(Keyword::CHECK) {
            let (expr, body) = self.check_body()?;
            return Ok(TableConstraint::Check { expr, name, body });
        }
        if self.eat_kw(Keyword::FOREIGN) {
            self.expect_bareword_ci("KEY")?;
            let columns = self.column_name_list()?;
            let clause = self.foreign_key_clause()?;
            return Ok(TableConstraint::ForeignKey { columns, clause });
        }
        self.invalid("expected PRIMARY KEY, UNIQUE, CHECK, or FOREIGN KEY table constraint")
    }

    /// `( column-name [, ...] )`: bare names, no `COLLATE` or `ASC`/`DESC`.
    fn column_name_list(&mut self) -> PResult<Vec<String>> {
        self.expect_punct(TokenKind::LParen, "'(' before column names")?;
        let mut names = vec![self.identifier()?.0];
        while self.eat_punct(&TokenKind::Comma) {
            names.push(self.identifier()?.0);
        }
        self.expect_punct(TokenKind::RParen, "')' to close column list")?;
        Ok(names)
    }

    /// `REFERENCES parent[(columns)]`, then `ON`/`MATCH` arguments in any
    /// order (the last of a kind wins), then an optional defer clause.
    fn foreign_key_clause(&mut self) -> PResult<ForeignKeyClause> {
        self.expect_kw(Keyword::REFERENCES)?;
        let (table, _) = self.identifier()?;
        self.check_no_schema_qualifier()?;
        let columns = if self.peek().kind == TokenKind::LParen {
            self.column_name_list()?
        } else {
            Vec::new()
        };
        let mut clause = ForeignKeyClause {
            table,
            columns,
            on_delete: None,
            on_update: None,
            match_name: None,
            deferrable: None,
        };
        loop {
            if self.eat_kw(Keyword::ON) {
                if self.eat_kw(Keyword::DELETE) {
                    clause.on_delete = Some(self.foreign_key_action()?);
                } else if self.eat_kw(Keyword::UPDATE) {
                    clause.on_update = Some(self.foreign_key_action()?);
                } else if self.eat_kw(Keyword::INSERT) {
                    // sqlite3 accepts and discards `ON INSERT`.
                    self.foreign_key_action()?;
                } else {
                    return self.invalid("expected DELETE, UPDATE or INSERT after ON");
                }
            } else if self.eat_kw(Keyword::MATCH) {
                clause.match_name = Some(self.match_name()?);
            } else {
                break;
            }
        }
        // `NOT` alone starts `NOT NULL`, which belongs to the column.
        let not = self.at_kw(Keyword::NOT)
            && matches!(
                self.peek_at(1).kind,
                TokenKind::Keyword(Keyword::DEFERRABLE)
            );
        if not {
            self.advance();
        }
        if not || self.at_kw(Keyword::DEFERRABLE) {
            clause.deferrable = Some(self.deferrability(not)?);
        }
        Ok(clause)
    }

    fn foreign_key_action(&mut self) -> PResult<ForeignKeyAction> {
        if self.eat_kw(Keyword::CASCADE) {
            return Ok(ForeignKeyAction::Cascade);
        }
        if self.eat_kw(Keyword::RESTRICT) {
            return Ok(ForeignKeyAction::Restrict);
        }
        if self.eat_kw(Keyword::NO) {
            self.expect_kw(Keyword::ACTION)?;
            return Ok(ForeignKeyAction::NoAction);
        }
        self.expect_kw(Keyword::SET)?;
        if self.eat_kw(Keyword::DEFAULT) {
            return Ok(ForeignKeyAction::SetDefault);
        }
        self.expect_punct(TokenKind::Null, "NULL or DEFAULT after SET")?;
        Ok(ForeignKeyAction::SetNull)
    }

    fn match_name(&mut self) -> PResult<String> {
        if let TokenKind::Keyword(keyword) = self.peek().kind {
            self.advance();
            return Ok(format!("{keyword:?}"));
        }
        Ok(self.identifier()?.0)
    }

    /// `DEFERRABLE [INITIALLY DEFERRED|IMMEDIATE]`; the caller has consumed
    /// any leading `NOT`.
    fn deferrability(&mut self, not: bool) -> PResult<Deferrability> {
        self.expect_kw(Keyword::DEFERRABLE)?;
        let initially_deferred = if self.eat_kw(Keyword::INITIALLY) {
            if self.eat_kw(Keyword::DEFERRED) {
                Some(true)
            } else {
                self.expect_kw(Keyword::IMMEDIATE)?;
                Some(false)
            }
        } else {
            None
        };
        Ok(Deferrability {
            not,
            initially_deferred,
        })
    }

    fn indexed_column_list(&mut self) -> PResult<Vec<IndexedColumn>> {
        self.expect_punct(TokenKind::LParen, "'(' after PRIMARY KEY/UNIQUE")?;
        let mut cols = vec![self.indexed_column()?];
        while self.eat_punct(&TokenKind::Comma) {
            cols.push(self.indexed_column()?);
        }
        self.expect_punct(TokenKind::RParen, "')' to close column list")?;
        Ok(cols)
    }

    fn indexed_column(&mut self) -> PResult<IndexedColumn> {
        let expr = self.expr_collated()?;
        let desc = if self.eat_kw(Keyword::ASC) {
            Some(false)
        } else if self.eat_kw(Keyword::DESC) {
            Some(true)
        } else {
            None
        };
        Ok(IndexedColumn { expr, desc })
    }

    pub(super) fn parse_create_index_stmt(&mut self) -> PResult<CreateIndex> {
        let start = self.expect_kw(Keyword::CREATE)?;
        let unique = self.eat_kw(Keyword::UNIQUE);
        self.expect_kw(Keyword::INDEX)?;
        let if_not_exists = self.opt_if_not_exists()?;
        let (name, _) = self.identifier()?;
        self.check_no_schema_qualifier()?;
        self.expect_kw(Keyword::ON)?;
        let (table, _) = self.identifier()?;
        self.check_no_schema_qualifier()?;
        let columns = self.indexed_column_list()?;
        let mut end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map_or(start, |t| t.span);
        let where_clause = if self.eat_kw(Keyword::WHERE) {
            let expr = self.expr()?;
            end = expr.span;
            Some(expr)
        } else {
            None
        };
        Ok(CreateIndex {
            unique,
            if_not_exists,
            name,
            table,
            columns,
            where_clause,
            span: join_span(start, end),
        })
    }

    /// `create_view_stmt` (#379, grammar V6): `CREATE VIEW view_name
    /// ['(' column_list ')'] AS select_stmt`.
    pub(super) fn parse_create_view_stmt(&mut self) -> PResult<CreateView> {
        let start = self.expect_kw(Keyword::CREATE)?;
        if self.at_kw(Keyword::TEMP) || self.at_kw(Keyword::TEMPORARY) {
            return self.unsupported("CREATE TEMP/TEMPORARY VIEW not yet supported");
        }
        self.expect_kw(Keyword::VIEW)?;
        let if_not_exists = self.opt_if_not_exists()?;
        let (name, _) = self.identifier()?;
        self.check_no_schema_qualifier()?;

        let columns = if self.eat_punct(&TokenKind::LParen) {
            let mut cols = vec![self.identifier()?.0];
            while self.eat_punct(&TokenKind::Comma) {
                cols.push(self.identifier()?.0);
            }
            self.expect_punct(TokenKind::RParen, "')'")?;
            Some(cols)
        } else {
            None
        };

        self.expect_kw(Keyword::AS)?;
        let body_start = self.pos;
        self.foreign_schema = None;
        let query = self.parse_select_stmt()?;
        let end = query.span;
        // sqlite3: a view may only read the `main` database (#946).
        if let Some(schema) = self.foreign_schema.take() {
            return Err(ParseFail::Invalid {
                message: format!("view {name} cannot reference objects in database {schema}"),
                span: end,
            });
        }
        // A view has no bind step, so sqlite3 refuses a parameter in its
        // body (#650).
        let has_param = self
            .tokens
            .get(body_start..self.pos)
            .is_some_and(|body| body.iter().any(|t| matches!(t.kind, TokenKind::Param(_))));
        if has_param {
            return Err(ParseFail::Invalid {
                message: "parameters are not allowed in views".into(),
                span: end,
            });
        }

        Ok(CreateView {
            if_not_exists,
            name,
            columns,
            query: Box::new(query),
            span: join_span(start, end),
        })
    }

    /// `drop_view_stmt` (#379, grammar V6): `DROP VIEW [IF EXISTS]
    /// view_name`.
    pub(super) fn parse_drop_view_stmt(&mut self) -> PResult<DropView> {
        let start = self.expect_kw(Keyword::DROP)?;
        self.expect_kw(Keyword::VIEW)?;
        let if_exists = self.opt_if_exists()?;
        let (name, end) = self.identifier()?;
        self.check_no_schema_qualifier()?;
        Ok(DropView {
            if_exists,
            name,
            span: join_span(start, end),
        })
    }

    pub(super) fn parse_drop_table_stmt(&mut self) -> PResult<DropTable> {
        let start = self.expect_kw(Keyword::DROP)?;
        self.expect_kw(Keyword::TABLE)?;
        let if_exists = self.opt_if_exists()?;
        let (name, end) = self.identifier()?;
        self.check_no_schema_qualifier()?;
        Ok(DropTable {
            if_exists,
            name,
            span: join_span(start, end),
        })
    }

    pub(super) fn parse_drop_index_stmt(&mut self) -> PResult<DropIndex> {
        let start = self.expect_kw(Keyword::DROP)?;
        self.expect_kw(Keyword::INDEX)?;
        let if_exists = self.opt_if_exists()?;
        let (name, end) = self.identifier()?;
        self.check_no_schema_qualifier()?;
        Ok(DropIndex {
            if_exists,
            name,
            span: join_span(start, end),
        })
    }

    /// `begin-stmt` (#356, grammar V5): `BEGIN [DEFERRED|IMMEDIATE|EXCLUSIVE]
    /// [TRANSACTION]`.
    pub(super) fn parse_begin_stmt(&mut self) -> PResult<Begin> {
        let start = self.expect_kw(Keyword::BEGIN)?;
        let mut end = start;
        let mode = if let Some(span) = self.opt_kw_span(Keyword::DEFERRED) {
            end = span;
            Some(TransactionMode::Deferred)
        } else if let Some(span) = self.opt_kw_span(Keyword::IMMEDIATE) {
            end = span;
            Some(TransactionMode::Immediate)
        } else if let Some(span) = self.opt_kw_span(Keyword::EXCLUSIVE) {
            end = span;
            Some(TransactionMode::Exclusive)
        } else {
            None
        };
        if let Some(span) = self.opt_kw_span(Keyword::TRANSACTION) {
            end = span;
        }
        Ok(Begin {
            mode,
            span: join_span(start, end),
        })
    }

    /// `commit-stmt` (#356, grammar V5): `(COMMIT|END) [TRANSACTION]`.
    pub(super) fn parse_commit_stmt(&mut self) -> PResult<Commit> {
        let mut span = if self.at_kw(Keyword::COMMIT) {
            self.expect_kw(Keyword::COMMIT)?
        } else {
            self.expect_kw(Keyword::END)?
        };
        if let Some(end) = self.opt_kw_span(Keyword::TRANSACTION) {
            span = join_span(span, end);
        }
        Ok(Commit { span })
    }

    /// `rollback-stmt` (#356, grammar V5): `ROLLBACK [TRANSACTION]`.
    ///
    /// `ROLLBACK ... TO SAVEPOINT ...` is out of scope here (tracked
    /// separately for the SAVEPOINT/RELEASE follow-up).
    pub(super) fn parse_rollback_stmt(&mut self) -> PResult<Rollback> {
        let mut span = self.expect_kw(Keyword::ROLLBACK)?;
        if let Some(end) = self.opt_kw_span(Keyword::TRANSACTION) {
            span = join_span(span, end);
        }
        Ok(Rollback { span })
    }

    /// Consumes `kw` if present, returning its span.
    fn opt_kw_span(&mut self, kw: Keyword) -> Option<Span> {
        if self.at_kw(kw) {
            Some(self.advance_span())
        } else {
            None
        }
    }

    /// `pragma-stmt` (#388 `journal_mode`, #540/#541 `integrity_check`/
    /// `quick_check` grammar V6/V7 carve-outs). `PRAGMA` pragma names are
    /// identifiers in real SQLite (not a fixed keyword list), so the name
    /// is read via `identifier()` like any other name; any other pragma
    /// name, or any other value for `journal_mode`, parses far enough to
    /// report a clean `Unsupported` rather than a hard parse error --
    /// mirrors `parse_with_clause`'s `WITH RECURSIVE` precedent. General
    /// PRAGMA support stays deferred to V7 (grammar file's Future
    /// blocks).
    pub(super) fn parse_pragma_stmt(&mut self) -> PResult<Pragma> {
        let start = self.expect_kw(Keyword::PRAGMA)?;
        let (name, name_span) = self.identifier()?;
        if name.eq_ignore_ascii_case("integrity_check") || name.eq_ignore_ascii_case("quick_check")
        {
            let quick = name.eq_ignore_ascii_case("quick_check");
            // The `PRAGMA integrity_check(N)`/schema-qualified forms are
            // real SQLite syntax but stay out of this narrow carve-out --
            // only the bare query form is accepted.
            if self.eat_punct(&TokenKind::LParen) {
                return self.unsupported("PRAGMA integrity_check(N) form not yet supported");
            }
            return Ok(Pragma::IntegrityCheck {
                quick,
                span: join_span(start, name_span),
            });
        }
        if name.eq_ignore_ascii_case("synchronous") {
            // Unlike `journal_mode`, the bare query form (no `=`) *is*
            // implemented (#645) -- it reports the connection's current
            // level rather than changing it.
            if !self.eat_punct(&TokenKind::Eq) {
                return Ok(Pragma::Synchronous {
                    level: None,
                    span: join_span(start, name_span),
                });
            }
            let (level, end) = self.pragma_synchronous_value()?;
            return Ok(Pragma::Synchronous {
                level: Some(level),
                span: join_span(start, end),
            });
        }
        if name.eq_ignore_ascii_case("wal_autocheckpoint") {
            return self.parse_wal_autocheckpoint(start, name_span);
        }
        if name.eq_ignore_ascii_case("wal_checkpoint") {
            return self.parse_wal_checkpoint(start, name_span);
        }
        if name.eq_ignore_ascii_case("foreign_keys") {
            let (value, span) = self.parse_boolean_pragma(start, name_span)?;
            return Ok(Pragma::ForeignKeys { value, span });
        }
        if name.eq_ignore_ascii_case("defer_foreign_keys") {
            let (value, span) = self.parse_boolean_pragma(start, name_span)?;
            return Ok(Pragma::DeferForeignKeys { value, span });
        }
        if name.eq_ignore_ascii_case("foreign_key_list") {
            return self.parse_foreign_key_list_pragma(start);
        }
        if name.eq_ignore_ascii_case("foreign_key_check") {
            return self.parse_foreign_key_check_pragma(start, name_span);
        }
        if !name.eq_ignore_ascii_case("journal_mode") {
            return self.unsupported(format!("pragma {name:?} not yet supported"));
        }
        // The bare `PRAGMA journal_mode` query form (no `=`) is real
        // SQLite syntax (queries the current mode) but stays out of this
        // narrow carve-out -- `Unsupported`, not `Invalid`, since it's
        // syntactically valid SQL this parser just doesn't implement.
        if !self.eat_punct(&TokenKind::Eq) {
            return self.unsupported("PRAGMA journal_mode query form (no '=') not yet supported");
        }
        let (journal_mode, end) = self.pragma_journal_mode_value()?;
        Ok(Pragma::JournalMode {
            journal_mode,
            span: join_span(start, end),
        })
    }

    /// An on/off pragma, bare or with `= value` / `(value)` (#1065), the
    /// value one of `ON`/`OFF`/`TRUE`/`FALSE`/`YES`/`NO`/`1`/`0`; the value
    /// and the statement's span.
    fn parse_boolean_pragma(
        &mut self,
        start: Span,
        name_span: Span,
    ) -> PResult<(Option<bool>, Span)> {
        let paren = self.eat_punct(&TokenKind::LParen);
        if !paren && !self.eat_punct(&TokenKind::Eq) {
            return Ok((None, join_span(start, name_span)));
        }
        let value = match self.peek().kind.clone() {
            TokenKind::Keyword(Keyword::ON) | TokenKind::True | TokenKind::Integer(1) => true,
            TokenKind::Keyword(Keyword::NO) | TokenKind::False | TokenKind::Integer(0) => false,
            TokenKind::Identifier(text) if text.eq_ignore_ascii_case("yes") => true,
            TokenKind::Identifier(text) if text.eq_ignore_ascii_case("off") => false,
            _ => return self.unsupported("unsupported value for an on/off pragma"),
        };
        let mut end = self.advance_span();
        if paren {
            end = self.expect_punct(TokenKind::RParen, "')'")?;
        }
        Ok((Some(value), join_span(start, end)))
    }

    /// `foreign_key_list(table)` or `foreign_key_list = table` (#1065).
    fn parse_foreign_key_list_pragma(&mut self, start: Span) -> PResult<Pragma> {
        let paren = self.eat_punct(&TokenKind::LParen);
        if !paren && !self.eat_punct(&TokenKind::Eq) {
            return self.unsupported("PRAGMA foreign_key_list needs a table name");
        }
        let (table, mut end) = self.identifier()?;
        if paren {
            end = self.expect_punct(TokenKind::RParen, "')'")?;
        }
        Ok(Pragma::ForeignKeyList {
            table,
            span: join_span(start, end),
        })
    }

    /// `foreign_key_check`, bare or with `= table` / `(table)` (#1065).
    fn parse_foreign_key_check_pragma(&mut self, start: Span, name_span: Span) -> PResult<Pragma> {
        let paren = self.eat_punct(&TokenKind::LParen);
        if !paren && !self.eat_punct(&TokenKind::Eq) {
            return Ok(Pragma::ForeignKeyCheck {
                table: None,
                span: join_span(start, name_span),
            });
        }
        let (table, mut end) = self.identifier()?;
        if paren {
            end = self.expect_punct(TokenKind::RParen, "')'")?;
        }
        Ok(Pragma::ForeignKeyCheck {
            table: Some(table),
            span: join_span(start, end),
        })
    }

    /// `wal_autocheckpoint`, bare or with `= N` / `(N)` (#896); `N` may be
    /// negative (disables automatic checkpoints, like `0`).
    fn parse_wal_autocheckpoint(&mut self, start: Span, name_span: Span) -> PResult<Pragma> {
        let paren = self.eat_punct(&TokenKind::LParen);
        if !paren {
            // No argument at all: the query / default form.
            if !self.eat_punct(&TokenKind::Eq) {
                return Ok(Pragma::WalAutocheckpoint {
                    frames: None,
                    span: join_span(start, name_span),
                });
            }
        }
        let negative = self.eat_punct(&TokenKind::Minus);
        let TokenKind::Integer(n) = self.peek().kind.clone() else {
            return self.unsupported("wal_autocheckpoint takes an integer");
        };
        let mut end = self.advance_span();
        if paren {
            end = self.expect_punct(TokenKind::RParen, "')'")?;
        }
        let n = if negative { n.saturating_neg() } else { n };
        let frames = i32::try_from(n).unwrap_or(if negative { i32::MIN } else { i32::MAX });
        Ok(Pragma::WalAutocheckpoint {
            frames: Some(frames),
            span: join_span(start, end),
        })
    }

    /// `wal_checkpoint`, bare or with `(mode)` / `= mode` (#896).
    fn parse_wal_checkpoint(&mut self, start: Span, name_span: Span) -> PResult<Pragma> {
        let paren = self.eat_punct(&TokenKind::LParen);
        if !paren {
            // No argument at all: the query / default form.
            if !self.eat_punct(&TokenKind::Eq) {
                return Ok(Pragma::WalCheckpoint {
                    mode: PragmaCheckpointMode::Passive,
                    span: join_span(start, name_span),
                });
            }
        }
        let mode = match self.peek().kind.clone() {
            TokenKind::Identifier(text) if text.eq_ignore_ascii_case("passive") => {
                PragmaCheckpointMode::Passive
            }
            TokenKind::Identifier(text) if text.eq_ignore_ascii_case("restart") => {
                PragmaCheckpointMode::Restart
            }
            TokenKind::Identifier(text) if text.eq_ignore_ascii_case("truncate") => {
                PragmaCheckpointMode::Truncate
            }
            // `FULL` is a reserved keyword, see `pragma_synchronous_value`.
            TokenKind::Keyword(Keyword::FULL) => PragmaCheckpointMode::Full,
            _ => {
                return self
                    .unsupported("wal_checkpoint mode must be PASSIVE, FULL, RESTART or TRUNCATE")
            }
        };
        let mut end = self.advance_span();
        if paren {
            end = self.expect_punct(TokenKind::RParen, "')'")?;
        }
        Ok(Pragma::WalCheckpoint {
            mode,
            span: join_span(start, end),
        })
    }

    /// `WAL`/`DELETE` only (#388). `DELETE` is a reserved keyword
    /// (`Keyword::DELETE`), not an identifier -- mirrors parse.y's own
    /// `nmnum` production (parse.y:1723), which folds `DELETE` in as a
    /// bare-keyword pragma value alongside a plain `nm` (identifier)
    /// value like `WAL` -- so it needs its own match arm here rather
    /// than falling out of a single `identifier()` call.
    fn pragma_journal_mode_value(&mut self) -> PResult<(PragmaJournalMode, Span)> {
        match self.peek().kind.clone() {
            TokenKind::Identifier(text) if text.eq_ignore_ascii_case("wal") => {
                let span = self.advance_span();
                Ok((PragmaJournalMode::Wal, span))
            }
            TokenKind::Keyword(Keyword::DELETE) => {
                let span = self.advance_span();
                Ok((PragmaJournalMode::Delete, span))
            }
            _ => self.unsupported("unsupported journal_mode value (only WAL/DELETE are supported)"),
        }
    }

    /// `OFF`/`NORMAL`/`FULL` (case-insensitive identifiers) or the
    /// equivalent `0`/`1`/`2` integer literal (#645). Stock SQLite also
    /// accepts `EXTRA`, `ON`/boolean aliases, and out-of-range integers
    /// (with its own legacy masking quirks) -- all deferred, same as
    /// `journal_mode`'s own narrower-than-stock carve-out.
    fn pragma_synchronous_value(&mut self) -> PResult<(PragmaSynchronous, Span)> {
        match self.peek().kind.clone() {
            TokenKind::Identifier(text) if text.eq_ignore_ascii_case("off") => {
                Ok((PragmaSynchronous::Off, self.advance_span()))
            }
            TokenKind::Identifier(text) if text.eq_ignore_ascii_case("normal") => {
                Ok((PragmaSynchronous::Normal, self.advance_span()))
            }
            // `FULL` is a reserved keyword (used in `FULL [OUTER] JOIN`),
            // never tokenized as a plain identifier -- same reason
            // `journal_mode`'s `DELETE` value needs its own keyword
            // match arm rather than falling out of `identifier()`.
            TokenKind::Keyword(Keyword::FULL) => Ok((PragmaSynchronous::Full, self.advance_span())),
            TokenKind::Integer(0) => Ok((PragmaSynchronous::Off, self.advance_span())),
            TokenKind::Integer(1) => Ok((PragmaSynchronous::Normal, self.advance_span())),
            TokenKind::Integer(2) => Ok((PragmaSynchronous::Full, self.advance_span())),
            _ => self.unsupported(
                "unsupported synchronous value (only OFF/NORMAL/FULL/0/1/2 are supported)",
            ),
        }
    }

    /// `analyze-stmt` (#461, grammar V7 carve-out): `ANALYZE` or `ANALYZE
    /// table-name`. Only a single bare identifier (a table name) is
    /// accepted; a qualified `schema-name.table-name` form parses far
    /// enough to report a clean `Unsupported` rather than a hard parse
    /// error, mirroring `parse_pragma_stmt`'s precedent (#388) for a
    /// narrow MVP carve-out of otherwise-valid SQL. Whether a bare name
    /// names a table or an index is a catalog question, not a grammar
    /// one, so it's resolved later by the codegen dispatch layer, not
    /// here.
    pub(super) fn parse_analyze_stmt(&mut self) -> PResult<Analyze> {
        let start = self.expect_kw(Keyword::ANALYZE)?;
        let mut end = start;
        let target = if matches!(self.peek().kind, TokenKind::Identifier(_)) {
            let (name, span) = self.identifier()?;
            end = span;
            if self.eat_punct(&TokenKind::Dot) {
                return self.unsupported("ANALYZE schema-name.table-name not yet supported");
            }
            Some(name)
        } else {
            None
        };
        Ok(Analyze {
            target,
            span: join_span(start, end),
        })
    }

    /// `explain-stmt` (#243, grammar V4; widened by #524): `EXPLAIN
    /// [QUERY PLAN] (select-stmt | update-stmt | delete-stmt)`. Any
    /// other statement kind is `Unsupported` rather than silently
    /// accepted. Bare `EXPLAIN` (#538) and `EXPLAIN QUERY PLAN` share
    /// this same parse; the caller distinguishes them via `query_plan`
    /// and renders bare `EXPLAIN` as an opcode/bytecode listing (spec
    /// 009 Requirement 10) rather than a query-plan summary — #524
    /// widened the accepted body to `UPDATE`/`DELETE` so that opcode
    /// dump is diagnosable for write statements too; `query_plan: true`
    /// over a non-`SELECT` body is still meaningless (no join-planner
    /// EQP for a write statement) and is left for the caller to reject.
    pub(super) fn parse_explain_stmt(&mut self) -> PResult<Explain> {
        self.expect_kw(Keyword::EXPLAIN)?;
        let query_plan = if self.eat_kw(Keyword::QUERY) {
            self.expect_kw(Keyword::PLAN)?;
            true
        } else {
            false
        };
        let body = if self.at_kw(Keyword::UPDATE) {
            ExplainBody::Update(Box::new(self.parse_update_stmt()?))
        } else if self.at_kw(Keyword::DELETE) {
            ExplainBody::Delete(Box::new(self.parse_delete_stmt()?))
        } else {
            ExplainBody::Select(Box::new(self.parse_select_stmt()?))
        };
        Ok(Explain { query_plan, body })
    }

    fn select_stmt_body(&mut self) -> PResult<Select> {
        let with_clause = if self.at_kw(Keyword::WITH) {
            Some(self.parse_with_clause()?)
        } else {
            None
        };
        if self.at_kw(Keyword::VALUES) {
            let values = self.values_select()?;
            let mut select = one_operand(values);
            select.with_clause = with_clause;
            // #1112: a trailing ORDER BY / LIMIT belongs to the last arm,
            // which must be a SELECT, as in sqlite3's grammar.
            let last = self.compound_arms(&mut select.compound)?;
            if last == LastArm::Select && !select.compound.is_empty() {
                select.order_by = self.order_by_clause()?;
                select.limit = self.limit_clause()?;
            }
            return Ok(select);
        }
        // A `WITH` clause can also introduce `INSERT`/`UPDATE`/`DELETE`
        // (a CTE feeding a data-modifying statement) in real SQLite —
        // recognized syntax this grammar slice doesn't parse, so it's
        // surfaced as `Unsupported` rather than falling through to the
        // generic `SELECT` expectation below, which would misreport it
        // as malformed SQL.
        if with_clause.is_some()
            && (self.at_kw(Keyword::INSERT)
                || self.at_kw(Keyword::UPDATE)
                || self.at_kw(Keyword::DELETE))
        {
            return self.unsupported("WITH ... INSERT/UPDATE/DELETE not yet supported");
        }
        let select_start = self.expect_kw(Keyword::SELECT)?;
        let start = with_clause.as_ref().map_or(select_start, |w| w.span);

        let distinct = if self.eat_kw(Keyword::DISTINCT) {
            Some(Distinctness::Distinct)
        } else if self.eat_kw(Keyword::ALL) {
            Some(Distinctness::All)
        } else {
            None
        };

        let mut columns = vec![self.result_column()?];
        while self.eat_punct(&TokenKind::Comma) {
            columns.push(self.result_column()?);
        }

        let from = if self.eat_kw(Keyword::FROM) {
            Some(self.parse_from_clause()?)
        } else {
            None
        };

        let where_clause = if self.eat_kw(Keyword::WHERE) {
            Some(self.expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        let mut having = None;
        if self.eat_kw(Keyword::GROUP) {
            self.expect_kw(Keyword::BY)?;
            group_by.push(self.expr_collated()?);
            while self.eat_punct(&TokenKind::Comma) {
                group_by.push(self.expr_collated()?);
            }
            if self.eat_kw(Keyword::HAVING) {
                having = Some(self.expr_collated()?);
            }
        } else if self.eat_kw(Keyword::HAVING) {
            // #287: HAVING with no GROUP BY filters the single
            // implicit whole-table group's aggregate result — accepted
            // at the grammar level now that codegen supports it.
            having = Some(self.expr_collated()?);
        }
        self.window_clause()?;

        let mut compound = Vec::new();
        let (order_by, limit) = if self.compound_arms(&mut compound)? == LastArm::Values {
            (Vec::new(), None)
        } else {
            (self.order_by_clause()?, self.limit_clause()?)
        };

        let scope = self.parse_scope_clause()?;

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map_or(start, |t| t.span);
        Ok(Select {
            with_clause,
            distinct,
            columns,
            from,
            where_clause,
            group_by,
            having,
            compound,
            order_by,
            limit,
            scope,
            recursion: None,
            span: join_span(start, end),
        })
    }

    /// `ORDER BY <term> { , <term> }`, empty when absent.
    fn order_by_clause(&mut self) -> PResult<Vec<OrderingTerm>> {
        let mut order_by = Vec::new();
        if self.eat_kw(Keyword::ORDER) {
            self.expect_kw(Keyword::BY)?;
            order_by.push(self.ordering_term()?);
            while self.eat_punct(&TokenKind::Comma) {
                order_by.push(self.ordering_term()?);
            }
        }
        Ok(order_by)
    }

    /// `LIMIT <n> [OFFSET <m>]` or `LIMIT <m>, <n>`.
    fn limit_clause(&mut self) -> PResult<Option<Limit>> {
        if !self.eat_kw(Keyword::LIMIT) {
            return Ok(None);
        }
        let first = self.expr_collated()?;
        let offset_first = self.eat_punct(&TokenKind::Comma);
        let second = if offset_first || self.eat_kw(Keyword::OFFSET) {
            Some(self.expr_collated()?)
        } else {
            None
        };
        // `LIMIT a, b` is `LIMIT b OFFSET a`.
        Ok(Some(match second {
            Some(limit) if offset_first => Limit {
                limit,
                offset: Some(first),
            },
            offset => Limit {
                limit: first,
                offset,
            },
        }))
    }

    /// `SINCE <bound> | UNTIL <bound> | SINCE <bound> UNTIL <bound>`
    /// (ADR 0018 §Scope and retention) — a stream-only trailing clause,
    /// parsed here so it shares one grammar/AST with every other engine
    /// (ADR 0002); `row`/`batch` planners reject a `Select` carrying one
    /// rather than this grammar recognizing less.
    fn parse_scope_clause(&mut self) -> PResult<Option<ScopeClause>> {
        let since = if self.eat_kw(Keyword::SINCE) {
            Some(self.scope_bound()?)
        } else {
            None
        };
        let until = if self.eat_kw(Keyword::UNTIL) {
            Some(self.scope_bound()?)
        } else {
            None
        };
        Ok(if since.is_none() && until.is_none() {
            None
        } else {
            Some(ScopeClause { since, until })
        })
    }

    /// `<amount> <unit>`, e.g. `1h`, `100000 lines`, `256mb` — a bareword
    /// unit (#71-style: not a reserved keyword, so `lines`/`hours` stay
    /// usable as Tier-3 log field names everywhere else).
    fn scope_bound(&mut self) -> PResult<ScopeBound> {
        let start = self.peek().span;
        let amount = match self.peek().kind.clone() {
            TokenKind::Integer(n) if n >= 0 => {
                self.advance();
                u64::try_from(n).unwrap_or(0)
            }
            other => {
                return Err(ParseFail::Invalid {
                    message: format!("expected a non-negative integer, found {other:?}"),
                    span: start,
                });
            }
        };
        let unit_tok = self.peek().clone();
        let (unit, multiplier) = match &unit_tok.kind {
            TokenKind::Identifier(name) => match_scope_unit(name).ok_or_else(|| {
                ParseFail::Invalid {
                    message: format!(
                        "unknown SINCE/UNTIL unit '{name}' (expected s/sec/seconds, m/min/minutes, h/hour/hours, d/day/days, lines, or b/kb/mb/gb/bytes)"
                    ),
                    span: unit_tok.span,
                }
            })?,
            other => {
                return Err(ParseFail::Invalid {
                    message: format!("expected a SINCE/UNTIL unit, found {other:?}"),
                    span: unit_tok.span,
                });
            }
        };
        self.advance();
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map_or(unit_tok.span, |t| t.span);
        Ok(ScopeBound {
            amount: amount.saturating_mul(multiplier),
            unit,
            span: join_span(start, end),
        })
    }

    /// `with-clause` (#375, grammar V6): `WITH cte { , cte }`, where each
    /// `cte` is `cte_name [(col, ...)] AS (select-stmt)`. `WITH
    /// RECURSIVE` is not yet supported — only the non-recursive form.
    fn parse_with_clause(&mut self) -> PResult<WithClause> {
        let start = self.expect_kw(Keyword::WITH)?;
        // `WITH recursive AS (…)` names a CTE `recursive`.
        let recursive = self.at_kw(Keyword::RECURSIVE)
            && !matches!(
                self.peek_at(1).kind,
                TokenKind::Keyword(Keyword::AS) | TokenKind::LParen
            );
        if recursive {
            self.expect_kw(Keyword::RECURSIVE)?;
        }
        let mut ctes = vec![self.parse_common_table_expr()?];
        while self.eat_punct(&TokenKind::Comma) {
            ctes.push(self.parse_common_table_expr()?);
        }
        let end = ctes.last().map_or(start, |cte| cte.span);
        Ok(WithClause {
            recursive,
            ctes,
            span: join_span(start, end),
        })
    }

    /// `cte_name [(col, ...)] AS (select-stmt)`.
    fn parse_common_table_expr(&mut self) -> PResult<CommonTableExpr> {
        let (name, name_span) = self.identifier()?;

        let columns = if self.eat_punct(&TokenKind::LParen) {
            let mut cols = vec![self.identifier()?.0];
            while self.eat_punct(&TokenKind::Comma) {
                cols.push(self.identifier()?.0);
            }
            self.expect_punct(TokenKind::RParen, "')'")?;
            Some(cols)
        } else {
            None
        };

        self.expect_kw(Keyword::AS)?;
        // `[NOT] MATERIALIZED` (a query-planner hint, SQLite 3.35+) is
        // recognized syntax we don't yet act on — surfacing it as
        // `Unsupported` rather than falling through to the generic `'('`
        // expectation below, which would misreport it as malformed SQL.
        if self.at_kw(Keyword::MATERIALIZED)
            || (self.at_kw(Keyword::NOT)
                && matches!(
                    self.peek_at(1).kind,
                    TokenKind::Keyword(Keyword::MATERIALIZED)
                ))
        {
            return self.unsupported("[NOT] MATERIALIZED CTE hint not yet supported");
        }
        self.expect_punct(TokenKind::LParen, "'('")?;
        let query = self.parse_select_stmt()?;
        let end = self.expect_punct(TokenKind::RParen, "')'")?;

        Ok(CommonTableExpr {
            name,
            columns,
            query: Box::new(query),
            span: join_span(name_span, end),
        })
    }

    /// Whether a query starts here.
    fn at_query(&self) -> bool {
        self.at_kw(Keyword::SELECT) || self.at_kw(Keyword::WITH) || self.at_kw(Keyword::VALUES)
    }

    /// The `UNION [ALL] | INTERSECT | EXCEPT` arms that follow a query's
    /// first one, appended to `compound`. Returns how the last of them
    /// was written; `Select` when there is none.
    fn compound_arms(&mut self, compound: &mut Vec<CompoundSelect>) -> PResult<LastArm> {
        let mut last = LastArm::Select;
        loop {
            let op = if self.at_kw(Keyword::INTERSECT) {
                CompoundOp::Intersect
            } else if self.at_kw(Keyword::EXCEPT) {
                CompoundOp::Except
            } else if self.at_kw(Keyword::UNION) {
                CompoundOp::Union
            } else {
                return Ok(last);
            };
            let union_start = self.advance_span();
            let op = if op == CompoundOp::Union && self.eat_kw(Keyword::ALL) {
                CompoundOp::UnionAll
            } else {
                op
            };
            last = if self.at_kw(Keyword::VALUES) {
                LastArm::Values
            } else {
                LastArm::Select
            };
            compound.push(self.parse_compound_select_arm(union_start, op)?);
            if compound.len() >= MAX_COMPOUND_SELECT {
                return self.invalid("too many terms in compound SELECT");
            }
        }
    }

    /// An arm written as `VALUES`.
    fn values_arm(&mut self, union_start: Span, op: CompoundOp) -> PResult<CompoundSelect> {
        let values = one_operand(self.values_select()?);
        let span = join_span(union_start, values.span);
        Ok(CompoundSelect {
            op,
            distinct: None,
            columns: values.columns,
            from: values.from,
            where_clause: None,
            group_by: Vec::new(),
            having: None,
            span,
        })
    }

    /// One `UNION [ALL] SELECT ...` arm (#240 for `UNION ALL`, #377 for
    /// plain `UNION`): same core shape as [`Self::parse_select_stmt`]
    /// minus ORDER BY/LIMIT, which bind to the whole compound statement
    /// rather than any one arm.
    fn parse_compound_select_arm(
        &mut self,
        union_start: Span,
        op: CompoundOp,
    ) -> PResult<CompoundSelect> {
        if self.at_kw(Keyword::VALUES) {
            return self.values_arm(union_start, op);
        }
        let start = self.expect_kw(Keyword::SELECT)?;

        let distinct = if self.eat_kw(Keyword::DISTINCT) {
            Some(Distinctness::Distinct)
        } else if self.eat_kw(Keyword::ALL) {
            Some(Distinctness::All)
        } else {
            None
        };

        let mut columns = vec![self.result_column()?];
        while self.eat_punct(&TokenKind::Comma) {
            columns.push(self.result_column()?);
        }

        let from = if self.eat_kw(Keyword::FROM) {
            Some(self.parse_from_clause()?)
        } else {
            None
        };

        let where_clause = if self.eat_kw(Keyword::WHERE) {
            Some(self.expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        let mut having = None;
        if self.eat_kw(Keyword::GROUP) {
            self.expect_kw(Keyword::BY)?;
            group_by.push(self.expr_collated()?);
            while self.eat_punct(&TokenKind::Comma) {
                group_by.push(self.expr_collated()?);
            }
            if self.eat_kw(Keyword::HAVING) {
                having = Some(self.expr_collated()?);
            }
        } else if self.at_kw(Keyword::HAVING) {
            return self.unsupported("HAVING without GROUP BY not yet supported");
        }
        self.window_clause()?;

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map_or(start, |t| t.span);
        Ok(CompoundSelect {
            op,
            distinct,
            columns,
            from,
            where_clause,
            group_by,
            having,
            span: join_span(union_start, end),
        })
    }

    fn result_column(&mut self) -> PResult<ResultColumn> {
        if self.eat_punct(&TokenKind::Star) {
            return Ok(ResultColumn::Star);
        }
        // `table-name "." "*"` needs 2-token lookahead to distinguish
        // from a column-ref expression.
        if let TokenKind::Identifier(name) = self.peek().kind.clone() {
            if matches!(self.peek_at(1).kind, TokenKind::Dot)
                && matches!(self.peek_at(2).kind, TokenKind::Star)
            {
                self.advance();
                self.advance();
                self.advance();
                return Ok(ResultColumn::TableStar { table: name });
            }
        }
        let expr = self.expr()?;
        let alias = self.opt_alias()?;
        Ok(ResultColumn::Expr { expr, alias })
    }

    /// `[ [ "AS" ] identifier ]` — a bare identifier only counts as an
    /// alias, never a keyword (keywords are never `TokenKind::Identifier`).
    fn opt_alias(&mut self) -> PResult<Option<String>> {
        if self.eat_kw(Keyword::AS) {
            // Stock SQLite accepts a single-quoted string literal as an
            // alias too (a legacy compatibility quirk — `'m'` is treated
            // as if it were the identifier `m`), which our tokenizer
            // sees as a `TokenKind::String` rather than `Identifier`.
            // Recognized syntax we don't yet implement, not malformed
            // SQL: a plain `identifier()` call here would misreport it
            // as `Invalid` instead of `Unsupported`.
            if matches!(self.peek().kind, TokenKind::String(_)) {
                return self.unsupported(
                    "a quoted string literal as an alias (e.g. AS 'name') is not yet supported",
                );
            }
            let (name, _) = self.identifier()?;
            return Ok(Some(name));
        }
        if let TokenKind::Identifier(name) = self.peek().kind.clone() {
            self.advance();
            return Ok(Some(name));
        }
        Ok(None)
    }

    /// Parses `USING ( col { , col } )` (#250) — at least one
    /// parenthesized, comma-separated column name.
    fn using_columns(&mut self) -> PResult<Vec<String>> {
        self.expect_kw(Keyword::USING)?;
        self.expect_punct(TokenKind::LParen, "'(' after USING")?;
        let mut cols = vec![self.identifier()?.0];
        while self.eat_punct(&TokenKind::Comma) {
            cols.push(self.identifier()?.0);
        }
        self.expect_punct(TokenKind::RParen, "')' to close USING column list")?;
        Ok(cols)
    }

    /// Parses `FROM <table_ref> ( "," <table_ref>
    /// | [NATURAL] <join_op> <table_ref> [ON <expr> | USING (col, ...)]
    /// )*` (#237's INNER/LEFT/CROSS slice, extended by #250 with
    /// NATURAL, RIGHT/FULL, USING, and comma-style joins). Comma-joins
    /// are synthesized as constraint-less `JoinOp::Cross` steps (ANSI
    /// comma-join is definitionally an unconstrained cross join). A
    /// bare `JOIN`/`INNER JOIN`/`LEFT/RIGHT/FULL [OUTER] JOIN` with no
    /// `ON`/`USING` at all, and `NATURAL CROSS JOIN` (not legal SQLite
    /// grammar — NATURAL requires an implied constraint, which CROSS's
    /// definition-by-absence-of-constraint contradicts), stay explicit
    /// `unsupported(..)` errors.
    fn parse_from_clause(&mut self) -> PResult<FromClause> {
        let first = self.table_ref()?;
        let mut joins = Vec::new();
        loop {
            if self.eat_punct(&TokenKind::Comma) {
                // Real SQLite grammar treats `,` as a `joinop` just like
                // `JOIN` (`stl_prefix ::= seltablist joinop`, parse.y:758,
                // where `joinop ::= COMMA|JOIN`, parse.y:867) — so an
                // `ON`/`USING` clause is legal after a comma-joined table
                // too (`FROM a, b ON a.x = b.y`), not just constraint-less.
                let table = self.table_ref()?;
                let constraint = if self.eat_kw(Keyword::ON) {
                    Some(JoinConstraint::On(self.expr()?))
                } else if self.at_kw(Keyword::USING) {
                    Some(JoinConstraint::Using(self.using_columns()?))
                } else {
                    None
                };
                joins.push(Join {
                    op: JoinOp::Cross,
                    table,
                    constraint,
                    natural: false,
                });
                continue;
            }
            let natural = self.eat_kw(Keyword::NATURAL);
            // A bare `OUTER` only ever appears right after `LEFT`/
            // `RIGHT`/`FULL` (consumed together with those, below) —
            // seeing it here means some other/malformed join-operator
            // ordering. Reporting it as unsupported keeps it out of the
            // "unexpected trailing token" hard-error bucket, matching
            // this parser's convention of a graceful `unsupported(..)`
            // for anything recognizably join-shaped but out of this
            // slice's scope.
            if self.at_kw(Keyword::OUTER) {
                return self
                    .unsupported("OUTER without a preceding LEFT/RIGHT/FULL not yet supported");
            }
            if self.eat_kw(Keyword::CROSS) {
                self.expect_kw(Keyword::JOIN)?;
                if natural {
                    return self.unsupported("NATURAL CROSS JOIN is not valid SQLite grammar");
                }
                let table = self.table_ref()?;
                if self.at_kw(Keyword::ON) {
                    return self.unsupported("CROSS JOIN with an ON clause not yet supported");
                }
                let constraint = if self.at_kw(Keyword::USING) {
                    Some(JoinConstraint::Using(self.using_columns()?))
                } else {
                    None
                };
                joins.push(Join {
                    op: JoinOp::Cross,
                    table,
                    constraint,
                    natural: false,
                });
                continue;
            }
            let op = if self.eat_kw(Keyword::LEFT) {
                self.eat_kw(Keyword::OUTER);
                self.expect_kw(Keyword::JOIN)?;
                Some(JoinOp::Left)
            } else if self.eat_kw(Keyword::RIGHT) {
                self.eat_kw(Keyword::OUTER);
                self.expect_kw(Keyword::JOIN)?;
                Some(JoinOp::Right)
            } else if self.eat_kw(Keyword::FULL) {
                self.eat_kw(Keyword::OUTER);
                self.expect_kw(Keyword::JOIN)?;
                Some(JoinOp::Full)
            } else if self.eat_kw(Keyword::INNER) {
                self.expect_kw(Keyword::JOIN)?;
                Some(JoinOp::Inner)
            } else if self.eat_kw(Keyword::JOIN) {
                Some(JoinOp::Inner)
            } else {
                None
            };
            let Some(op) = op else {
                if natural {
                    return self.unsupported("NATURAL not followed by a recognized join operator");
                }
                break;
            };
            let table = self.table_ref()?;
            if natural {
                // NATURAL joins carry no explicit ON/USING clause — the
                // join columns are same-named columns in both tables,
                // resolved by codegen, not the parser.
                joins.push(Join {
                    op,
                    table,
                    constraint: None,
                    natural: true,
                });
                continue;
            }
            if self.at_kw(Keyword::USING) {
                let cols = self.using_columns()?;
                joins.push(Join {
                    op,
                    table,
                    constraint: Some(JoinConstraint::Using(cols)),
                    natural: false,
                });
                continue;
            }
            // A real `JOIN`/`INNER JOIN`/`LEFT/RIGHT/FULL [OUTER] JOIN`
            // with no `ON`/`USING` at all is valid SQL (equivalent to a
            // constraint-less cross join) — real SQLite accepts it, so
            // this stays a graceful `unsupported(..)` rather than the
            // hard parse error `expect_kw` would raise, which would
            // otherwise misclassify valid SQL as malformed (caught by
            // `tests/corpus/extracted_sql_test.rs`'s
            // `no_extracted_select_is_reported_invalid`). This bounded
            // MVP only compiles the `ON`-qualified form.
            if !self.at_kw(Keyword::ON) {
                return self.unsupported("JOIN without an ON/USING clause not yet supported");
            }
            self.expect_kw(Keyword::ON)?;
            let on_expr = self.expr()?;
            joins.push(Join {
                op,
                table,
                constraint: Some(JoinConstraint::On(on_expr)),
                natural: false,
            });
        }
        // sqlite3's limit (its join bitmasks are 64 bits wide), and what
        // keeps the row planner's per-table recursion off a small thread's
        // stack: 3,000 comma-joined tables overflowed 2 MiB (#877). DuckDB
        // has no such limit, so the column dialect keeps none.
        if !self.column && joins.len() >= MAX_JOIN_TABLES {
            return self.invalid(format!("at most {MAX_JOIN_TABLES} tables in a join"));
        }
        Ok(FromClause { first, joins })
    }

    /// A single `table-name [AS alias]` or (#257) `"(" select-stmt ")"
    /// [AS] identifier` — shared by the FROM clause's first table and
    /// every join's right-hand table. Schema-qualified names,
    /// table-valued functions, and `INDEXED BY`/`NOT INDEXED` stay
    /// explicit `unsupported(..)` errors. A subquery's alias is
    /// optional, as in SQLite (#606): without one its columns are only
    /// reachable unqualified.
    /// `VALUES (expr-list) { , (expr-list) }` in FROM (#611), as sqlite3
    /// builds it: a `UNION ALL` of FROM-less rows whose columns are named
    /// `column1`..`columnN`. Every row must have the same width.
    fn values_select(&mut self) -> PResult<Select> {
        let start = self.expect_kw(Keyword::VALUES)?;
        let mut rows = vec![(self.peek().span, self.value_row()?)];
        while self.eat_punct(&TokenKind::Comma) {
            rows.push((self.peek().span, self.value_row()?));
        }
        let width = rows.first().map_or(0, |(_, row)| row.len());
        if rows.iter().any(|(_, row)| row.len() != width) {
            return self.invalid("all VALUES must have the same number of terms");
        }
        if width > MAX_RESULT_COLUMNS {
            return self.invalid("too many columns in result set");
        }
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map_or(start, |t| t.span);
        let columns = |row: Vec<Expr>| -> Vec<ResultColumn> {
            row.into_iter()
                .enumerate()
                .map(|(i, expr)| ResultColumn::Expr {
                    expr,
                    alias: Some(format!("column{}", i.saturating_add(1))),
                })
                .collect()
        };
        let mut rows = rows.into_iter();
        let first = rows.next().map_or_else(Vec::new, |(_, row)| columns(row));
        let compound = rows
            .map(|(span, row)| CompoundSelect {
                op: CompoundOp::UnionAll,
                distinct: None,
                columns: columns(row),
                from: None,
                where_clause: None,
                group_by: vec![],
                having: None,
                span,
            })
            .collect();
        Ok(Select {
            with_clause: None,
            distinct: None,
            columns: first,
            from: None,
            where_clause: None,
            group_by: vec![],
            having: None,
            compound,
            order_by: vec![],
            limit: None,
            scope: None,
            recursion: None,
            span: join_span(start, end),
        })
    }

    fn table_ref(&mut self) -> PResult<TableRef> {
        if matches!(self.peek().kind, TokenKind::LParen) {
            let start = self.peek().span;
            self.advance();
            let subquery = if self.at_query() {
                self.parse_select_stmt()?
            } else {
                return self.unsupported(
                    "table-valued functions in FROM not yet supported (only a SELECT subquery is)",
                );
            };
            self.expect_punct(TokenKind::RParen, "')' to close FROM subquery")?;
            let alias = self.opt_alias()?;
            let end = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map_or(start, |t| t.span);
            return Ok(TableRef {
                kind: TableRefKind::Subquery(Box::new(subquery)),
                schema: None,
                alias,
                span: join_span(start, end),
            });
        }
        let (mut name, start) = self.schema_or_identifier()?;
        let mut schema = None;
        if matches!(self.peek().kind, TokenKind::Dot) {
            self.advance();
            let table = self.identifier()?.0;
            // The column dialect names a cross-mode engine's SQLite file
            // this way (#924); the row dialect folds the schema into the
            // name, which the engine lists every attached table under.
            if self.column {
                schema = Some(std::mem::replace(&mut name, table));
            } else {
                if !name.eq_ignore_ascii_case("main") {
                    self.foreign_schema = Some(name.clone());
                }
                name = qualified_name(&name, table);
            }
        }
        let alias = self.opt_alias()?;
        let end = alias.is_some();
        // An attached table's columns are qualified by its bare name.
        let alias = match name.rsplit_once('.') {
            Some((_, table)) if alias.is_none() && schema.is_none() => Some(table.to_string()),
            _ => alias,
        };
        let span = if end {
            join_span(
                start,
                self.tokens
                    .get(self.pos.saturating_sub(1))
                    .map_or(start, |t| t.span),
            )
        } else {
            start
        };

        if self.at_kw(Keyword::INDEXED) {
            return self.unsupported("INDEXED BY not yet supported");
        }
        if self.at_kw(Keyword::NOT)
            && matches!(self.peek_at(1).kind, TokenKind::Keyword(Keyword::INDEXED))
        {
            return self.unsupported("NOT INDEXED not yet supported");
        }
        if matches!(self.peek().kind, TokenKind::LParen) {
            if name.eq_ignore_ascii_case("unnest") && alias.is_none() {
                return self.unnest_ref(start);
            }
            return self.unsupported("table-valued functions in FROM not yet supported");
        }

        Ok(TableRef {
            kind: TableRefKind::Name(name),
            schema,
            alias,
            span,
        })
    }

    /// `UNNEST ( expr ) [ [ "AS" ] alias [ "(" column ")" ] ]` (#802),
    /// positioned at the `(` after the `UNNEST` identifier.
    fn unnest_ref(&mut self, start: Span) -> PResult<TableRef> {
        self.expect_punct(TokenKind::LParen, "'(' after UNNEST")?;
        let expr = self.expr()?;
        self.expect_punct(TokenKind::RParen, "')' to close UNNEST")?;
        let alias = self.opt_alias()?;
        let mut column = None;
        if alias.is_some() && matches!(self.peek().kind, TokenKind::LParen) {
            // sqlite3 has no column list after a table alias (#650).
            if !self.column {
                return self.invalid("near \"(\": syntax error");
            }
            self.advance();
            column = Some(self.identifier()?.0);
            if matches!(self.peek().kind, TokenKind::Comma) {
                return self.unsupported("UNNEST of a single list yields one column alias");
            }
            self.expect_punct(TokenKind::RParen, "')' to close the UNNEST column alias")?;
        }
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map_or(start, |t| t.span);
        Ok(TableRef {
            kind: TableRefKind::Unnest {
                expr: Box::new(expr),
                column,
            },
            schema: None,
            alias,
            span: join_span(start, end),
        })
    }

    fn ordering_term(&mut self) -> PResult<OrderingTerm> {
        let expr = self.expr_collated()?;
        let desc = if self.eat_kw(Keyword::ASC) {
            Some(false)
        } else if self.eat_kw(Keyword::DESC) {
            Some(true)
        } else {
            None
        };
        let nulls_last = if self.eat_kw(Keyword::NULLS) {
            if self.eat_kw(Keyword::FIRST) {
                Some(false)
            } else if self.eat_kw(Keyword::LAST) {
                Some(true)
            } else {
                return self.invalid("expected FIRST or LAST after NULLS");
            }
        } else {
            None
        };
        Ok(OrderingTerm {
            expr,
            desc,
            nulls_last,
        })
    }

    // ---- expressions -----------------------------------------------------

    pub(super) fn expr(&mut self) -> PResult<Expr> {
        self.with_depth_guard(|this| this.bool_expr(0))
    }

    /// [`Self::expr`] plus the `COLLATE` sqlite's grammar lets wrap a
    /// finished postfix null test or `IN (...)` (`0 NOTNULL COLLATE RTRIM`,
    /// #945). Not folded into `expr` itself: its frame is on the recursive
    /// path `MAX_EXPR_DEPTH` is sized for (#118) -- for the same reason it
    /// is only used where no subquery nests through it: not at a select's
    /// result columns, WHERE or ON (any extra frame there overflows the
    /// debug stack in `unit_nesting_depth`), which keep refusing the
    /// postfix-then-COLLATE shape.
    fn expr_collated(&mut self) -> PResult<Expr> {
        let e = self.expr()?;
        self.collate_suffix(e)
    }

    /// Precedence climb over `OR` (prec 0) and `AND` (prec 1, binds
    /// tighter) — one stack frame here instead of two separate
    /// pass-through functions (`or_expr`/`and_expr`) per nesting level.
    /// Collapsing these was one part of narrowing the debug/release stack
    /// gap that let a stack overflow pre-empt the `MAX_EXPR_DEPTH` guard
    /// (#118); see `binary_expr` for the larger half of that collapse.
    fn bool_expr(&mut self, min_prec: u8) -> PResult<Expr> {
        let mut lhs = self.not_expr()?;
        let mut height = 0;
        loop {
            // AND binds tighter than OR, so AND's rhs only ever needs
            // `not_expr` (nothing tighter exists in this pair); OR's rhs
            // must still climb through any following AND, but never a
            // sibling OR (left-associative).
            lhs = if self.at_kw(Keyword::AND) {
                if min_prec > 1 {
                    break;
                }
                self.advance();
                bin(BinaryOp::And, lhs, self.not_expr()?)
            } else if self.at_kw(Keyword::OR) {
                if min_prec > 0 {
                    break;
                }
                self.advance();
                bin(BinaryOp::Or, lhs, self.bool_expr(1)?)
            } else {
                break;
            };
            self.cap_chain(&mut lhs, &mut height);
        }
        Ok(lhs)
    }

    /// The height of `lhs op rhs` given `lhs`'s height; `Invalid` past
    /// [`MAX_EXPR_HEIGHT`], with sqlite3's message, before the taller tree
    /// is built.
    /// Caps a node an operator loop just built (`lhs op rhs`, a postfix
    /// or comparison node, a subscript) at [`MAX_EXPR_HEIGHT`]. Its first
    /// child is the loop's previous value, whose height `height` carries
    /// (0 = not yet known, measured once), so only the new operands are
    /// measured: linear in the statement, however wide an operand is.
    /// Past the limit the statement is refused at [`Self::expect_end`] and
    /// the node becomes a NULL leaf, so the tree stops growing while
    /// parsing runs on. One out-of-line call with nothing to return: this
    /// runs inside the recursive-descent frames, whose size
    /// `MAX_EXPR_DEPTH` must fit on a debug (and coverage) build's 2 MiB
    /// test stack (#118).
    #[inline(never)]
    fn cap_chain(&mut self, node: &mut Expr, height: &mut usize) {
        if !self.too_tall {
            let children = children(node);
            let next = match (*height, children.split_first()) {
                (0, _) | (_, None) => expr_height(node),
                (known, Some((_, rest))) => rest
                    .iter()
                    .map(|c| expr_height(c))
                    .fold(known, usize::max)
                    .saturating_add(1),
            };
            self.too_tall = next > MAX_EXPR_HEIGHT;
            *height = next;
        }
        if self.too_tall {
            *node = null_leaf(node.span);
            *height = 1;
        }
    }

    fn not_expr(&mut self) -> PResult<Expr> {
        self.with_depth_guard(|this| {
            if this.at_kw(Keyword::NOT) {
                let start = this.advance_span();
                if this.at_kw(Keyword::EXISTS) {
                    this.advance();
                    return this.exists_tail(start, true);
                }
                let inner = this.not_expr()?;
                let span = join_span(start, inner.span);
                return Ok(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(inner),
                    },
                    span,
                });
            }
            this.equality_expr()
        })
    }

    fn equality_expr(&mut self) -> PResult<Expr> {
        if let Some(multi_in) = self.try_tuple_in_subquery()? {
            return Ok(multi_in);
        }
        let mut lhs = self.binary_expr(1)?;
        let mut height = 0;
        loop {
            lhs = match self.peek().kind.clone() {
                TokenKind::Eq => {
                    self.advance();
                    let rhs = self.binary_expr(1)?;
                    bin(BinaryOp::Eq, lhs, rhs)
                }
                TokenKind::Ne => {
                    self.advance();
                    let rhs = self.binary_expr(1)?;
                    bin(BinaryOp::Ne, lhs, rhs)
                }
                TokenKind::Keyword(Keyword::IS) => {
                    self.advance();
                    let mut negated = self.eat_kw(Keyword::NOT);
                    // `IS [NOT] DISTINCT FROM` is `IS [NOT]` the other way round.
                    if self.eat_kw(Keyword::DISTINCT) {
                        self.expect_kw(Keyword::FROM)?;
                        negated = !negated;
                    }
                    let rhs = self.binary_expr(1)?;
                    let span = join_span(lhs.span, rhs.span);
                    Expr {
                        kind: ExprKind::Is {
                            lhs: Box::new(lhs),
                            rhs: Box::new(rhs),
                            negated,
                        },
                        span,
                    }
                }
                TokenKind::Keyword(Keyword::ISNULL) => {
                    let end = self.advance_span();
                    let span = join_span(lhs.span, end);
                    Expr {
                        kind: ExprKind::IsNull {
                            expr: Box::new(lhs),
                            negated: false,
                        },
                        span,
                    }
                }
                TokenKind::Keyword(Keyword::NOTNULL) => {
                    let end = self.advance_span();
                    let span = join_span(lhs.span, end);
                    Expr {
                        kind: ExprKind::IsNull {
                            expr: Box::new(lhs),
                            negated: true,
                        },
                        span,
                    }
                }
                TokenKind::Keyword(Keyword::BETWEEN) => {
                    self.advance();
                    let (lo, hi) = self.between_tail()?;
                    let span = join_span(lhs.span, hi.span);
                    Expr {
                        kind: ExprKind::Between {
                            expr: Box::new(lhs),
                            lo: Box::new(lo),
                            hi: Box::new(hi),
                            negated: false,
                        },
                        span,
                    }
                }
                TokenKind::Keyword(Keyword::IN) => {
                    self.advance();
                    self.in_tail(lhs, false)?
                }
                TokenKind::Keyword(Keyword::LIKE)
                | TokenKind::Keyword(Keyword::GLOB)
                | TokenKind::Ilike => self.like_op(lhs, false)?,
                TokenKind::Keyword(Keyword::NOT) => match self.peek_at(1).kind.clone() {
                    TokenKind::Null => {
                        self.advance();
                        let end = self.advance_span();
                        let span = join_span(lhs.span, end);
                        Expr {
                            kind: ExprKind::IsNull {
                                expr: Box::new(lhs),
                                negated: true,
                            },
                            span,
                        }
                    }
                    TokenKind::Keyword(Keyword::BETWEEN) => {
                        self.advance();
                        self.advance();
                        let (lo, hi) = self.between_tail()?;
                        let span = join_span(lhs.span, hi.span);
                        Expr {
                            kind: ExprKind::Between {
                                expr: Box::new(lhs),
                                lo: Box::new(lo),
                                hi: Box::new(hi),
                                negated: true,
                            },
                            span,
                        }
                    }
                    TokenKind::Keyword(Keyword::IN) => {
                        self.advance();
                        self.advance();
                        self.in_tail(lhs, true)?
                    }
                    TokenKind::Keyword(Keyword::LIKE)
                    | TokenKind::Keyword(Keyword::GLOB)
                    | TokenKind::Ilike => {
                        self.advance();
                        self.like_op(lhs, true)?
                    }
                    _ => break,
                },
                _ => break,
            };
            self.cap_chain(&mut lhs, &mut height);
        }
        Ok(lhs)
    }

    fn between_tail(&mut self) -> PResult<(Expr, Expr)> {
        let lo = self.binary_expr(1)?;
        self.expect_kw(Keyword::AND)?;
        let hi = self.binary_expr(1)?;
        Ok((lo, hi))
    }

    /// `EXISTS (SELECT ...)` / `NOT EXISTS (SELECT ...)` — `start` is the
    /// span of the `EXISTS`/`NOT` token this tail follows, and anything
    /// after `EXISTS (` that isn't a `SELECT` is still `unsupported`
    /// (subqueries in FROM, `ANY`/`ALL`/`SOME`, etc. all parse a `SELECT`
    /// here so this stays narrow).
    fn exists_tail(&mut self, start: Span, negated: bool) -> PResult<Expr> {
        self.expect_punct(TokenKind::LParen, "'(' after EXISTS")?;
        if !self.at_query() {
            return self.unsupported("EXISTS ( ... ) requires a SELECT subquery");
        }
        let subquery = self.parse_select_stmt()?;
        if matches!(
            self.peek().kind,
            TokenKind::Keyword(Keyword::UNION)
                | TokenKind::Keyword(Keyword::INTERSECT)
                | TokenKind::Keyword(Keyword::EXCEPT)
        ) {
            return self.unsupported("compound SELECT (UNION/INTERSECT/EXCEPT) not yet supported");
        }
        let end = self.expect_punct(TokenKind::RParen, "')' to close EXISTS subquery")?;
        let span = join_span(start, end);
        Ok(Expr {
            kind: ExprKind::Exists {
                subquery: Box::new(subquery),
                negated,
            },
            span,
        })
    }

    /// Cheap, non-allocating lookahead: does the parenthesized group
    /// starting at `self.pos` (a `(`) contain a top-level (depth-0
    /// relative to this group) comma, and is its matching `)`
    /// immediately followed by `IN`/`NOT IN`? Gates
    /// [`Self::try_tuple_in_subquery`]'s much more expensive speculative
    /// parse: without this, every `(` — including each level of a
    /// deeply nested plain grouping expression — would recursively
    /// parse its entire contents twice (once speculatively, once for
    /// real), turning `MAX_EXPR_DEPTH`'s already-bounded-but-nested
    /// pathological-input test (#118, 10,000 nested parens) quadratic.
    /// A token-index scan costs nothing next to that.
    fn looks_like_tuple_in(&self) -> bool {
        let mut idx = self.pos.saturating_add(1);
        let mut depth: u32 = 0;
        let mut saw_top_comma = false;
        loop {
            let kind = match self.tokens.get(idx) {
                Some(t) => &t.kind,
                None => return false,
            };
            match kind {
                TokenKind::Eof => return false,
                TokenKind::LParen => depth = depth.saturating_add(1),
                TokenKind::RParen => {
                    if depth == 0 {
                        let after_in = matches!(
                            self.tokens.get(idx.saturating_add(1)).map(|t| &t.kind),
                            Some(TokenKind::Keyword(Keyword::IN))
                        );
                        let after_not_in = matches!(
                            self.tokens.get(idx.saturating_add(1)).map(|t| &t.kind),
                            Some(TokenKind::Keyword(Keyword::NOT))
                        ) && matches!(
                            self.tokens.get(idx.saturating_add(2)).map(|t| &t.kind),
                            Some(TokenKind::Keyword(Keyword::IN))
                        );
                        return saw_top_comma && (after_in || after_not_in);
                    }
                    depth = depth.saturating_sub(1);
                }
                TokenKind::Comma if depth == 0 => saw_top_comma = true,
                _ => {}
            }
            idx = idx.saturating_add(1);
        }
    }

    /// `(a, b, ...) IN (SELECT ...)` / `... NOT IN (SELECT ...)` (#251) —
    /// the multi-column form. A bare parenthesized expr-list isn't valid
    /// SQLite expression syntax anywhere else, so this speculatively
    /// parses `"(" expr-list ")"` and only commits (returning `Some`) if
    /// the list has arity >= 2 *and* is immediately followed by `IN`/
    /// `NOT IN (SELECT ...)`; any other shape rewinds `self.pos` and
    /// returns `None`, leaving the normal single-expr/grouping-paren path
    /// (`primary_expr`'s `LParen` arm) to parse it as before.
    /// [`Self::looks_like_tuple_in`] gates entry so this expensive path
    /// only ever runs when a top-level comma + trailing `IN` are
    /// actually present.
    fn try_tuple_in_subquery(&mut self) -> PResult<Option<Expr>> {
        if !matches!(self.peek().kind, TokenKind::LParen) || !self.looks_like_tuple_in() {
            return Ok(None);
        }
        let start_pos = self.pos;
        let start_span = self.peek().span;
        self.advance();
        let list = match self.expr_list() {
            Ok(list) => list,
            Err(_) => {
                self.pos = start_pos;
                return Ok(None);
            }
        };
        if self.expect_punct(TokenKind::RParen, "')'").is_err() {
            self.pos = start_pos;
            return Ok(None);
        }
        let negated = if self.at_kw(Keyword::IN) {
            self.advance();
            false
        } else if self.at_kw(Keyword::NOT)
            && matches!(self.peek_at(1).kind, TokenKind::Keyword(Keyword::IN))
        {
            self.advance();
            self.advance();
            true
        } else {
            self.pos = start_pos;
            return Ok(None);
        };
        if list.len() < 2 {
            self.pos = start_pos;
            return Ok(None);
        }
        self.expect_punct(TokenKind::LParen, "'(' after IN")?;
        if !self.at_query() {
            return self
                .unsupported("multi-column IN requires a SELECT subquery on the right-hand side");
        }
        let subquery = self.parse_select_stmt()?;
        if matches!(
            self.peek().kind,
            TokenKind::Keyword(Keyword::UNION)
                | TokenKind::Keyword(Keyword::INTERSECT)
                | TokenKind::Keyword(Keyword::EXCEPT)
        ) {
            return self.unsupported("compound SELECT (UNION/INTERSECT/EXCEPT) not yet supported");
        }
        let end = self.expect_punct(TokenKind::RParen, "')' to close IN subquery")?;
        let span = join_span(start_span, end);
        Ok(Some(Expr {
            kind: ExprKind::InSubqueryMulti {
                exprs: list,
                subquery: Box::new(subquery),
                negated,
            },
            span,
        }))
    }

    fn in_tail(&mut self, lhs: Expr, negated: bool) -> PResult<Expr> {
        if !matches!(self.peek().kind, TokenKind::LParen) {
            return self.unsupported("IN <table-name> not yet supported");
        }
        self.expect_punct(TokenKind::LParen, "'(' after IN")?;
        if self.at_query() {
            let subquery = self.parse_select_stmt()?;
            if matches!(
                self.peek().kind,
                TokenKind::Keyword(Keyword::UNION)
                    | TokenKind::Keyword(Keyword::INTERSECT)
                    | TokenKind::Keyword(Keyword::EXCEPT)
            ) {
                return self
                    .unsupported("compound SELECT (UNION/INTERSECT/EXCEPT) not yet supported");
            }
            let end = self.expect_punct(TokenKind::RParen, "')' to close IN subquery")?;
            let span = join_span(lhs.span, end);
            return Ok(Expr {
                kind: ExprKind::InSubquery {
                    expr: Box::new(lhs),
                    subquery: Box::new(subquery),
                    negated,
                },
                span,
            });
        }
        let list = if matches!(self.peek().kind, TokenKind::RParen) {
            Vec::new()
        } else {
            self.expr_list()?
        };
        let end = self.expect_punct(TokenKind::RParen, "')' to close IN list")?;
        let span = join_span(lhs.span, end);
        Ok(Expr {
            kind: ExprKind::In {
                expr: Box::new(lhs),
                list,
                negated,
            },
            span,
        })
    }

    /// The operator token of `x [NOT] LIKE|GLOB|ILIKE p` is current (any
    /// `NOT` consumed). Out of line, so the three operators add nothing to
    /// `binary_expr`'s recursive frame (#118).
    #[inline(never)]
    fn like_op(&mut self, lhs: Expr, negated: bool) -> PResult<Expr> {
        let op = self.peek_at(0).kind.clone();
        self.advance();
        match op {
            TokenKind::Ilike => self.ilike_tail(lhs, negated),
            _ => self.like_tail(lhs, op == TokenKind::Keyword(Keyword::GLOB), negated),
        }
    }

    /// `x [NOT] ILIKE p` (column dialect, #679) as the call `ilike(x, p)`,
    /// wrapped in `NOT` when negated: the column planner lowers it to a
    /// case-insensitive LIKE. `ESCAPE` is not supported with it.
    fn ilike_tail(&mut self, lhs: Expr, negated: bool) -> PResult<Expr> {
        let pattern = self.binary_expr(1)?;
        if self.at_kw(Keyword::ESCAPE) {
            return self.unsupported("ILIKE ... ESCAPE");
        }
        let span = join_span(lhs.span, pattern.span);
        let call = Expr {
            kind: ExprKind::FunctionCall {
                name: "ilike".to_string(),
                distinct: false,
                args: FunctionArgs::List(vec![lhs, pattern]),
                tail: None,
            },
            span,
        };
        Ok(if negated {
            Expr {
                kind: ExprKind::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(call),
                },
                span,
            }
        } else {
            call
        })
    }

    fn like_tail(&mut self, lhs: Expr, glob: bool, negated: bool) -> PResult<Expr> {
        let pattern = self.binary_expr(1)?;
        let mut span = join_span(lhs.span, pattern.span);
        let escape = if self.eat_kw(Keyword::ESCAPE) {
            let e = self.binary_expr(1)?;
            span = join_span(span, e.span);
            Some(Box::new(e))
        } else {
            None
        };
        Ok(Expr {
            kind: ExprKind::Like {
                expr: Box::new(lhs),
                pattern: Box::new(pattern),
                glob,
                negated,
                escape,
            },
            span,
        })
    }

    /// Precedence climb merging what used to be four separate pass-through
    /// levels — `relational_expr` (prec 1: `<`/`<=`/`>`/`>=`) ->
    /// `bitwise_expr` (prec 2: `&`/`|`/`<<`/`>>`) -> `additive_expr` (prec
    /// 3: `+`/`-`) -> `multiplicative_expr` (prec 4: `*`/`/`/`%`) ->
    /// `concat_expr` (prec 5: `||`) — into one stack frame per nesting
    /// level instead of five. All five operator groups are left-
    /// associative, so a run of same-precedence operators (`1+2+3+...`)
    /// stays iterative (the `loop`); recursion only climbs one level per
    /// *distinct* precedence step in the expression, exactly mirroring the
    /// original call chain's shape. `min_prec` is the lowest precedence
    /// this call is willing to consume; callers needing the full chain
    /// (what `relational_expr` used to mean) pass `1`. Narrows the debug
    /// stack-depth gap that let a stack overflow pre-empt the
    /// `MAX_EXPR_DEPTH` guard (#118).
    fn binary_expr(&mut self, min_prec: u8) -> PResult<Expr> {
        let mut lhs = self.arrow_expr()?;
        let mut height = 0;
        while let Some((op, prec)) = Self::binary_op(&self.peek().kind) {
            if prec < min_prec {
                break;
            }
            let op = self.consume_binary_op(op);
            let rhs = self.binary_expr(prec.saturating_add(1))?;
            lhs = bin(op, lhs, rhs);
            self.cap_chain(&mut lhs, &mut height);
        }
        Ok(lhs)
    }

    /// Consumes the operator token(s) of `op` and returns the operator
    /// they make. #647: two adjacent `/` are DuckDB's `//` in the column
    /// dialect; the row dialect keeps sqlite3's syntax error. Out of line
    /// so [`Self::binary_expr`]'s recursive frame stays small (#118).
    #[inline(never)]
    fn consume_binary_op(&mut self, op: BinaryOp) -> BinaryOp {
        if self.column && op == BinaryOp::Div && self.next_is_adjacent_slash() {
            self.advance();
            self.advance();
            return BinaryOp::IntDiv;
        }
        self.advance();
        op
    }

    /// The token after the current `/` is a `/` right against it (`//`).
    fn next_is_adjacent_slash(&self) -> bool {
        let here = self.peek().span;
        let next = self.peek_at(1);
        next.kind == TokenKind::Slash
            && next.span.line == here.line
            && next.span.offset == here.offset.saturating_add(here.len)
    }

    fn binary_op(kind: &TokenKind) -> Option<(BinaryOp, u8)> {
        Some(match kind {
            TokenKind::Lt => (BinaryOp::Lt, 1),
            TokenKind::Le => (BinaryOp::Le, 1),
            TokenKind::Gt => (BinaryOp::Gt, 1),
            TokenKind::Ge => (BinaryOp::Ge, 1),
            TokenKind::BitAnd => (BinaryOp::BitAnd, 2),
            TokenKind::BitOr => (BinaryOp::BitOr, 2),
            TokenKind::Shl => (BinaryOp::Shl, 2),
            TokenKind::Shr => (BinaryOp::Shr, 2),
            TokenKind::Plus => (BinaryOp::Add, 3),
            TokenKind::Minus => (BinaryOp::Sub, 3),
            TokenKind::Star => (BinaryOp::Mul, 4),
            TokenKind::Slash => (BinaryOp::Div, 4),
            TokenKind::Percent => (BinaryOp::Mod, 4),
            TokenKind::Concat => (BinaryOp::Concat, 5),
            _ => return None,
        })
    }

    /// `->` / `->>` (JSON extract operators, V11). The row dialect reports
    /// them `Unsupported`. The column dialect (#839) parses `a -> p` as
    /// DuckDB's `json_extract(a, p)` (JSON text, a string quoted) and
    /// `a ->> p` as `json_extract_string(a, p)`. A literal `p` that is an
    /// index is the path `$[n]`; a bare key is a path as it stands.
    fn arrow_expr(&mut self) -> PResult<Expr> {
        let lhs = self.collate_expr()?;
        if matches!(self.peek().kind, TokenKind::Arrow | TokenKind::ArrowArrow) {
            if !self.column {
                return self.unsupported("-> / ->> operators not yet supported");
            }
            return self.arrow_chain(lhs);
        }
        Ok(lhs)
    }

    /// The `->` / `->>` chain after `lhs` (column dialect), kept out of
    /// [`Self::arrow_expr`] so that frame stays small on the recursive
    /// path the depth guard measures.
    #[inline(never)]
    fn arrow_chain(&mut self, mut lhs: Expr) -> PResult<Expr> {
        let mut height = 0;
        while let TokenKind::Arrow | TokenKind::ArrowArrow = self.peek().kind {
            let as_text = self.peek().kind == TokenKind::ArrowArrow;
            self.advance_span();
            let mut path = self.collate_expr()?;
            if let ExprKind::Literal(Literal::Integer(n)) = &path.kind {
                path.kind = ExprKind::Literal(Literal::Str(format!("$[{n}]")));
            }
            let span = join_span(lhs.span, path.span);
            let name = if as_text {
                "json_extract_string"
            } else {
                "json_extract"
            };
            lhs = Expr {
                kind: ExprKind::FunctionCall {
                    name: name.to_string(),
                    distinct: false,
                    args: FunctionArgs::List(vec![lhs, path]),
                    tail: None,
                },
                span,
            };
            self.cap_chain(&mut lhs, &mut height);
        }
        Ok(lhs)
    }

    #[inline(never)]
    fn collate_suffix(&mut self, mut lhs: Expr) -> PResult<Expr> {
        let mut height = 0;
        while self.eat_kw(Keyword::COLLATE) {
            let (name, end) = self.identifier()?;
            let span = join_span(lhs.span, end);
            lhs = Expr {
                kind: ExprKind::Collate {
                    expr: Box::new(lhs),
                    collation: name,
                },
                span,
            };
            self.cap_chain(&mut lhs, &mut height);
        }
        Ok(lhs)
    }

    fn collate_expr(&mut self) -> PResult<Expr> {
        let mut lhs = self.unary_expr()?;
        let mut height = 0;
        while self.eat_kw(Keyword::COLLATE) {
            let (name, end) = self.identifier()?;
            let span = join_span(lhs.span, end);
            lhs = Expr {
                kind: ExprKind::Collate {
                    expr: Box::new(lhs),
                    collation: name,
                },
                span,
            };
            self.cap_chain(&mut lhs, &mut height);
        }
        Ok(lhs)
    }

    fn unary_expr(&mut self) -> PResult<Expr> {
        self.with_depth_guard(|this| {
            let op = match this.peek().kind {
                TokenKind::Plus => Some(UnaryOp::Plus),
                TokenKind::Minus => Some(UnaryOp::Minus),
                TokenKind::BitNot => Some(UnaryOp::BitNot),
                _ => None,
            };
            if let Some(op) = op {
                let start = this.advance_span();
                let inner = this.unary_expr()?;
                let span = join_span(start, inner.span);
                // `9223372036854775808` has no positive i64
                // representation, so the tokenizer folds it to a Float.
                // Negated, it is exactly i64::MIN — SQLite parses
                // `-9223372036854775808` as an INTEGER literal, not a
                // REAL (spike #59 finding).
                if matches!(op, UnaryOp::Minus) {
                    if let ExprKind::Literal(Literal::Float(f, _)) = inner.kind {
                        if f == 9_223_372_036_854_775_808.0 {
                            return Ok(Expr {
                                kind: ExprKind::Literal(Literal::Integer(i64::MIN)),
                                span,
                            });
                        }
                    }
                }
                return Ok(Expr {
                    kind: ExprKind::Unary {
                        op,
                        expr: Box::new(inner),
                    },
                    span,
                });
            }
            this.postfix_expr()
        })
    }

    /// A primary expression and any subscripts after it (#621, column
    /// dialect only: the tokenizer emits [`TokenKind::LBracket`] only in
    /// subscript mode). `m['k']` is DuckDB's `map_extract_value(m, 'k')`
    /// and parses as that call, so no expression walker sees a new form.
    fn postfix_expr(&mut self) -> PResult<Expr> {
        let expr = self.primary_expr()?;
        if matches!(
            self.peek().kind,
            TokenKind::LBracket | TokenKind::DoubleColon
        ) {
            self.postfix_chain(expr)
        } else {
            Ok(expr)
        }
    }

    /// The subscripts and casts after `expr` (#621, #948). Out of line so
    /// [`Self::postfix_expr`]'s frame, which every nesting level holds,
    /// stays the primary expression's.
    #[inline(never)]
    fn postfix_chain(&mut self, mut expr: Expr) -> PResult<Expr> {
        let mut height = 0;
        while matches!(
            self.peek().kind,
            TokenKind::LBracket | TokenKind::DoubleColon
        ) {
            // #948: `expr::TYPE` (column dialect) is `CAST(expr AS TYPE)`,
            // binding tighter than any operator, as in DuckDB.
            if matches!(self.peek().kind, TokenKind::DoubleColon) {
                expr = self.postfix_cast(expr)?;
                self.cap_chain(&mut expr, &mut height);
                continue;
            }
            self.advance_span();
            let index = self.expr()?;
            let end = self.expect_punct(TokenKind::RBracket, "']' to close the subscript")?;
            let span = join_span(expr.span, end);
            expr = Expr {
                kind: ExprKind::FunctionCall {
                    name: "map_extract_value".to_string(),
                    distinct: false,
                    args: FunctionArgs::List(vec![expr, index]),
                    tail: None,
                },
                span,
            };
            // A subscript chain (`m['a']['b']...`) is as tall as it is
            // long, like an operator chain (#655).
            self.cap_chain(&mut expr, &mut height);
        }
        Ok(expr)
    }

    /// The float literal at the cursor, with its source text (#1027).
    /// Out of line so [`Self::primary_expr`]'s frame, which every nesting
    /// level holds, does not grow by the text.
    #[inline(never)]
    fn float_literal(&mut self) -> PResult<Expr> {
        let tok = self.peek();
        let TokenKind::Float(v, text) = &tok.kind else {
            return Err(ParseFail::Invalid {
                message: format!("expected a float literal, found {:?}", tok.kind),
                span: tok.span,
            });
        };
        let (v, text) = (*v, Some(text.clone()));
        let span = self.advance_span();
        Ok(Expr {
            kind: ExprKind::Literal(Literal::Float(v, text)),
            span,
        })
    }

    // db-core#531: matches on `&self.peek().kind` (a borrow) instead of
    // `self.peek().clone()` up front, so the common Copy-only atoms
    // (numeric/boolean/NULL literals, parens, keywords) never pay for a
    // clone of a token they don't own any heap data from. `String`/
    // `Blob`/`Param`/`Identifier` still clone their one heap-owning
    // field -- exactly the cost `self.peek().clone()` paid for them
    // before, no more -- because `try_tuple_in_subquery` (an outer,
    // speculative caller) can rewind `self.pos` back over this token on
    // a failed parse, so `self.tokens[pos]`'s payload must stay intact
    // for a retry; moving it out in place would corrupt that retry.
    fn primary_expr(&mut self) -> PResult<Expr> {
        match &self.peek().kind {
            TokenKind::Integer(v) => {
                let v = *v;
                let span = self.advance_span();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Integer(v)),
                    span,
                })
            }
            TokenKind::Float(..) => self.float_literal(),
            TokenKind::String(s) => {
                let s = s.clone();
                let span = self.advance_span();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Str(s)),
                    span,
                })
            }
            TokenKind::Blob(b) => {
                let b = (**b).clone();
                let span = self.advance_span();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Blob(b)),
                    span,
                })
            }
            TokenKind::Null => {
                let span = self.advance_span();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::Null),
                    span,
                })
            }
            TokenKind::True => {
                let span = self.advance_span();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::True),
                    span,
                })
            }
            TokenKind::False => {
                let span = self.advance_span();
                Ok(Expr {
                    kind: ExprKind::Literal(Literal::False),
                    span,
                })
            }
            TokenKind::Param(p) => {
                let kind = match p.as_ref() {
                    Param::Anonymous => ParamKind::Anonymous,
                    Param::Numbered(n) => ParamKind::Numbered(*n),
                    Param::Colon(s) => ParamKind::Colon(s.clone()),
                    Param::At(s) => ParamKind::At(s.clone()),
                    Param::Dollar(s) => ParamKind::Dollar(s.clone()),
                };
                let span = self.advance_span();
                Ok(Expr {
                    kind: ExprKind::Param(kind),
                    span,
                })
            }
            TokenKind::Keyword(Keyword::CURRENT_TIME)
            | TokenKind::Keyword(Keyword::CURRENT_DATE)
            | TokenKind::Keyword(Keyword::CURRENT_TIMESTAMP) => {
                self.unsupported("CURRENT_TIME/CURRENT_DATE/CURRENT_TIMESTAMP not yet supported")
            }
            TokenKind::Keyword(Keyword::CASE) => self.case_expr(),
            TokenKind::Keyword(Keyword::CAST) => self.cast_expr(),
            // #1046: `EXTRACT(part FROM x)` (column dialect only: the
            // tokenizer emits this token only in subscript mode).
            TokenKind::Extract => self.extract_expr(),
            TokenKind::Keyword(Keyword::EXISTS) => {
                let start = self.advance_span();
                self.exists_tail(start, false)
            }
            TokenKind::Identifier(name) => {
                let name = name.clone();
                let start = self.advance_span();
                if matches!(self.peek().kind, TokenKind::LParen) {
                    return self.function_call(name, start);
                }
                let mut parts = vec![name];
                while matches!(self.peek().kind, TokenKind::Dot) && parts.len() < 3 {
                    self.advance();
                    let (part, _) = self.identifier()?;
                    parts.push(part);
                }
                let end = self
                    .tokens
                    .get(self.pos.saturating_sub(1))
                    .map_or(start, |t| t.span);
                let span = join_span(start, end);
                // Exactly one, two or three parts (db-core#232): the old
                // wildcard arm also matched `a.b.c.d`, silently dropping
                // the trailing parts, and `unwrap_or_default()` could
                // mint an empty identifier. Moved out of `parts` by
                // value (db-core#486: `parts.as_slice()` forced a
                // `.clone()` of every identifier `String` here -- a
                // second heap copy on top of the one `self.identifier()`/
                // the `Identifier(name)` match already produced --
                // instead of just moving the `String`s `parts` already
                // owns.
                let len = parts.len();
                let mut parts = parts.into_iter();
                let kind = match len {
                    1..=3 => {
                        let catalog = if len == 3 { parts.next() } else { None };
                        let table = if len >= 2 { parts.next() } else { None };
                        let Some(name) = parts.next() else {
                            return self
                                .invalid("a column reference has at most three dotted parts");
                        };
                        ExprKind::Column {
                            catalog,
                            table,
                            name,
                        }
                    }
                    _ => return self.invalid("a column reference has at most three dotted parts"),
                };
                Ok(Expr { kind, span })
            }
            // SQLite treats most keywords as usable function names when
            // followed by `(` (e.g. `replace(...)`, `glob(...)`) — only
            // the handful matched above (CASE/CAST/EXISTS/CURRENT_*)
            // are true reserved words in expression position.
            TokenKind::Keyword(kw) if matches!(self.peek_at(1).kind, TokenKind::LParen) => {
                let kw = *kw;
                let span = self.advance_span();
                self.function_call(format!("{kw:?}"), span)
            }
            TokenKind::LParen => {
                let start = self.advance_span();
                if self.at_query() {
                    let subquery = self.parse_select_stmt()?;
                    if matches!(
                        self.peek().kind,
                        TokenKind::Keyword(Keyword::UNION)
                            | TokenKind::Keyword(Keyword::INTERSECT)
                            | TokenKind::Keyword(Keyword::EXCEPT)
                    ) {
                        return self.unsupported(
                            "compound SELECT (UNION/INTERSECT/EXCEPT) not yet supported",
                        );
                    }
                    let end = self.expect_punct(TokenKind::RParen, "')' to close subquery")?;
                    let span = join_span(start, end);
                    return Ok(Expr {
                        kind: ExprKind::Subquery(Box::new(subquery)),
                        span,
                    });
                }
                let inner = self.expr()?;
                let end = self.expect_punct(TokenKind::RParen, "')' to close expression")?;
                let span = join_span(start, end);
                Ok(Expr {
                    kind: ExprKind::Paren(Box::new(inner)),
                    span,
                })
            }
            TokenKind::LBracket => self.list_literal(),
            other => Err(ParseFail::Invalid {
                message: format!("expected column or expression, found {other:?}"),
                span: self.peek().span,
            }),
        }
    }

    /// A list literal `['a', 'b']` (#827; column dialect only: the
    /// tokenizer emits `LBracket` before an expression only in subscript
    /// mode) is DuckDB's `list_value('a', 'b')`, so no walker sees a new
    /// form. Out of line so `primary_expr`'s frame -- one per nesting
    /// level -- stays small.
    #[inline(never)]
    fn list_literal(&mut self) -> PResult<Expr> {
        let start = self.advance_span();
        let args = if matches!(self.peek().kind, TokenKind::RBracket) {
            Vec::new()
        } else {
            self.expr_list()?
        };
        let end = self.expect_punct(TokenKind::RBracket, "']' to close the list")?;
        Ok(Expr {
            kind: ExprKind::FunctionCall {
                name: "list_value".to_string(),
                distinct: false,
                args: FunctionArgs::List(args),
                tail: None,
            },
            span: join_span(start, end),
        })
    }

    fn function_call(&mut self, name: String, start: Span) -> PResult<Expr> {
        self.expect_punct(TokenKind::LParen, "'(' after function name")?;
        let distinct = self.eat_kw(Keyword::DISTINCT);
        let args = if self.eat_punct(&TokenKind::Star) {
            FunctionArgs::Star
        } else if matches!(self.peek().kind, TokenKind::RParen) {
            FunctionArgs::List(Vec::new())
        } else {
            FunctionArgs::List(self.expr_list()?)
        };
        let mut end = self.expect_punct(TokenKind::RParen, "')' to close function call")?;
        let tail = self.function_tail(&mut end)?;
        let span = join_span(start, {
            end.len = end.len.max(1);
            end
        });
        Ok(Expr {
            kind: ExprKind::FunctionCall {
                name,
                distinct,
                args,
                tail,
            },
            span,
        })
    }

    /// `function_call`'s optional `FILTER (WHERE <expr>)` and `OVER` tails,
    /// kept out of that function's own frame: `function_call` sits on the
    /// stack once per nesting level of `f(f(f(...)))`, and inlining the
    /// filter-predicate/window-spec temporaries into it pushed the
    /// 200-level `MAX_EXPR_DEPTH` probe past a default debug thread stack
    /// (see `deeply_nested_expressions_hit_the_depth_guard_instead_of_
    /// the_stack`). Returns `None` when neither clause is present, so a
    /// plain call like `abs(x)` pays for exactly one `Option<Box<_>>`
    /// worth of space in `ExprKind::FunctionCall`, same as before `FILTER`
    /// existed.
    #[inline(never)]
    fn function_tail(&mut self, end: &mut Span) -> PResult<Option<Box<FunctionTail>>> {
        // `RANGE <bound>` (#308, ADR 0018 §Opcodes): a range-vector
        // selector, e.g. `count_over_time(message) RANGE 5m` --
        // deliberately `RANGE <bound>` rather than the ADR's own
        // illustrative `[5m]`: `[` already opens a quoted identifier in
        // this tokenizer (`scan_quoted_identifier`), so bracket syntax
        // here would collide with that, not extend it. `RANGE` is
        // already a reserved keyword (window frame specs), reused here
        // in a position `window_def` never reaches (it is parsed inside
        // `OVER (...)`'s own parens, not at this tail level).
        let range = if self.eat_kw(Keyword::RANGE) {
            Some(self.scope_bound()?)
        } else {
            None
        };
        if let Some(r) = &range {
            *end = r.span;
        }
        let filter = if self.eat_kw(Keyword::FILTER) {
            self.expect_punct(TokenKind::LParen, "'(' after FILTER")?;
            self.expect_kw(Keyword::WHERE)?;
            let predicate = self.expr()?;
            *end = self.expect_punct(TokenKind::RParen, "')' to close FILTER clause")?;
            Some(predicate)
        } else {
            None
        };
        let over = if self.eat_kw(Keyword::OVER) {
            let (def, over_end) = self.window_def()?;
            *end = over_end;
            Some(def)
        } else {
            None
        };
        if filter.is_none() && over.is_none() && range.is_none() {
            return Ok(None);
        }
        Ok(Some(Box::new(FunctionTail {
            filter,
            over,
            range,
        })))
    }

    /// The window after `OVER`: an inline `(...)`, or the name of one the
    /// `WINDOW` clause further on defines. Returns it with the span of its
    /// last token.
    fn window_def(&mut self) -> PResult<(WindowDef, Span)> {
        if matches!(self.peek().kind, TokenKind::LParen) {
            return self.window_spec(None, 0);
        }
        let TokenKind::Identifier(name) = self.peek().kind.clone() else {
            return self.invalid("expected '(' or a window name after OVER");
        };
        let end = self.peek().span;
        self.advance();
        let after = self.pos;
        let Some((at, clause)) = self.named_window(&name, self.pos) else {
            return self.invalid(format!("no such window: {name}"));
        };
        self.pos = at;
        let (def, _) = self.window_spec(Some(clause), 0)?;
        self.pos = after;
        Ok((def, end))
    }

    /// Where the `(...)` of `name` starts, and where its `WINDOW` clause
    /// does: the first one at or after `from` in the same `SELECT`.
    fn named_window(&self, name: &str, from: usize) -> Option<(usize, usize)> {
        let mut depth = 0_usize;
        let mut clause = None;
        let mut at = from;
        loop {
            match &self.tokens.get(at)?.kind {
                TokenKind::LParen => depth = depth.checked_add(1)?,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                TokenKind::Keyword(Keyword::WINDOW) if depth == 0 => clause = Some(at),
                TokenKind::Identifier(found)
                    if clause.is_some() && depth == 0 && found.eq_ignore_ascii_case(name) =>
                {
                    let open = at.checked_add(2)?;
                    let as_at = at.checked_add(1)?;
                    if matches!(
                        self.tokens.get(as_at)?.kind,
                        TokenKind::Keyword(Keyword::AS)
                    ) {
                        return clause.map(|clause| (open, clause));
                    }
                }
                TokenKind::Eof | TokenKind::Semicolon => return None,
                _ => {}
            }
            at = at.checked_add(1)?;
        }
    }

    /// `WINDOW name AS (...) [, ...]`. Each `OVER name` has read its own
    /// definition already.
    fn window_clause(&mut self) -> PResult<()> {
        let clause = self.pos;
        if !self.eat_kw(Keyword::WINDOW) {
            return Ok(());
        }
        loop {
            if !matches!(self.peek().kind, TokenKind::Identifier(_)) {
                return self.invalid("expected a window name");
            }
            self.advance();
            self.expect_kw(Keyword::AS)?;
            self.window_spec(Some(clause), 0)?;
            if !self.eat_punct(&TokenKind::Comma) {
                return Ok(());
            }
        }
    }

    /// The definition of `name`, which another window extends. `depth`
    /// bounds a chain that names itself.
    fn base_window(&mut self, name: &str, clause: Option<usize>, depth: u8) -> PResult<WindowDef> {
        let back = self.pos;
        let found = self.named_window(name, clause.unwrap_or(self.pos));
        let (Some((at, clause)), Some(depth)) = (found, depth.checked_add(1).filter(|&d| d < 32))
        else {
            return self.invalid(format!("no such window: {name}"));
        };
        self.pos = at;
        let (def, _) = self.window_spec(Some(clause), depth)?;
        self.pos = back;
        Ok(def)
    }

    /// `([base] [PARTITION BY expr, ...] [ORDER BY term, ...] [frame])`.
    /// `clause` is the `WINDOW` clause a base name is looked up in.
    fn window_spec(&mut self, clause: Option<usize>, depth: u8) -> PResult<(WindowDef, Span)> {
        self.expect_punct(TokenKind::LParen, "'(' to open window spec")?;

        let base = match self.peek().kind.clone() {
            TokenKind::Identifier(name) => {
                self.advance();
                let def = self.base_window(&name, clause, depth)?;
                if def.frame.is_some() {
                    return self.invalid(format!(
                        "cannot override frame specification of window: {name}"
                    ));
                }
                Some((name, def))
            }
            _ => None,
        };

        let mut partition_by = Vec::new();
        if self.eat_kw(Keyword::PARTITION) {
            if let Some((name, _)) = &base {
                return self.invalid(format!(
                    "cannot override PARTITION clause of window: {name}"
                ));
            }
            self.expect_kw(Keyword::BY)?;
            partition_by.push(self.expr()?);
            while self.eat_punct(&TokenKind::Comma) {
                partition_by.push(self.expr()?);
            }
        }

        let mut order_by = Vec::new();
        if self.eat_kw(Keyword::ORDER) {
            if let Some((name, def)) = &base {
                if !def.order_by.is_empty() {
                    return self
                        .invalid(format!("cannot override ORDER BY clause of window: {name}"));
                }
            }
            self.expect_kw(Keyword::BY)?;
            order_by.push(self.ordering_term()?);
            while self.eat_punct(&TokenKind::Comma) {
                order_by.push(self.ordering_term()?);
            }
        }
        if let Some((_, def)) = base {
            partition_by = def.partition_by;
            if order_by.is_empty() {
                order_by = def.order_by;
            }
        }

        let frame = self.window_frame()?;
        let end = self.expect_punct(TokenKind::RParen, "')' to close window spec")?;
        Ok((
            WindowDef {
                partition_by,
                order_by,
                frame,
            },
            end,
        ))
    }

    fn window_frame(&mut self) -> PResult<Option<WindowFrame>> {
        let unit = if self.eat_kw(Keyword::ROWS) {
            FrameUnit::Rows
        } else if self.eat_kw(Keyword::RANGE) {
            FrameUnit::Range
        } else if self.eat_kw(Keyword::GROUPS) {
            FrameUnit::Groups
        } else {
            return Ok(None);
        };
        let (start, end) = if self.eat_kw(Keyword::BETWEEN) {
            let start = self.frame_bound()?;
            self.expect_kw(Keyword::AND)?;
            (start, self.frame_bound()?)
        } else {
            (self.frame_bound()?, FrameBound::CurrentRow)
        };
        // The order sqlite3 requires of the two ends.
        let rank = |bound: &FrameBound| match bound {
            FrameBound::UnboundedPreceding => 0,
            FrameBound::Preceding(_) => 1,
            FrameBound::CurrentRow => 2,
            FrameBound::Following(_) => 3,
            FrameBound::UnboundedFollowing => 4,
        };
        if rank(&start) == 4 || rank(&end) == 0 || rank(&start) > rank(&end) {
            return self.unsupported("unsupported frame specification");
        }
        let exclude = if self.eat_word("EXCLUDE") {
            if self.eat_word("NO") {
                self.expect_word("OTHERS")?;
                Some(FrameExclude::NoOthers)
            } else if self.eat_word("CURRENT") {
                self.expect_word("ROW")?;
                Some(FrameExclude::CurrentRow)
            } else if self.eat_word("GROUP") {
                Some(FrameExclude::Group)
            } else {
                self.expect_word("TIES")?;
                Some(FrameExclude::Ties)
            }
        } else {
            None
        };
        Ok(Some(WindowFrame {
            unit,
            start,
            end,
            exclude,
        }))
    }

    fn frame_bound(&mut self) -> PResult<FrameBound> {
        if self.eat_word("UNBOUNDED") {
            return if self.eat_word("PRECEDING") {
                Ok(FrameBound::UnboundedPreceding)
            } else {
                self.expect_word("FOLLOWING")?;
                Ok(FrameBound::UnboundedFollowing)
            };
        }
        if self.eat_word("CURRENT") {
            self.expect_word("ROW")?;
            return Ok(FrameBound::CurrentRow);
        }
        let offset = Box::new(self.expr()?);
        if self.eat_word("PRECEDING") {
            Ok(FrameBound::Preceding(offset))
        } else {
            self.expect_word("FOLLOWING")?;
            Ok(FrameBound::Following(offset))
        }
    }

    /// Eats the next token when it reads `word`, keyword or not.
    fn eat_word(&mut self, word: &str) -> bool {
        let token = self.peek();
        let found = match &token.kind {
            TokenKind::Identifier(name) => name.eq_ignore_ascii_case(word),
            TokenKind::Keyword(keyword) => format!("{keyword:?}").eq_ignore_ascii_case(word),
            _ => false,
        };
        if found {
            self.advance();
        }
        found
    }

    fn expect_word(&mut self, word: &str) -> PResult<()> {
        if self.eat_word(word) {
            Ok(())
        } else {
            self.invalid(format!("expected {word}"))
        }
    }

    fn case_expr(&mut self) -> PResult<Expr> {
        let start = self.advance_span(); // CASE
        let operand = if self.at_kw(Keyword::WHEN) {
            None
        } else {
            Some(Box::new(self.expr()?))
        };
        let mut whens = Vec::new();
        while self.eat_kw(Keyword::WHEN) {
            let cond = self.expr()?;
            self.expect_kw(Keyword::THEN)?;
            let res = self.expr()?;
            whens.push((cond, res));
        }
        if whens.is_empty() {
            return self.invalid("expected WHEN in CASE expression");
        }
        let else_ = if self.eat_kw(Keyword::ELSE) {
            Some(Box::new(self.expr()?))
        } else {
            None
        };
        let end = self.expect_kw(Keyword::END)?;
        Ok(Expr {
            kind: ExprKind::Case {
                operand,
                whens,
                else_,
            },
            span: join_span(start, end),
        })
    }

    fn cast_expr(&mut self) -> PResult<Expr> {
        let start = self.advance_span(); // CAST
        self.expect_punct(TokenKind::LParen, "'(' after CAST")?;
        let inner = self.expr()?;
        self.expect_kw(Keyword::AS)?;
        let type_name = self.type_name()?;
        let end = self.expect_punct(TokenKind::RParen, "')' to close CAST")?;
        Ok(Expr {
            kind: ExprKind::Cast {
                expr: Box::new(inner),
                type_name,
            },
            span: join_span(start, end),
        })
    }

    /// `EXTRACT(part FROM x)` (column dialect, #1046): lowered to the
    /// `date_part(part, x)` call, so no expression walker sees a new form.
    /// The token only exists in the column dialect's tokenizer; in
    /// sqlite3's dialect `extract` stays an identifier, and a call to it
    /// fails as an unknown function, as sqlite3 does.
    fn extract_expr(&mut self) -> PResult<Expr> {
        let start = self.advance_span(); // EXTRACT
        self.expect_punct(TokenKind::LParen, "'(' after EXTRACT")?;
        let (part, part_span) = self.identifier()?;
        self.expect_kw(Keyword::FROM)?;
        let value = self.expr()?;
        let end = self.expect_punct(TokenKind::RParen, "')' to close EXTRACT")?;
        Ok(Expr {
            kind: ExprKind::FunctionCall {
                name: "date_part".to_string(),
                distinct: false,
                args: FunctionArgs::List(vec![
                    Expr {
                        kind: ExprKind::Literal(Literal::Str(part)),
                        span: part_span,
                    },
                    value,
                ]),
                tail: None,
            },
            span: join_span(start, end),
        })
    }

    /// `type-name ::= identifier { identifier } [ "(" NUMBER [ "," NUMBER ] ")" ]`
    fn type_name(&mut self) -> PResult<String> {
        let (first, _) = self.identifier()?;
        let mut parts = vec![first];
        while let TokenKind::Identifier(_) = self.peek().kind {
            let (part, _) = self.identifier()?;
            parts.push(part);
        }
        let mut name = parts.join(" ");
        if self.eat_punct(&TokenKind::LParen) {
            let n1 = self.number_literal()?;
            name.push('(');
            name.push_str(&n1);
            if self.eat_punct(&TokenKind::Comma) {
                let n2 = self.number_literal()?;
                name.push_str(", ");
                name.push_str(&n2);
            }
            self.expect_punct(TokenKind::RParen, "')' to close type size")?;
            name.push(')');
        }
        Ok(name)
    }

    /// `expr` cast by the `::TYPE` at the cursor (#948). Out of line so
    /// [`Self::postfix_expr`]'s frame, which every nesting level holds,
    /// does not grow by it.
    #[inline(never)]
    fn postfix_cast(&mut self, expr: Expr) -> PResult<Expr> {
        self.advance_span();
        let (type_name, end) = self.postfix_type_name()?;
        let span = join_span(expr.span, end);
        Ok(Expr {
            kind: ExprKind::Cast {
                expr: Box::new(expr),
                type_name,
            },
            span,
        })
    }

    /// The type after `::` (#948): one word and an optional size, so that
    /// in `x::DOUBLE d` the `d` stays an alias (a `CAST`'s type may run to
    /// several words, as `DOUBLE PRECISION`).
    fn postfix_type_name(&mut self) -> PResult<(String, Span)> {
        let (mut name, mut end) = self.identifier()?;
        if self.eat_punct(&TokenKind::LParen) {
            let n1 = self.number_literal()?;
            name.push('(');
            name.push_str(&n1);
            if self.eat_punct(&TokenKind::Comma) {
                let n2 = self.number_literal()?;
                name.push_str(", ");
                name.push_str(&n2);
            }
            end = self.expect_punct(TokenKind::RParen, "')' to close type size")?;
            name.push(')');
        }
        Ok((name, end))
    }

    fn number_literal(&mut self) -> PResult<String> {
        match self.peek().kind.clone() {
            TokenKind::Integer(v) => {
                self.advance();
                Ok(v.to_string())
            }
            other => {
                let span = self.peek().span;
                Err(ParseFail::Invalid {
                    message: format!("expected number, found {other:?}"),
                    span,
                })
            }
        }
    }

    fn expr_list(&mut self) -> PResult<Vec<Expr>> {
        let mut list = vec![self.expr()?];
        while self.eat_punct(&TokenKind::Comma) {
            list.push(self.expr()?);
        }
        Ok(list)
    }
}

/// A NULL literal at `span`: what a refused, too-tall operand is replaced
/// with while parsing continues to the error at the end (#655).
#[inline(never)]
fn null_leaf(span: Span) -> Expr {
    Expr {
        kind: ExprKind::Literal(Literal::Null),
        span,
    }
}

/// The height of `e`'s expression tree (a leaf is 1), walked with an
/// explicit stack so measuring a tall tree cannot overflow either.
/// Subqueries count as leaves: their own expressions were capped as they
/// were parsed.
#[inline(never)]
fn expr_height(e: &Expr) -> usize {
    let mut max = 0;
    let mut stack = vec![(e, 1_usize)];
    while let Some((e, h)) = stack.pop() {
        max = max.max(h);
        // sqlite3 has no parenthesis node: `((x))` is as tall as `x`.
        let below = if matches!(e.kind, ExprKind::Paren(_)) {
            h
        } else {
            h.saturating_add(1)
        };
        stack.extend(children(e).into_iter().map(|child| (child, below)));
    }
    max
}

/// `e`'s direct sub-expressions (subqueries excluded).
pub(crate) fn children(e: &Expr) -> Vec<&Expr> {
    match &e.kind {
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. }
        | ExprKind::Collate { expr, .. }
        | ExprKind::Paren(expr)
        | ExprKind::InSubquery { expr, .. } => vec![expr],
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => vec![lhs, rhs],
        ExprKind::Between { expr, lo, hi, .. } => vec![expr, lo, hi],
        ExprKind::In { expr, list, .. } => std::iter::once(&**expr).chain(list).collect(),
        ExprKind::Like {
            expr,
            pattern,
            escape,
            ..
        } => [Some(&**expr), Some(&**pattern), escape.as_deref()]
            .into_iter()
            .flatten()
            .collect(),
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => operand
            .as_deref()
            .into_iter()
            .chain(whens.iter().flat_map(|(w, t)| [w, t]))
            .chain(else_.as_deref())
            .collect(),
        ExprKind::FunctionCall {
            args: FunctionArgs::List(list),
            ..
        }
        | ExprKind::InSubqueryMulti { exprs: list, .. } => list.iter().collect(),
        _ => Vec::new(),
    }
}

fn bin(op: BinaryOp, lhs: Expr, rhs: Expr) -> Expr {
    let span = join_span(lhs.span, rhs.span);
    Expr {
        kind: ExprKind::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        },
        span,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tokenizer::Tokenizer;
    use super::*;

    fn parser(sql: &str) -> Parser {
        Parser::new(Tokenizer::tokenize(sql))
    }

    // parser_row_grammar_schema_or_identifier_7e08d90c (#924):
    // self.at_kw(Keyword::TEMP) && matches!(self.peek_at(1).kind, TokenKind::Dot)
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_schema_or_identifier_7e08d90c__v1_temp_dot_is_the_schema() {
        let r = parser("temp.t").table_ref().unwrap();
        assert_eq!(r.name(), Some("temp.t"));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_schema_or_identifier_7e08d90c__v2_other_word_is_an_identifier() {
        let r = parser("x.t").table_ref().unwrap();
        assert_eq!(r.name(), Some("x.t"));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_schema_or_identifier_7e08d90c__v3_temp_without_dot_is_not_a_schema()
    {
        // `temp` alone is the keyword, not a table name, as in sqlite3.
        assert!(parser("temp").table_ref().is_err());
    }

    // parser_row_grammar_table_ref_dcadaafb (#924):
    // alias.is_none() && schema.is_none() -- an attached table's implied
    // alias is its bare name.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_dcadaafb__v1_attached_table_is_aliased_by_its_name() {
        let r = parser("x.t").table_ref().unwrap();
        assert_eq!(r.alias.as_deref(), Some("t"));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_dcadaafb__v2_written_alias_wins() {
        let r = parser("x.t AS a").table_ref().unwrap();
        assert_eq!(r.alias.as_deref(), Some("a"));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_dcadaafb__v3_column_dialect_schema_gets_no_alias() {
        // The column dialect keeps the schema apart; a dotted quoted
        // table name under it is not an attached table.
        let r = parser("s.\"a.b\"").column_dialect().table_ref().unwrap();
        assert_eq!(r.schema.as_deref(), Some("s"));
        assert_eq!(r.alias, None);
    }

    // parser_row_grammar_parse_create_view_stmt_97d82d58 (`has_param`) (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_view_stmt_97d82d58__v1_parameter_in_view_body_is_refused(
    ) {
        for sql in [
            "CREATE VIEW v AS SELECT ?",
            "CREATE VIEW v AS SELECT 1 WHERE 1 = ?2",
            "CREATE VIEW v AS SELECT :a",
        ] {
            let err = parser(sql).parse_create_view_stmt().unwrap_err();
            assert!(
                matches!(err, ParseFail::Invalid { ref message, .. }
                    if message == "parameters are not allowed in views"),
                "{sql}"
            );
        }
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_view_stmt_97d82d58__v2_view_without_parameter_parses()
    {
        parser("CREATE VIEW v AS SELECT 1 WHERE 'a?' = 'b'")
            .parse_create_view_stmt()
            .unwrap();
    }

    // parser_row_grammar_parse_create_view_stmt_c684abf3 (#946):
    // `let Some(schema) = self.foreign_schema.take()` -- a view body may
    // only read the `main` database.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_view_stmt_c684abf3__v1_other_database_is_refused() {
        for sql in [
            "CREATE VIEW v AS SELECT * FROM r.t",
            "CREATE VIEW v AS SELECT * FROM temp.t",
            "CREATE VIEW v AS SELECT * FROM t WHERE a IN (SELECT a FROM r.t)",
        ] {
            let err = parser(sql).parse_create_view_stmt().unwrap_err();
            assert!(
                matches!(err, ParseFail::Invalid { ref message, .. }
                    if message.starts_with("view v cannot reference objects in database ")),
                "{sql}"
            );
        }
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_view_stmt_c684abf3__v2_main_or_unqualified_parses() {
        for sql in [
            "CREATE VIEW v AS SELECT * FROM main.t",
            "CREATE VIEW v AS SELECT * FROM MAIN.t",
            "CREATE VIEW v AS SELECT * FROM t",
        ] {
            parser(sql).parse_create_view_stmt().unwrap();
        }
    }

    // parser_row_grammar_table_ref_53559182 (#946):
    // `!name.eq_ignore_ascii_case("main")` -- only another schema is
    // remembered for `CREATE VIEW` to refuse.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_53559182__v1_other_schema_is_remembered() {
        let mut p = parser("r.t");
        p.table_ref().unwrap();
        assert_eq!(p.foreign_schema.as_deref(), Some("r"));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_53559182__v2_main_is_not_remembered() {
        let mut p = parser("main.t");
        p.table_ref().unwrap();
        assert_eq!(p.foreign_schema, None);
    }

    /// `t0, t1, ...`: a FROM clause body of `n` comma-joined tables.
    fn tables(n: usize) -> String {
        (0..n)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    // parser_row_grammar_parse_from_clause_cb01d42e:
    // `!self.column && joins.len() >= MAX_JOIN_TABLES` (#877).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_from_clause_cb01d42e__v1_65_tables_are_refused() {
        let err = parser(&tables(65)).parse_from_clause().unwrap_err();
        assert!(
            matches!(err, ParseFail::Invalid { ref message, .. }
                if message == "at most 64 tables in a join"),
            "{err:?}"
        );
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_from_clause_cb01d42e__v2_the_column_dialect_has_no_limit() {
        let from = parser(&tables(65))
            .column_dialect()
            .parse_from_clause()
            .unwrap();
        assert_eq!(from.joins.len(), 64);
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_from_clause_cb01d42e__v3_64_tables_parse() {
        let from = parser(&tables(64)).parse_from_clause().unwrap();
        assert_eq!(from.joins.len(), 63);
    }

    // parser_row_grammar_table_ref_930705dc (`table_ref`):
    // `name.eq_ignore_ascii_case("unnest") && alias.is_none()` (#802).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_930705dc__v1_unnest_without_alias_parses() {
        let table = parser("UNNEST(x)").table_ref().unwrap();
        assert!(matches!(table.kind, TableRefKind::Unnest { .. }));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_930705dc__v2_unnest_named_like_an_alias_is_a_table_function(
    ) {
        assert!(parser("unnest u(x)").table_ref().is_err());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_930705dc__v3_other_table_functions_are_unsupported() {
        assert!(parser("generate_series(1, 3)").table_ref().is_err());
    }

    // parser_row_grammar_unnest_ref_d9e96fdf (`!self.column`) (#650).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_unnest_ref_d9e96fdf__v1_row_dialect_refuses_an_alias_column_list() {
        for sql in ["UNNEST(x) AS l(label)", "UNNEST(x) l(label)"] {
            let err = parser(sql).table_ref().unwrap_err();
            assert!(
                matches!(err, ParseFail::Invalid { ref message, .. }
                    if message == "near \"(\": syntax error"),
                "{sql}"
            );
        }
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_unnest_ref_d9e96fdf__v2_column_dialect_reads_it() {
        let table = parser("UNNEST(x) AS l(label)")
            .column_dialect()
            .table_ref()
            .unwrap();
        assert!(matches!(table.kind, TableRefKind::Unnest { .. }));
    }

    // parser_row_grammar_unnest_ref_74b9a9cc (`unnest_ref`):
    // `alias.is_some() && matches!(self.peek().kind, TokenKind::LParen)` (#802).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_unnest_ref_74b9a9cc__v1_alias_with_column_list() {
        let table = parser("UNNEST(x) AS l(label)")
            .column_dialect()
            .table_ref()
            .unwrap();
        assert!(matches!(
            table.kind,
            TableRefKind::Unnest { column: Some(c), .. } if c == "label"
        ));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_unnest_ref_74b9a9cc__v2_alias_without_column_list() {
        let table = parser("UNNEST(x) AS l").table_ref().unwrap();
        assert!(matches!(
            table.kind,
            TableRefKind::Unnest { column: None, .. }
        ));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_unnest_ref_74b9a9cc__v3_column_list_without_alias_is_left_unread() {
        let mut p = parser("UNNEST(x) (label)");
        let table = p.table_ref().unwrap();
        assert!(matches!(
            table.kind,
            TableRefKind::Unnest { column: None, .. }
        ));
        assert!(matches!(p.peek().kind, TokenKind::LParen));
    }

    // parser_row_grammar_parse_create_view_stmt_fa25776a (`parse_create_view_stmt`):
    // `self.at_kw(Keyword::TEMP) || self.at_kw(Keyword::TEMPORARY)` -- MC/DC
    // vectors (`mcdc__<id>__vN`, joined to tests/mcdc/obligations.json by
    // `make test-mcdc`).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_view_stmt_fa25776a__v1_temp_is_unsupported() {
        assert!(parser("CREATE TEMP VIEW v AS SELECT a FROM t")
            .parse_create_view_stmt()
            .is_err());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_view_stmt_fa25776a__v2_temporary_is_unsupported() {
        assert!(parser("CREATE TEMPORARY VIEW v AS SELECT a FROM t")
            .parse_create_view_stmt()
            .is_err());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_view_stmt_fa25776a__v3_plain_view_parses() {
        assert!(parser("CREATE VIEW v AS SELECT a FROM t")
            .parse_create_view_stmt()
            .is_ok());
    }

    // parser_row_grammar_parse_scope_clause_6911cfb8 (`parse_scope_clause`):
    // `since.is_none() && until.is_none()`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_scope_clause_6911cfb8__v1_neither_bound_is_none() {
        assert!(matches!(parser("").parse_scope_clause(), Ok(None)));
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_scope_clause_6911cfb8__v2_since_alone_is_some() {
        let scope = parser("SINCE 1h").parse_scope_clause().unwrap().unwrap();
        assert!(scope.since.is_some() && scope.until.is_none());
    }
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_scope_clause_6911cfb8__v3_until_alone_is_some() {
        let scope = parser("UNTIL 1h").parse_scope_clause().unwrap().unwrap();
        assert!(scope.since.is_none() && scope.until.is_some());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_280`, `parse_insert_stmt`'s
    /// decision `self.at_kw(SELECT) || self.at_kw(WITH)`): leaf A true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_insert_stmt_0904dcee__v1_select_source() {
        assert!(parser("INSERT INTO t SELECT * FROM u")
            .parse_insert_stmt()
            .is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_280`): both leaves
    /// false — neither VALUES/DEFAULT VALUES nor SELECT/WITH follows.
    /// Independence pair for A against
    /// `mcdc__parser_row_grammar_parse_insert_stmt_0904dcee__v1_select_source`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_insert_stmt_0904dcee__v2_neither_select_nor_with() {
        assert!(parser("INSERT INTO t FROM u").parse_insert_stmt().is_err());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_280`): leaf B true,
    /// leaf A false. Independence pair for B against
    /// `mcdc__parser_row_grammar_parse_insert_stmt_0904dcee__v2_neither_select_nor_with`. #375 landed
    /// non-recursive `WITH`, so this now parses successfully instead of
    /// erroring out on the (then-)unimplemented WITH clause — the leaf
    /// still exercises the WITH branch of `grammar_280`'s decision, just
    /// via an `Ok` result now.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_insert_stmt_0904dcee__v3_with_source() {
        assert!(parser("INSERT INTO t WITH x AS (SELECT 1) SELECT 1")
            .parse_insert_stmt()
            .is_ok());
    }

    /// #409: the first VALUES row's end span used to come from
    /// `first_row.last().expect(...)`, now from a safe `map_or` fallback.
    /// Regression guard that the span computation is unchanged for the
    /// common case.
    #[test]
    fn insert_values_single_row_span_ends_at_last_value_expr() {
        let sql = "INSERT INTO t VALUES (1)";
        let insert = parser(sql).parse_insert_stmt().unwrap();
        // `end` comes from the last value expr's span, not the closing paren.
        assert_eq!(insert.span.len, u32::try_from(sql.len() - 1).unwrap());
    }

    /// #647: `//` is DuckDB's integer division in the column dialect, as
    /// tight as `*`; two `/` with a space between are not it, and the row
    /// dialect (sqlite3 has no `//`) refuses it.
    #[test]
    fn double_slash_is_integer_division_in_the_column_dialect_only() {
        let column = |sql: &str| parser(sql).column_dialect().parse_select_stmt();
        let select = column("SELECT a + b // c FROM t").unwrap();
        let ResultColumn::Expr { expr, .. } = &select.columns[0] else {
            panic!("expected an expression");
        };
        let ExprKind::Binary {
            op: BinaryOp::Add,
            rhs,
            ..
        } = &expr.kind
        else {
            panic!("expected `a + (b // c)`: {expr:?}");
        };
        assert!(matches!(
            rhs.kind,
            ExprKind::Binary {
                op: BinaryOp::IntDiv,
                ..
            }
        ));
        assert!(column("SELECT a / / c FROM t").is_err());
        assert!(parser("SELECT a // c FROM t").parse_select_stmt().is_err());
    }

    // parser_row_grammar_consume_binary_op_7b880e0b (#647):
    // `self.column && op == BinaryOp::Div && self.next_is_adjacent_slash()`.
    fn first_op(sql: &str) -> Option<BinaryOp> {
        let select = parser(sql).column_dialect().parse_select_stmt().ok()?;
        match &select.columns.first()? {
            ResultColumn::Expr { expr, .. } => match &expr.kind {
                ExprKind::Binary { op, .. } => Some(*op),
                _ => None,
            },
            _ => None,
        }
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_consume_binary_op_7b880e0b__v1_column_double_slash_is_int_div() {
        assert_eq!(first_op("SELECT a // b FROM t"), Some(BinaryOp::IntDiv));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_consume_binary_op_7b880e0b__v2_row_dialect_keeps_two_slashes() {
        assert!(parser("SELECT a // b FROM t").parse_select_stmt().is_err());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_consume_binary_op_7b880e0b__v3_other_op_before_a_slash_is_not_int_div(
    ) {
        assert_eq!(first_op("SELECT a %/ b FROM t"), None);
        assert_eq!(first_op("SELECT a % b FROM t"), Some(BinaryOp::Mod));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_consume_binary_op_7b880e0b__v4_spaced_slashes_are_not_int_div() {
        assert_eq!(first_op("SELECT a / / b FROM t"), None);
        assert_eq!(first_op("SELECT a / b FROM t"), Some(BinaryOp::Div));
    }

    fn insert_select(sql: &str) -> Select {
        match parser(sql).parse_insert_stmt().unwrap().source {
            InsertSource::Select(select) => *select,
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn cte_names(select: &Select) -> Vec<String> {
        select
            .with_clause
            .as_ref()
            .map(|w| w.ctes.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default()
    }

    /// #939: a leading `WITH` feeds the INSERT's SELECT, ahead of its own
    /// CTEs; the statement's span starts at `WITH`.
    #[test]
    fn with_before_insert_goes_to_the_select_ahead_of_its_own_ctes() {
        let sql = "WITH w AS (SELECT 1) INSERT INTO t SELECT * FROM w";
        let insert = parser(sql).parse_insert_stmt().unwrap();
        assert_eq!(insert.span.offset, 0);
        assert_eq!(cte_names(&insert_select(sql)), ["w"]);
        let merged = insert_select(
            "WITH o AS (SELECT 1) INSERT INTO t WITH i AS (SELECT * FROM o) SELECT * FROM i",
        );
        assert_eq!(cte_names(&merged), ["o", "i"]);
    }

    /// #939: a name defined both before INSERT and in the SELECT keeps two
    /// scopes: the SELECT becomes a subquery under the outer `WITH`.
    #[test]
    fn with_before_insert_clashing_with_the_selects_own_cte_nests() {
        let outer = insert_select(
            "WITH o AS (SELECT 1) INSERT INTO t WITH o AS (SELECT 2) SELECT * FROM o",
        );
        assert_eq!(cte_names(&outer), ["o"]);
        assert!(matches!(outer.columns.as_slice(), [ResultColumn::Star]));
        let Some(TableRefKind::Subquery(inner)) = outer.from.as_ref().map(|f| &f.first.kind) else {
            panic!("expected a FROM-subquery: {outer:?}");
        };
        assert_eq!(cte_names(inner), ["o"]);
    }

    #[test]
    fn with_before_insert_values_becomes_a_union_all_select() {
        // #940: the rows become `SELECT … UNION ALL SELECT …` under the WITH.
        let select = insert_select("WITH w AS (SELECT 1) INSERT INTO t VALUES (1), (2), (3)");
        assert_eq!(cte_names(&select), ["w"]);
        assert_eq!(select.compound.len(), 2);
        assert!(select
            .compound
            .iter()
            .all(|arm| arm.op == CompoundOp::UnionAll && arm.from.is_none()));
        // DEFAULT VALUES: nothing a CTE could feed.
        let insert = parser("WITH w AS (SELECT 1) INSERT INTO t DEFAULT VALUES")
            .parse_insert_stmt()
            .unwrap();
        assert!(matches!(insert.source, InsertSource::DefaultValues));
    }

    /// #940: a WITH before UPDATE/DELETE is given to every subquery in the
    /// statement's expressions; the target stays the named table.
    #[test]
    fn with_before_update_and_delete_feeds_their_subqueries() {
        let update = parser(
            "WITH w AS (SELECT 1 AS id) UPDATE t SET a = (SELECT id FROM w) \
             WHERE b IN (SELECT id FROM w)",
        )
        .parse_update_stmt()
        .unwrap();
        assert_eq!(update.table, "t");
        let ExprKind::Subquery(set) = &update.assignments[0].value.kind else {
            panic!("expected a scalar subquery");
        };
        assert_eq!(cte_names(set), ["w"]);
        let Some(ExprKind::InSubquery { subquery, .. }) =
            update.where_clause.as_ref().map(|w| &w.kind)
        else {
            panic!("expected IN (SELECT …)");
        };
        assert_eq!(cte_names(subquery), ["w"]);
        let delete =
            parser("WITH w AS (SELECT 1 AS id) DELETE FROM t WHERE EXISTS (SELECT 1 FROM w)")
                .parse_delete_stmt()
                .unwrap();
        let Some(ExprKind::Exists { subquery, .. }) = delete.where_clause.as_ref().map(|w| &w.kind)
        else {
            panic!("expected EXISTS");
        };
        assert_eq!(cte_names(subquery), ["w"]);
    }

    /// #368 tagged MC/DC vector (obligation `grammar_474`,
    /// `check_no_conflict_clause`'s decision `self.at_kw(ON) &&
    /// matches!(peek_at(1).kind, Keyword(CONFLICT))`): both leaves true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_check_no_conflict_clause_41b4dbc1__v1_on_conflict() {
        assert!(parser("ON CONFLICT").check_no_conflict_clause().is_err());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_474`): both leaves
    /// false. Independence pair for A against
    /// `mcdc__parser_row_grammar_check_no_conflict_clause_41b4dbc1__v1_on_conflict`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_check_no_conflict_clause_41b4dbc1__v2_no_on() {
        assert!(parser("NOT NULL").check_no_conflict_clause().is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_474`): leaf A true,
    /// leaf B false — `ON` not followed by `CONFLICT`. Independence pair
    /// for B against `mcdc__parser_row_grammar_check_no_conflict_clause_41b4dbc1__v1_on_conflict`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_check_no_conflict_clause_41b4dbc1__v3_on_but_not_conflict() {
        assert!(parser("ON DELETE").check_no_conflict_clause().is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_484`,
    /// `parse_create_table_stmt`'s decision `self.at_kw(TEMP) ||
    /// self.at_kw(TEMPORARY)`): leaf A true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_table_stmt_fa25776a__v1_temp() {
        assert!(parser("CREATE TEMP TABLE t (a)")
            .parse_create_table_stmt()
            .is_err());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_484`): both leaves
    /// false. Independence pair for A against
    /// `mcdc__parser_row_grammar_parse_create_table_stmt_fa25776a__v1_temp`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_table_stmt_fa25776a__v2_neither() {
        assert!(parser("CREATE TABLE t (a INTEGER)")
            .parse_create_table_stmt()
            .is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_484`): leaf B true,
    /// leaf A false. Independence pair for B against
    /// `mcdc__parser_row_grammar_parse_create_table_stmt_fa25776a__v2_neither`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_table_stmt_fa25776a__v3_temporary() {
        assert!(parser("CREATE TEMPORARY TABLE t (a)")
            .parse_create_table_stmt()
            .is_err());
    }

    /// MC/DC vector (obligation `grammar_803`, `parse_create_view_stmt`'s
    /// decision `self.at_kw(TEMP) || self.at_kw(TEMPORARY)` — same shape
    /// as `grammar_484`'s, at a distinct call site for CREATE VIEW): leaf
    /// A true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_index_stmt_0912c65b__v1_temp() {
        assert!(parser("CREATE TEMP VIEW v AS SELECT 1")
            .parse_create_view_stmt()
            .is_err());
    }

    /// MC/DC vector (obligation `grammar_803`): both leaves false.
    /// Independence pair for A against `mcdc__parser_row_grammar_parse_create_index_stmt_0912c65b__v1_temp`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_index_stmt_0912c65b__v2_neither() {
        assert!(parser("CREATE VIEW v AS SELECT 1")
            .parse_create_view_stmt()
            .is_ok());
    }

    /// MC/DC vector (obligation `grammar_803`): leaf B true, leaf A
    /// false. Independence pair for B against
    /// `mcdc__parser_row_grammar_parse_create_index_stmt_0912c65b__v2_neither`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_create_index_stmt_0912c65b__v3_temporary() {
        assert!(parser("CREATE TEMPORARY VIEW v AS SELECT 1")
            .parse_create_view_stmt()
            .is_err());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_617`,
    /// `opt_column_constraint`'s `GENERATED ALWAYS AS` decision
    /// `self.at_kw(GENERATED) || (self.at_kw(AS) &&
    /// matches!(peek_at(1).kind, LParen))`): leaf A (`GENERATED`) true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_opt_column_constraint_a9e8974b__v1_generated() {
        assert!(parser("GENERATED ALWAYS AS (1)")
            .opt_column_constraint()
            .is_err());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_617`): all three
    /// leaves false — no recognized constraint at all. Independence pair
    /// for A against `mcdc__parser_row_grammar_opt_column_constraint_a9e8974b__v1_generated`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_opt_column_constraint_a9e8974b__v2_neither_generated_nor_as() {
        assert_eq!(parser("").opt_column_constraint().unwrap(), None);
    }

    /// #368 tagged MC/DC vector (obligation `grammar_617`): leaf A
    /// false, leaves B (`AS`) and C (`LParen` follows `AS`) both true.
    /// Independence pair for B and C together against
    /// `mcdc__parser_row_grammar_opt_column_constraint_a9e8974b__v2_neither_generated_nor_as`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_opt_column_constraint_a9e8974b__v3_as_with_paren() {
        assert!(parser("AS (1)").opt_column_constraint().is_err());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_617`): leaf A false,
    /// leaf B (`AS`) true, leaf C (`LParen` follows `AS`) false --
    /// independence pair for C against `mcdc__parser_row_grammar_opt_column_constraint_a9e8974b__v3_as_with_paren`.
    /// `AS` alone (no following expression) isn't itself a recognized
    /// constraint, so this falls through to `named`'s check instead.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_opt_column_constraint_a9e8974b__v4_as_without_paren() {
        assert_eq!(parser("AS").opt_column_constraint().unwrap(), None);
    }

    /// MC/DC vector (obligation `grammar_948`, `parse_pragma_stmt`'s
    /// decision `name.eq_ignore_ascii_case("integrity_check") ||
    /// name.eq_ignore_ascii_case("quick_check")`): leaf A true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_pragma_stmt_b9f737af__v1_integrity_check() {
        assert!(parser("PRAGMA integrity_check").parse_pragma_stmt().is_ok());
    }

    /// MC/DC vector (obligation `grammar_948`): both leaves false.
    /// Independence pair for A against
    /// `mcdc__parser_row_grammar_parse_pragma_stmt_b9f737af__v1_integrity_check`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_pragma_stmt_b9f737af__v2_neither() {
        assert!(parser("PRAGMA journal_mode = WAL")
            .parse_pragma_stmt()
            .is_ok());
    }

    /// MC/DC vector (obligation `grammar_948`): leaf B true, leaf A
    /// false. Independence pair for B against
    /// `mcdc__parser_row_grammar_parse_pragma_stmt_b9f737af__v2_neither`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_pragma_stmt_b9f737af__v3_quick_check() {
        assert!(parser("PRAGMA quick_check").parse_pragma_stmt().is_ok());
    }

    /// MC/DC vectors (obligation `grammar_1107`, `parse_select_stmt`'s
    /// `WITH ... INSERT/UPDATE/DELETE` decision `with_clause.is_some()
    /// && (self.at_kw(INSERT) || self.at_kw(UPDATE) ||
    /// self.at_kw(DELETE))`, 4 leaves / 5 required vectors): baseline,
    /// all four leaves false (`WITH` present, next token `SELECT`) —
    /// parses cleanly. Distinguishing `ParseFail::Unsupported` (this
    /// decision true) from `ParseFail::Invalid` (false, falling through
    /// to `expect_kw(SELECT)`) matters here: whenever the leading-token
    /// leaf (B/C/D) is true, the statement errors either way — as
    /// `Unsupported` if this decision is true, or as a generic `Invalid`
    /// "expected SELECT" if `with_clause` is `None` — so `is_err()`
    /// alone can't witness any leaf's effect; only the variant can.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_select_stmt_body_d6746c93__v1_with_then_select() {
        assert!(parser("WITH cte AS (SELECT 1) SELECT 1")
            .parse_select_stmt()
            .is_ok());
    }

    /// MC/DC vector (obligation `grammar_1107`): leaf B true, leaf A
    /// (`with_clause.is_some()`) false — no `WITH` at all, so this
    /// falls through to `expect_kw(SELECT)` and fails as `Invalid`
    /// (not `Unsupported`), unlike `mcdc__parser_row_grammar_select_stmt_body_d6746c93__v3_with_insert`
    /// below where only leaf A differs.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_select_stmt_body_d6746c93__v2_bare_insert_no_with() {
        assert!(matches!(
            parser("INSERT INTO t VALUES (1)").parse_select_stmt(),
            Err(ParseFail::Invalid { .. })
        ));
    }

    /// MC/DC vector (obligation `grammar_1107`): leaves A and B both
    /// true. Independence pair for A against
    /// `mcdc__parser_row_grammar_select_stmt_body_d6746c93__v2_bare_insert_no_with` (only A differs,
    /// `Invalid` -> `Unsupported`) and for B against
    /// `mcdc__parser_row_grammar_select_stmt_body_d6746c93__v1_with_then_select` (only B differs, `Ok`
    /// -> `Unsupported`).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_select_stmt_body_d6746c93__v3_with_insert() {
        assert!(matches!(
            parser("WITH cte AS (SELECT 1) INSERT INTO t VALUES (1)").parse_select_stmt(),
            Err(ParseFail::Unsupported { .. })
        ));
    }

    /// MC/DC vector (obligation `grammar_1107`): leaves A and C both
    /// true. Independence pair for C against
    /// `mcdc__parser_row_grammar_select_stmt_body_d6746c93__v1_with_then_select` (only C differs, `Ok`
    /// -> `Unsupported`).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_select_stmt_body_d6746c93__v4_with_update() {
        assert!(matches!(
            parser("WITH cte AS (SELECT 1) UPDATE t SET x = 1").parse_select_stmt(),
            Err(ParseFail::Unsupported { .. })
        ));
    }

    /// MC/DC vector (obligation `grammar_1107`): leaves A and D both
    /// true. Independence pair for D against
    /// `mcdc__parser_row_grammar_select_stmt_body_d6746c93__v1_with_then_select` (only D differs, `Ok`
    /// -> `Unsupported`).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_select_stmt_body_d6746c93__v5_with_delete() {
        assert!(matches!(
            parser("WITH cte AS (SELECT 1) DELETE FROM t").parse_select_stmt(),
            Err(ParseFail::Unsupported { .. })
        ));
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1166`,
    /// `parse_select_stmt`'s compound-operator decision
    /// `self.at_kw(INTERSECT) || self.at_kw(EXCEPT)`): leaf A true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_compound_arms_826363b3__v1_intersect() {
        assert!(parser("SELECT 1 INTERSECT SELECT 2")
            .parse_select_stmt()
            .is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1166`): both leaves
    /// false — a non-compound SELECT. Independence pair for A against
    /// `mcdc__parser_row_grammar_compound_arms_826363b3__v1_intersect`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_compound_arms_826363b3__v2_neither() {
        assert!(parser("SELECT 1").parse_select_stmt().is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1166`): leaf B true,
    /// leaf A false. Independence pair for B against
    /// `mcdc__parser_row_grammar_compound_arms_826363b3__v2_neither`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_compound_arms_826363b3__v3_except() {
        assert!(parser("SELECT 1 EXCEPT SELECT 2")
            .parse_select_stmt()
            .is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1192`,
    /// `limit_clause`'s offset decision `offset_first
    /// || self.eat_kw(OFFSET)`): leaf B true, `offset_first` false.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_limit_clause_e0c4cd95__v1_offset_keyword() {
        assert!(parser("SELECT 1 LIMIT 5 OFFSET 2")
            .parse_select_stmt()
            .is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1192`): both leaves
    /// false — a LIMIT with no offset at all. Independence pair for B
    /// against `mcdc__parser_row_grammar_limit_clause_e0c4cd95__v1_offset_keyword`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_limit_clause_e0c4cd95__v2_no_offset() {
        assert!(parser("SELECT 1 LIMIT 5").parse_select_stmt().is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1192`): leaf A true —
    /// the comma-form offset. Independence pair for A
    /// against `mcdc__parser_row_grammar_limit_clause_e0c4cd95__v2_no_offset`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_limit_clause_e0c4cd95__v3_comma_offset() {
        assert!(parser("SELECT 1 LIMIT 5, 2").parse_select_stmt().is_ok());
    }

    /// MC/DC vector (obligation `grammar_1263`,
    /// `parse_common_table_expr`'s `[NOT] MATERIALIZED` decision
    /// `self.at_kw(MATERIALIZED) || (self.at_kw(NOT) &&
    /// matches!(peek_at(1).kind, Keyword(MATERIALIZED)))`): leaf A true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_common_table_expr_501ed359__v1_materialized() {
        assert!(parser("cte AS MATERIALIZED (SELECT 1)")
            .parse_common_table_expr()
            .is_err());
    }

    /// MC/DC vector (obligation `grammar_1263`): all three leaves false
    /// (no MATERIALIZED hint at all). Independence pair for A against
    /// `mcdc__parser_row_grammar_parse_common_table_expr_501ed359__v1_materialized`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_common_table_expr_501ed359__v2_neither_materialized_nor_not()
    {
        assert!(parser("cte AS (SELECT 1)")
            .parse_common_table_expr()
            .is_ok());
    }

    /// MC/DC vector (obligation `grammar_1263`): leaves B and C both
    /// true (`NOT MATERIALIZED`), leaf A false. `at_kw` only peeks the
    /// current token, so B (current == NOT) and C (the *next* token ==
    /// MATERIALIZED) are only jointly reachable together here — with A
    /// pinned false by construction (the current token is NOT, not
    /// MATERIALIZED), there is no reachable input isolating just B or
    /// just C from the other; this vector documents the one reachable
    /// true/true combination rather than claiming an unreachable
    /// independent split (same convention as `grammar_1647`/
    /// `mcdc__parser_row_grammar_try_tuple_in_subquery_90cc7e65__v1_not_in`'s note elsewhere in this file).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_common_table_expr_501ed359__v3_not_materialized() {
        assert!(parser("cte AS NOT MATERIALIZED (SELECT 1)")
            .parse_common_table_expr()
            .is_err());
    }

    /// MC/DC vector (obligation `grammar_1263`): leaf B true, leaf C
    /// false (`NOT` not followed by `MATERIALIZED`), leaf A false. The
    /// overall decision is false here too (same as v2's all-false case)
    /// — `self.expect_punct(LParen)` then fails on the un-consumed `NOT`
    /// token via a distinct, generic parse error, so this and v2 are
    /// not distinguishable purely by `is_err()`; recorded anyway as
    /// reachable-input coverage of the B=true/C=false combination,
    /// same "not independently observable, documented rather than
    /// defeated" spirit as v3 above.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_parse_common_table_expr_501ed359__v4_not_without_materialized() {
        assert!(parser("cte AS NOT (SELECT 1)")
            .parse_common_table_expr()
            .is_err());
    }

    /// #368 tagged MC/DC vector (obligation `parser_row_grammar_parse_common_table_expr_501ed359`,
    /// `result_column`'s table-star lookahead
    /// `matches!(peek_at(1).kind, Dot) && matches!(peek_at(2).kind, Star)`):
    /// both leaves true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_result_column_16fe68da__v1_table_star() {
        assert_eq!(
            parser("t.*").result_column().unwrap(),
            ResultColumn::TableStar {
                table: "t".to_string()
            }
        );
    }

    /// #368 tagged MC/DC vector (obligation `parser_row_grammar_parse_common_table_expr_501ed359`): leaf A
    /// false — a bare identifier, no dot. Independence pair for A
    /// against `mcdc__parser_row_grammar_result_column_16fe68da__v1_table_star`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_result_column_16fe68da__v2_no_dot() {
        assert!(matches!(
            parser("t").result_column().unwrap(),
            ResultColumn::Expr { .. }
        ));
    }

    /// #368 tagged MC/DC vector (obligation `parser_row_grammar_parse_common_table_expr_501ed359`): leaf A
    /// true, leaf B false — `table.column`, not `table.*`. Independence
    /// pair for B against `mcdc__parser_row_grammar_result_column_16fe68da__v1_table_star`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_result_column_16fe68da__v3_dot_but_not_star() {
        assert!(matches!(
            parser("t.a").result_column().unwrap(),
            ResultColumn::Expr { .. }
        ));
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1616`, `table_ref`'s
    /// `NOT INDEXED` decision `self.at_kw(NOT) &&
    /// matches!(peek_at(1).kind, Keyword(INDEXED))`): both leaves true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_c4a80912__v1_not_indexed() {
        assert!(parser("t NOT INDEXED").table_ref().is_err());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1616`): both leaves
    /// false — a plain table reference. Independence pair for A against
    /// `mcdc__parser_row_grammar_table_ref_c4a80912__v1_not_indexed`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_c4a80912__v2_neither() {
        assert!(parser("t").table_ref().is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1616`): leaf A
    /// true, leaf B false — `NOT` not followed by `INDEXED`.
    /// Independence pair for B against
    /// `mcdc__parser_row_grammar_table_ref_c4a80912__v1_not_indexed`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_table_ref_c4a80912__v3_not_but_not_indexed() {
        assert!(parser("t NOT foo").table_ref().is_ok());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1939`,
    /// `try_tuple_in_subquery`'s entry gate `!matches!(peek().kind,
    /// LParen) || !self.looks_like_tuple_in()`): leaf A true (not even a
    /// paren).
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_try_tuple_in_subquery_517114c6__v1_not_a_paren() {
        assert_eq!(parser("1").try_tuple_in_subquery().unwrap(), None);
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1939`): both leaves
    /// false — a real multi-column tuple-IN. Independence pair for A
    /// against `mcdc__parser_row_grammar_try_tuple_in_subquery_517114c6__v1_not_a_paren`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_try_tuple_in_subquery_517114c6__v2_looks_like_tuple_in() {
        assert!(parser("(1, 2) IN (SELECT 1)")
            .try_tuple_in_subquery()
            .unwrap()
            .is_some());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1939`): leaf A
    /// false (a paren), leaf B true — a single-element parenthesized
    /// expression, not a tuple-IN shape. Independence pair for B against
    /// `mcdc__parser_row_grammar_try_tuple_in_subquery_517114c6__v2_looks_like_tuple_in`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_try_tuple_in_subquery_517114c6__v3_paren_but_not_tuple_in_shape() {
        assert_eq!(
            parser("(1) IN (SELECT 1)").try_tuple_in_subquery().unwrap(),
            None
        );
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1959`,
    /// `try_tuple_in_subquery`'s `NOT IN` decision `self.at_kw(NOT) &&
    /// matches!(peek_at(1).kind, Keyword(IN))`). Note: `looks_like_tuple_in`'s
    /// own gate (see `grammar_1939`) guarantees that whenever this elif
    /// is reached, both leaves are already true together — there is no
    /// reachable input where they disagree, so all three tagged vectors
    /// exercise the same (only reachable) true/true combination via
    /// distinct call sites, documenting rather than defeating that
    /// invariant.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_try_tuple_in_subquery_90cc7e65__v1_not_in() {
        assert!(parser("(1, 2) NOT IN (SELECT 1)")
            .try_tuple_in_subquery()
            .unwrap()
            .is_some());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1959`): see
    /// `mcdc__parser_row_grammar_try_tuple_in_subquery_90cc7e65__v1_not_in`'s note — a second, distinct
    /// `NOT IN` call site.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_try_tuple_in_subquery_90cc7e65__v2_not_in_three_columns() {
        assert!(parser("(1, 2, 3) NOT IN (SELECT 1)")
            .try_tuple_in_subquery()
            .unwrap()
            .is_some());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_1959`): see
    /// `mcdc__parser_row_grammar_try_tuple_in_subquery_90cc7e65__v1_not_in`'s note — a third, distinct
    /// `NOT IN` call site.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_try_tuple_in_subquery_90cc7e65__v3_not_in_text_values() {
        assert!(parser("('a', 'b') NOT IN (SELECT 1)")
            .try_tuple_in_subquery()
            .unwrap()
            .is_some());
    }

    /// #368 tagged MC/DC vector (obligation `grammar_2262`,
    /// `primary_expr`'s dotted-identifier-chain decision
    /// `matches!(peek().kind, Dot) && parts.len() < 3`): both leaves
    /// true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_primary_expr_c99e92d7__v1_chain_continues() {
        let expr = parser("a.b").primary_expr().unwrap();
        assert!(matches!(
            expr.kind,
            ExprKind::Column { table: Some(t), name, .. } if t == "a" && name == "b"
        ));
    }

    /// #368 tagged MC/DC vector (obligation `grammar_2262`): leaf A
    /// false — no dot at all. Independence pair for A against
    /// `mcdc__parser_row_grammar_primary_expr_c99e92d7__v1_chain_continues`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_primary_expr_c99e92d7__v2_no_dot() {
        let expr = parser("a").primary_expr().unwrap();
        assert!(matches!(expr.kind, ExprKind::Column { table: None, name, .. } if name == "a"));
    }

    /// #368 tagged MC/DC vector (obligation `grammar_2262`): leaf A
    /// true, leaf B false — a 4th segment past the 3-part cap.
    /// Independence pair for B against
    /// `mcdc__parser_row_grammar_primary_expr_c99e92d7__v1_chain_continues`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_primary_expr_c99e92d7__v3_capped_at_three_parts() {
        let expr = parser("a.b.c.d").primary_expr().unwrap();
        assert!(matches!(
            expr.kind,
            ExprKind::Column { catalog: Some(cat), table: Some(t), name }
                if cat == "a" && t == "b" && name == "c"
        ));
    }

    /// #531: `primary_expr` now matches on `&self.peek().kind` instead
    /// of cloning the whole token up front -- one test per atom shape it
    /// dispatches on, to pin down that every arm still produces the
    /// right value and still advances past its token.
    #[test]
    fn primary_expr_parses_every_atom_shape() {
        let int = parser("42").primary_expr().unwrap();
        assert!(matches!(int.kind, ExprKind::Literal(Literal::Integer(42))));

        let float = parser("1.5").primary_expr().unwrap();
        assert!(matches!(float.kind, ExprKind::Literal(Literal::Float(v, _)) if v == 1.5));

        let s = parser("'hi'").primary_expr().unwrap();
        assert!(matches!(s.kind, ExprKind::Literal(Literal::Str(ref v)) if v == "hi"));

        let blob = parser("X'AB'").primary_expr().unwrap();
        assert!(matches!(blob.kind, ExprKind::Literal(Literal::Blob(ref v)) if v == &[0xAB]));

        let null = parser("NULL").primary_expr().unwrap();
        assert!(matches!(null.kind, ExprKind::Literal(Literal::Null)));

        let t = parser("TRUE").primary_expr().unwrap();
        assert!(matches!(t.kind, ExprKind::Literal(Literal::True)));

        let f = parser("FALSE").primary_expr().unwrap();
        assert!(matches!(f.kind, ExprKind::Literal(Literal::False)));

        let param = parser(":name").primary_expr().unwrap();
        assert!(matches!(param.kind, ExprKind::Param(ParamKind::Colon(ref v)) if v == "name"));

        let paren = parser("(1)").primary_expr().unwrap();
        assert!(matches!(
            paren.kind,
            ExprKind::Paren(inner) if matches!(inner.kind, ExprKind::Literal(Literal::Integer(1)))
        ));

        let func_kw = parser("REPLACE(a, b, c)").primary_expr().unwrap();
        assert!(
            matches!(func_kw.kind, ExprKind::FunctionCall { ref name, .. } if name == "REPLACE")
        );

        let ident = parser("a").primary_expr().unwrap();
        assert!(matches!(ident.kind, ExprKind::Column { name, .. } if name == "a"));

        assert!(parser(";").primary_expr().is_err());
    }

    /// #531: a failed speculative multi-column-IN parse
    /// (`try_tuple_in_subquery`) rewinds `self.pos` back over tokens
    /// `primary_expr` already consumed -- including a `String`, whose
    /// payload `primary_expr` now reads via `&self.peek().kind` instead
    /// of an upfront `self.peek().clone()`. The retry below must see the
    /// original, uncorrupted string, not a moved-out/left-behind one.
    #[test]
    fn tuple_in_rewind_reparses_a_consumed_string_literal_intact() {
        // `looks_like_tuple_in` is satisfied (top-level comma, `IN`
        // follows the matching `)`), so `try_tuple_in_subquery` consumes
        // `'a'` via `primary_expr` before its second element
        // (`@`, not a valid parameter/expression start) fails
        // `expr_list()` and rewinds `self.pos` to the opening `(`.
        let mut p = parser("('a', @) IN (SELECT 1)");
        assert!(matches!(p.try_tuple_in_subquery(), Ok(None)));
        // `self.pos` is rewound to the opening `(`; skip it and re-read
        // the first element directly -- it must still be an intact
        // `'a'`, not a corrupted/moved-out token.
        p.advance();
        let reparsed = p.primary_expr().unwrap();
        assert!(matches!(
            reparsed.kind,
            ExprKind::Literal(Literal::Str(ref v)) if v == "a"
        ));
    }

    /// sqlite-rs's corpus harness runs this exact probe
    /// (`tests/corpus/extracted_sql_test.rs`): 61 levels must parse, 200
    /// and 5,000 must hit `MAX_EXPR_DEPTH` as `Invalid` — on a default
    /// test-thread stack. Growing `ExprKind` (e.g. an unboxed `WindowDef`)
    /// turns the 200 case into a stack overflow instead.
    #[test]
    fn deeply_nested_expressions_hit_the_depth_guard_instead_of_the_stack() {
        let ok = format!("SELECT {}1{}", "abs(".repeat(61), ")".repeat(61));
        assert!(!matches!(
            crate::parser::row::parse_select(&ok),
            crate::parser::row::ParseOutcome::Invalid { .. }
        ));
        for depth in [200usize, 5_000] {
            let deep = format!("SELECT {}1{}", "abs(".repeat(depth), ")".repeat(depth));
            assert!(
                matches!(
                    crate::parser::row::parse_select(&deep),
                    crate::parser::row::ParseOutcome::Invalid { .. }
                ),
                "{depth} levels must be rejected by the depth guard"
            );
        }
    }

    /// #655: a flat operator chain is capped at sqlite3's expression
    /// height, 1000, with its message -- not built as a tree so tall that
    /// later recursion overflows the stack. 100k terms is refused quickly.
    #[test]
    fn operator_chains_are_capped_at_sqlite3s_expression_height() {
        let parse = |sql: &str| crate::parser::row::parse_select(sql);
        let chain = |n: usize, term: &str, op: &str| vec![term; n].join(op);
        for (term, op, ok) in [
            ("1", "+", 1000),
            ("1", " || ", 1000),
            ("1=1", " AND ", 999),
            ("1=1", " OR ", 999),
            ("x", " * ", 1000),
        ] {
            let at = format!("SELECT {} FROM t", chain(ok, term, op));
            assert!(
                matches!(parse(&at), crate::parser::row::ParseOutcome::Accepted(_)),
                "{term}{op} x {ok} must parse"
            );
            for n in [ok + 1, 100_000] {
                let over = format!("SELECT {} FROM t", chain(n, term, op));
                match parse(&over) {
                    crate::parser::row::ParseOutcome::Invalid { message, .. } => assert!(
                        message.contains("Expression tree is too large (maximum depth 1000)"),
                        "{message}"
                    ),
                    other => panic!("{term}{op} x {n}: {other:?}"),
                }
            }
        }
        // #662 review: a column-dialect subscript chain is capped too.
        let subscripts = |n: usize| format!("SELECT m{} FROM t", "['k']".repeat(n));
        assert!(matches!(
            crate::parser::row::parse_select_with_subscripts(&subscripts(999)),
            crate::parser::row::ParseOutcome::Accepted(_)
        ));
        for n in [1001, 100_000] {
            assert!(matches!(
                crate::parser::row::parse_select_with_subscripts(&subscripts(n)),
                crate::parser::row::ParseOutcome::Invalid { .. }
            ));
        }
        // Parentheses are not a level, as in sqlite3: 1000 `(1)` terms parse.
        let parens = format!("SELECT {} FROM t", vec!["(1)"; 1000].join("+"));
        assert!(matches!(
            parse(&parens),
            crate::parser::row::ParseOutcome::Accepted(_)
        ));
        // A very wide operand is measured once, not once per operator.
        let wide = format!(
            "SELECT 1 FROM t WHERE (x IN ({})) {}",
            vec!["1"; 100_000].join(","),
            " AND 1=1".repeat(998)
        );
        let started = std::time::Instant::now();
        assert!(matches!(
            parse(&wide),
            crate::parser::row::ParseOutcome::Accepted(_)
        ));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let collate = format!("SELECT x{} FROM t", " COLLATE nocase".repeat(100_000));
        assert!(matches!(
            parse(&collate),
            crate::parser::row::ParseOutcome::Invalid { .. }
        ));
    }

    /// #945: sqlite accepts `COLLATE` after a postfix null test or an
    /// `IN (...)` (`0 NOTNULL COLLATE RTRIM`, oracle 3.54.1 -> 1), stacked too.
    #[test]
    fn collate_may_follow_a_postfix_null_test() {
        for sql in [
            "SELECT 1 ORDER BY 0 NOTNULL COLLATE RTRIM",
            "SELECT 1 ORDER BY 1 ISNULL COLLATE NOCASE COLLATE BINARY",
            "SELECT 1 ORDER BY 1 NOT NULL COLLATE NOCASE",
            "SELECT 1 ORDER BY 1 IN (1) COLLATE NOCASE",
            "SELECT 1 ORDER BY 1 NOT IN (SELECT 1) COLLATE NOCASE",
            "CREATE INDEX i ON t (a ISNULL COLLATE NOCASE COLLATE BINARY)",
        ] {
            let accepted = if sql.starts_with("CREATE") {
                matches!(
                    crate::parser::row::parse_create_index(sql),
                    crate::parser::row::ParseOutcome::Accepted(_)
                )
            } else {
                matches!(
                    crate::parser::row::parse_select(sql),
                    crate::parser::row::ParseOutcome::Accepted(_)
                )
            };
            assert!(accepted, "{sql}");
        }
    }

    /// db-core#219 tagged MC/DC vectors (obligation `parser_row_grammar_function_tail_b001c5a8`, the
    /// `FunctionTail` elision `filter.is_none() && over.is_none() &&
    /// range.is_none()` -- a third leaf, `range` (#308), joined this
    /// decision after it was originally tagged at a different line).
    fn function_tail_of(sql: &str) -> Option<Box<FunctionTail>> {
        let select = match crate::parser::row::parse_select(sql) {
            crate::parser::row::ParseOutcome::Accepted(select) => *select,
            other => panic!("{sql:?} must parse, got {other:?}"),
        };
        match &select.columns[0] {
            ResultColumn::Expr { expr, .. } => match &expr.kind {
                ExprKind::FunctionCall { tail, .. } => tail.clone(),
                other => panic!("expected a function call, got {other:?}"),
            },
            other => panic!("expected an expression column, got {other:?}"),
        }
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_function_tail_b001c5a8__v1_no_filter_no_over_no_range_elides_the_tail(
    ) {
        assert!(function_tail_of("SELECT abs(x) FROM t").is_none());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_function_tail_b001c5a8__v2_filter_alone_keeps_the_tail() {
        let tail = function_tail_of("SELECT count(x) FILTER (WHERE x > 1) FROM t").unwrap();
        assert!(tail.filter.is_some() && tail.over.is_none() && tail.range.is_none());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_function_tail_b001c5a8__v3_over_alone_keeps_the_tail() {
        let tail = function_tail_of("SELECT row_number() OVER (ORDER BY x) FROM t").unwrap();
        assert!(tail.filter.is_none() && tail.over.is_some() && tail.range.is_none());
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_grammar_function_tail_b001c5a8__v4_range_alone_keeps_the_tail() {
        let tail = function_tail_of("SELECT count_over_time(x) RANGE 5 minutes FROM t").unwrap();
        assert!(tail.filter.is_none() && tail.over.is_none() && tail.range.is_some());
    }
}

/// How many [`MAX_EXPR_DEPTH`] units one `SELECT` level costs
/// (db-core#226). The depth counter measures *stack*, not syntax: a
/// `parse_select_stmt` frame (WITH/compound/FROM/WHERE/GROUP/ORDER/LIMIT
/// temporaries) is several times the size of an `expr` frame, and
/// before this the counter never saw it at all -- `SELECT a FROM (SELECT
/// a FROM (...))` overflowed a 2 MiB thread stack at ~100 levels and
/// `SELECT (SELECT (SELECT ...))` at ~50, both with the expression guard
/// intact. Charging a `SELECT` at this weight caps subquery nesting at
/// `MAX_EXPR_DEPTH / SELECT_DEPTH_COST` = 33 levels, roughly half the
/// measured 2 MiB breaking point for the worst shape, and keeps the
/// *combined* budget honest: a deeply nested subquery with a deeply
/// nested expression inside it is rejected sooner than either alone,
/// which is exactly what the stack would have done.
const SELECT_DEPTH_COST: usize = 6;

impl Parser {
    /// The `SELECT` statement entry point every embedding site calls --
    /// top-level (`parse_select`/`parse_explain`), `INSERT ... SELECT`,
    /// `CREATE VIEW ... AS`, CTE bodies, `FROM (...)`, `EXISTS (...)`,
    /// `IN (...)` and scalar `(SELECT ...)` -- guarded against runaway
    /// nesting the same way [`Self::with_depth_guard`] guards `expr`,
    /// but at [`SELECT_DEPTH_COST`] per level. Fails with `Invalid`
    /// ("subquery nesting too deep") instead of overflowing the stack;
    /// always pays the cost back afterward, including on error, so
    /// sibling arms of a compound or sibling CTEs aren't penalized.
    pub(super) fn parse_select_stmt(&mut self) -> PResult<Select> {
        self.depth = self.depth.saturating_add(SELECT_DEPTH_COST);
        if self.depth > MAX_EXPR_DEPTH {
            self.depth = self.depth.saturating_sub(SELECT_DEPTH_COST);
            return self.invalid("subquery nesting too deep");
        }
        let result = self.select_stmt_body();
        self.depth = self.depth.saturating_sub(SELECT_DEPTH_COST);
        result
    }
}

#[cfg(test)]
mod select_depth_tests {
    use crate::parser::row::{parse_select, ParseOutcome};

    fn nested_from(depth: usize) -> String {
        let mut s = "SELECT a FROM t".to_string();
        for i in 0..depth {
            s = format!("SELECT a FROM ({s}) AS s{i}");
        }
        s
    }

    fn nested_scalar(depth: usize) -> String {
        let mut s = "SELECT 1".to_string();
        for _ in 0..depth {
            s = format!("SELECT ({s})");
        }
        s
    }

    fn is_too_deep(sql: &str) -> bool {
        matches!(
            parse_select(sql),
            // Either guard may trip first: the FROM shape spends its last
            // units on the innermost `a` expression, the scalar shape on
            // the `SELECT` itself. Both are the same defence.
            ParseOutcome::Invalid { message, .. } if message.ends_with("nesting too deep")
        )
    }

    /// Runs `f` on a thread with cargo-test's own default 2 MiB stack --
    /// the budget an embedding application's worker thread typically
    /// has -- so "rejected by the guard" is proven against the stack
    /// size that used to overflow, not the 8 MiB main thread.
    fn on_2mib_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn modest_subquery_nesting_is_still_accepted() {
        // 16 levels is far past anything a real query does, well under
        // the cap, and the same shape that overflowed at ~50 before.
        for sql in [nested_from(16), nested_scalar(16)] {
            assert!(
                matches!(parse_select(&sql), ParseOutcome::Accepted(_)),
                "{sql}"
            );
        }
    }

    #[test]
    fn deeply_nested_subqueries_hit_the_depth_guard_instead_of_the_stack() {
        on_2mib_stack(|| {
            for depth in [40usize, 100, 1_000] {
                assert!(is_too_deep(&nested_from(depth)), "FROM depth {depth}");
                assert!(is_too_deep(&nested_scalar(depth)), "scalar depth {depth}");
            }
        });
    }

    #[test]
    fn the_measured_boundaries_are_pinned() {
        // Measured on 2026-09-08 with MAX_EXPR_DEPTH = 200 and
        // SELECT_DEPTH_COST = 6, on a 2 MiB stack that used to overflow
        // at ~100 (FROM) and ~50 (scalar). A derived table costs one
        // `SELECT` per level; a scalar subquery also threads through the
        // `expr` chain, so its boundary is lower. Pinned so a change to
        // either constant -- or a heavier parser frame -- shows up here
        // rather than as a stack overflow in production.
        assert!(!is_too_deep(&nested_from(31)));
        assert!(is_too_deep(&nested_from(32)));
        assert!(!is_too_deep(&nested_scalar(21)));
        assert!(is_too_deep(&nested_scalar(22)));
    }

    #[test]
    fn sibling_subqueries_do_not_accumulate_depth() {
        // Ten sibling CTEs and ten `UNION ALL` arms each enter
        // `parse_select_stmt` once, one after another -- the cost is
        // paid back between them, so none of this comes near the cap.
        let ctes = (0..10)
            .map(|i| format!("c{i} AS (SELECT {i})"))
            .collect::<Vec<_>>()
            .join(", ");
        let arms = (0..10)
            .map(|i| format!("SELECT {i}"))
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        assert!(matches!(
            parse_select(&format!("WITH {ctes} SELECT 1")),
            ParseOutcome::Accepted(_)
        ));
        assert!(matches!(parse_select(&arms), ParseOutcome::Accepted(_)));
    }
}
