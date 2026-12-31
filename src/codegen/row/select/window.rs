// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Window functions. A windowed `SELECT` runs in three steps: an inner
//! query produces every column and aggregate it reads, one row per row it
//! would have had without windows; [`Opcode::Window`] adds a column per
//! window function; and the ordinary scan projects, orders and limits the
//! result.
use std::rc::Rc;

use super::*;
use crate::codegen::row::expr::is_aggregate_call;
use crate::parser::ast::{BinaryOp, FrameBound, FrameUnit, UnaryOp, WindowDef};
use crate::vm::row::program::SortKeyColumn;
use crate::vm::row::window::{Bound, Frame, WindowCall, WindowPlan};

/// The functions that exist only over a window.
const WINDOW_ONLY: [&str; 11] = [
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "nth_value",
];

/// Whether `select` calls a window function in its result or `ORDER BY`.
pub(crate) fn select_has_window(select: &Select) -> bool {
    let mut found = false;
    let mut look = |expr: &Expr| {
        let mut probe = expr.clone();
        // The walk only reads; it cannot fail.
        walk_calls(&mut probe, &mut |e| {
            found = found || matches!(&e.kind, ExprKind::FunctionCall { tail: Some(t), .. } if t.over.is_some());
            Ok(false)
        })
        .ok();
    };
    for column in &select.columns {
        if let ResultColumn::Expr { expr, .. } = column {
            look(expr);
        }
    }
    for term in &select.order_by {
        look(&term.expr);
    }
    found
}

/// Visits `expr` and everything under it but subqueries, outermost first;
/// `f` returning `true` keeps the walk out of that node.
fn walk_calls<F>(expr: &mut Expr, f: &mut F) -> Result<(), CodegenError>
where
    F: FnMut(&mut Expr) -> Result<bool, CodegenError>,
{
    if f(expr)? {
        return Ok(());
    }
    match &mut expr.kind {
        ExprKind::Literal(_)
        | ExprKind::Param(_)
        | ExprKind::Column { .. }
        | ExprKind::Subquery(_)
        | ExprKind::Exists { .. } => Ok(()),
        ExprKind::InSubquery { expr, .. }
        | ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. }
        | ExprKind::Collate { expr, .. }
        | ExprKind::Paren(expr) => walk_calls(expr, f),
        ExprKind::InSubqueryMulti { exprs, .. } => {
            exprs.iter_mut().try_for_each(|e| walk_calls(e, f))
        }
        ExprKind::Binary { lhs, rhs, .. } | ExprKind::Is { lhs, rhs, .. } => {
            walk_calls(lhs, f)?;
            walk_calls(rhs, f)
        }
        ExprKind::Between { expr, lo, hi, .. } => {
            walk_calls(expr, f)?;
            walk_calls(lo, f)?;
            walk_calls(hi, f)
        }
        ExprKind::In { expr, list, .. } => {
            walk_calls(expr, f)?;
            list.iter_mut().try_for_each(|e| walk_calls(e, f))
        }
        ExprKind::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            walk_calls(expr, f)?;
            walk_calls(pattern, f)?;
            escape.iter_mut().try_for_each(|e| walk_calls(e, f))
        }
        ExprKind::Case {
            operand,
            whens,
            else_,
        } => {
            operand.iter_mut().try_for_each(|e| walk_calls(e, f))?;
            for (when, then) in whens {
                walk_calls(when, f)?;
                walk_calls(then, f)?;
            }
            else_.iter_mut().try_for_each(|e| walk_calls(e, f))
        }
        ExprKind::FunctionCall { args, .. } => match args {
            FunctionArgs::List(list) => list.iter_mut().try_for_each(|e| walk_calls(e, f)),
            FunctionArgs::Star => Ok(()),
        },
    }
}

/// The inner query's columns, and the window calls over them.
struct Planner {
    inner: Vec<Expr>,
    calls: Vec<WindowCall>,
    collations: Vec<Collation>,
    /// Per call, how many rows past the current one it needs, if a row
    /// count settles it.
    lookaheads: Vec<Option<usize>>,
}

fn inner_name(index: usize) -> String {
    format!("__w{index}")
}

fn window_name(index: usize) -> String {
    format!("__window{index}")
}

fn column_named(name: String, like: &Expr) -> Expr {
    Expr {
        kind: ExprKind::Column {
            table: None,
            catalog: None,
            name,
        },
        span: like.span,
    }
}

impl Planner {
    /// The inner column holding `expr`, added if no column does yet.
    fn column(&mut self, expr: &Expr, scope: &Scope) -> usize {
        if let Some(at) = self.inner.iter().position(|e| e.kind == expr.kind) {
            return at;
        }
        self.inner.push(expr.clone());
        self.collations.push(
            collation_of(expr)
                .or_else(|| expr_collation(scope, expr))
                .unwrap_or(Collation::Binary),
        );
        self.inner.len().saturating_sub(1)
    }

    fn sort_key(&mut self, expr: &Expr, scope: &Scope) -> SortKeyColumn {
        let index = self.column(expr, scope);
        SortKeyColumn {
            index,
            descending: false,
            collation: self
                .collations
                .get(index)
                .copied()
                .unwrap_or(Collation::Binary),
            nulls_first: true,
        }
    }

    fn call(&mut self, expr: &Expr, scope: &Scope) -> Result<usize, CodegenError> {
        let ExprKind::FunctionCall {
            name,
            args,
            distinct,
            tail: Some(tail),
        } = &expr.kind
        else {
            return Err(CodegenError::Internal {
                reason: "not a window call".to_string(),
            });
        };
        let Some(over) = &tail.over else {
            return Err(CodegenError::Internal {
                reason: "window call without OVER".to_string(),
            });
        };
        let name = name.to_ascii_lowercase();
        let window_only = WINDOW_ONLY.contains(&name.as_str());
        if !window_only && !is_aggregate_call(&name, args) {
            return Err(CodegenError::Rejected(format!(
                "{name}() may not be used as a window function"
            )));
        }
        if *distinct {
            return Err(CodegenError::Rejected(
                "DISTINCT is not supported for window functions".to_string(),
            ));
        }
        if window_only && tail.filter.is_some() {
            return Err(CodegenError::Rejected(
                "FILTER clause may only be used with aggregate window functions".to_string(),
            ));
        }
        let args: &[Expr] = match args {
            FunctionArgs::List(list) => list,
            FunctionArgs::Star => &[],
        };
        check_arity(&name, args.len())?;
        let offset_arg = args.get(1);
        let args: Vec<usize> = args.iter().map(|a| self.column(a, scope)).collect();
        let collation = args
            .first()
            .and_then(|&a| self.collations.get(a))
            .copied()
            .unwrap_or(Collation::Binary);
        let filter = tail.filter.as_ref().map(|f| self.column(f, scope));
        let partition = over
            .partition_by
            .iter()
            .map(|e| self.sort_key(e, scope))
            .collect();
        let order = over
            .order_by
            .iter()
            .map(|term| {
                let descending = term.desc.unwrap_or(false);
                SortKeyColumn {
                    descending,
                    nulls_first: term.nulls_last.map_or(!descending, |last| !last),
                    ..self.sort_key(&term.expr, scope)
                }
            })
            .collect::<Vec<_>>();
        let frame = frame_of(over)?;
        let unordered = over.partition_by.is_empty() && over.order_by.is_empty();
        self.lookaheads.push(
            unordered
                .then(|| lookahead(&name, offset_arg, frame))
                .flatten(),
        );
        self.calls.push(WindowCall {
            frame,
            name,
            args,
            collation,
            filter,
            partition,
            order,
        });
        Ok(self.calls.len().saturating_sub(1))
    }

    /// `expr` as the outer query evaluates it: its window calls, columns
    /// and aggregates replaced by the columns that hold them.
    fn outer(&mut self, expr: &mut Expr, scope: &Scope) -> Result<(), CodegenError> {
        walk_calls(expr, &mut |e| match &e.kind {
            ExprKind::FunctionCall {
                tail: Some(tail), ..
            } if tail.over.is_some() => {
                let at = self.call(e, scope)?;
                *e = column_named(window_name(at), e);
                Ok(true)
            }
            ExprKind::FunctionCall { name, args, .. } if is_aggregate_call(name, args) => {
                let at = self.column(e, scope);
                *e = column_named(inner_name(at), e);
                Ok(true)
            }
            ExprKind::Column { .. } => {
                let at = self.column(e, scope);
                *e = column_named(inner_name(at), e);
                Ok(true)
            }
            _ => Ok(false),
        })
    }
}

fn check_arity(name: &str, given: usize) -> Result<(), CodegenError> {
    let allowed = match name {
        "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" => 0..=0,
        "ntile" | "first_value" | "last_value" => 1..=1,
        "nth_value" => 2..=2,
        "lag" | "lead" => 1..=3,
        "count" => 0..=1,
        "group_concat" | "string_agg" => 1..=2,
        _ => 1..=1,
    };
    if allowed.contains(&given) {
        Ok(())
    } else {
        Err(CodegenError::Rejected(format!(
            "wrong number of arguments to function {name}()"
        )))
    }
}

/// How many rows past the current one a call over an unpartitioned,
/// unordered window needs, or `None` when it needs all of them. Matches
/// what sqlite3 answers over an endless input: `row_number`, `lag`, and
/// aggregates over a `ROWS` frame with a bounded end.
fn lookahead(name: &str, offset_arg: Option<&Expr>, frame: Frame) -> Option<usize> {
    match name {
        "row_number" => Some(0),
        // A negative offset looks ahead, so it must be known not to be.
        "lag" => offset_arg
            .map_or(Some(1.0), constant)
            .filter(|&n| n >= 0.0)
            .map(|_| 0),
        _ if WINDOW_ONLY.contains(&name) || frame.unit != FrameUnit::Rows => None,
        _ => match frame.end {
            Bound::Unbounded => None,
            Bound::CurrentRow | Bound::Preceding(_) => Some(0),
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Bound::Following(n) => Some(n as usize),
        },
    }
}

/// The value of a frame offset, which sqlite3 takes as any constant; here
/// numbers, numeric strings and their sums, differences and products.
fn constant(expr: &Expr) -> Option<f64> {
    match &expr.kind {
        #[allow(clippy::cast_precision_loss)]
        ExprKind::Literal(Literal::Integer(i)) => Some(*i as f64),
        ExprKind::Literal(Literal::Float(r, _)) => Some(*r),
        ExprKind::Literal(Literal::Str(s)) => s.trim().parse().ok(),
        ExprKind::Paren(inner)
        | ExprKind::Unary {
            op: UnaryOp::Plus,
            expr: inner,
        } => constant(inner),
        ExprKind::Unary {
            op: UnaryOp::Minus,
            expr: inner,
        } => constant(inner).map(|v| -v),
        ExprKind::Binary { op, lhs, rhs } => {
            let (l, r) = (constant(lhs)?, constant(rhs)?);
            match op {
                BinaryOp::Add => Some(l + r),
                BinaryOp::Sub => Some(l - r),
                BinaryOp::Mul => Some(l * r),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A frame offset: non-negative, and whole unless the frame is a `RANGE`.
fn offset(expr: &Expr, unit: FrameUnit, end: &str) -> Result<f64, CodegenError> {
    let whole = unit != FrameUnit::Range;
    constant(expr)
        .filter(|v| *v >= 0.0 && (!whole || v.fract() == 0.0))
        .ok_or_else(|| {
            let kind = if whole { "integer" } else { "number" };
            CodegenError::Rejected(format!("frame {end} offset must be a non-negative {kind}"))
        })
}

fn frame_of(over: &WindowDef) -> Result<Frame, CodegenError> {
    let Some(frame) = &over.frame else {
        return Ok(Frame::default());
    };
    let bound = |bound: &FrameBound, end: &str| -> Result<Bound, CodegenError> {
        Ok(match bound {
            FrameBound::UnboundedPreceding | FrameBound::UnboundedFollowing => Bound::Unbounded,
            FrameBound::CurrentRow => Bound::CurrentRow,
            FrameBound::Preceding(e) => Bound::Preceding(offset(e, frame.unit, end)?),
            FrameBound::Following(e) => Bound::Following(offset(e, frame.unit, end)?),
        })
    };
    let start = bound(&frame.start, "starting")?;
    let end = bound(&frame.end, "ending")?;
    let has_offset = |b: Bound| matches!(b, Bound::Preceding(_) | Bound::Following(_));
    if frame.unit == FrameUnit::Range
        && (has_offset(start) || has_offset(end))
        && over.order_by.len() != 1
    {
        return Err(CodegenError::Rejected(
            "RANGE with offset PRECEDING/FOLLOWING requires one ORDER BY expression".to_string(),
        ));
    }
    Ok(Frame {
        unit: frame.unit,
        start,
        end,
        exclude: frame.exclude,
    })
}

/// `*` and `t.*` as the columns they stand for.
fn expand_stars(
    select: &Select,
    schemas: &[TableSchema],
) -> Result<Vec<ResultColumn>, CodegenError> {
    let Some(from) = &select.from else {
        return Ok(select.columns.clone());
    };
    let items: Vec<&TableRef> = std::iter::once(&from.first)
        .chain(from.joins.iter().map(|j| &j.table))
        .collect();
    let mut columns = Vec::new();
    for result in &select.columns {
        let wanted = match result {
            ResultColumn::Expr { .. } => {
                columns.push(result.clone());
                continue;
            }
            ResultColumn::Star => None,
            ResultColumn::TableStar { table } => Some(table.as_str()),
        };
        if wanted.is_none()
            && from
                .joins
                .iter()
                .any(|j| j.natural || matches!(j.constraint, Some(JoinConstraint::Using(_))))
        {
            return Err(CodegenError::Unsupported {
                reason: "* over a USING or NATURAL join beside a window function".to_string(),
            });
        }
        for (item, schema) in items.iter().zip(schemas) {
            let binding = item.alias.as_deref().or(item.name());
            if wanted.is_some_and(|w| !binding.is_some_and(|b| b.eq_ignore_ascii_case(w))) {
                continue;
            }
            for name in &schema.columns {
                columns.push(ResultColumn::Expr {
                    expr: Expr {
                        kind: ExprKind::Column {
                            table: binding.map(str::to_string),
                            catalog: None,
                            name: name.clone(),
                        },
                        span: select.span,
                    },
                    alias: Some(name.clone()),
                });
            }
        }
    }
    Ok(columns)
}

/// Emits the whole of a windowed `select`, handing each result row to
/// `sink`. `schemas` follows `FROM` order.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_windowed_scan<F>(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    select: &Select,
    schemas: &[TableSchema],
    catalog: &[TableSchema],
    end_label: Label,
    sink: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Emitter, &mut RegAlloc, i32, i32) -> Result<(), CodegenError>,
{
    let tables: Vec<TableBinding> = select
        .from
        .iter()
        .flat_map(|from| std::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)))
        .zip(schemas)
        .map(|(item, schema)| TableBinding {
            alias: item.alias.clone(),
            name: super::eqp::table_binding_name(item),
            schema: Rc::new(schema.clone()),
            cursor: 0,
            forced_null: false,
            stats: Default::default(),
        })
        .collect();
    let scope = Scope {
        tables,
        catalog: Rc::from(catalog),
        ..Scope::default()
    };

    let mut planner = Planner {
        inner: Vec::new(),
        calls: Vec::new(),
        collations: Vec::new(),
        lookaheads: Vec::new(),
    };
    let mut columns = expand_stars(select, schemas)?;
    // What an ORDER BY term may name: a result column's alias or number.
    let aliases: Vec<Option<String>> = columns
        .iter()
        .map(|c| match c {
            ResultColumn::Expr { alias, .. } => alias.clone(),
            _ => None,
        })
        .collect();
    for column in &mut columns {
        if let ResultColumn::Expr { expr, .. } = column {
            planner.outer(expr, &scope)?;
        }
    }
    let mut order_by = select.order_by.clone();
    for term in &mut order_by {
        let names_result = match &term.expr.kind {
            ExprKind::Literal(Literal::Integer(_)) => true,
            ExprKind::Column {
                table: None, name, ..
            } => aliases
                .iter()
                .flatten()
                .any(|a| a.eq_ignore_ascii_case(name)),
            _ => false,
        };
        if !names_result {
            planner.outer(&mut term.expr, &scope)?;
        }
    }
    if planner.inner.is_empty() {
        planner.column(
            &Expr {
                kind: ExprKind::Literal(Literal::Integer(1)),
                span: select.span,
            },
            &scope,
        );
    }

    let inner = Select {
        columns: planner
            .inner
            .iter()
            .enumerate()
            .map(|(at, expr)| ResultColumn::Expr {
                expr: expr.clone(),
                alias: Some(inner_name(at)),
            })
            .collect(),
        distinct: None,
        order_by: Vec::new(),
        limit: None,
        // A compound's later arms are compiled on their own.
        compound: Vec::new(),
        ..select.clone()
    };
    let rows_cursor = reg.alloc_cursor();
    let mut schema = crate::codegen::row::subquery::materialize_from_subquery(
        em,
        reg,
        &inner,
        catalog,
        rows_cursor,
    )?;

    let window_cursor = reg.alloc_cursor();
    em.emit(Instruction {
        opcode: Opcode::OpenEphemeral,
        p1: window_cursor,
        p2: 0,
        p3: 0,
        p4: P4::None,
        p5: 1,
        comment: None,
    });
    for at in 0..planner.calls.len() {
        schema.columns.push(window_name(at));
        schema.column_types.push(String::new());
        schema.column_collations.push(Collation::Binary);
    }
    schema.name = "__windowed".to_string();
    let plan = WindowPlan {
        width: planner.inner.len(),
        lookahead: planner
            .lookaheads
            .iter()
            .try_fold(0, |most, one| one.map(|n| n.max(most))),
        calls: planner.calls,
    };
    em.emit(Instruction::with_p4(
        Opcode::Window,
        rows_cursor,
        window_cursor,
        0,
        P4::Window(Box::new(plan)),
    ));

    let outer = Select {
        columns,
        order_by,
        from: Some(FromClause {
            first: TableRef {
                kind: TableRefKind::Name(schema.name.clone()),
                schema: None,
                alias: None,
                span: select.span,
            },
            joins: Vec::new(),
        }),
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        with_clause: None,
        compound: Vec::new(),
        ..select.clone()
    };
    let cursors = ScanCursors {
        table: window_cursor,
        sort: reg.alloc_cursor(),
        pseudo: reg.alloc_cursor(),
        distinct: reg.alloc_cursor(),
    };
    compile_select_scan(
        em,
        reg,
        &outer,
        &Rc::new(schema),
        cursors,
        end_label,
        catalog,
        &crate::codegen::row::planner::Stats::default(),
        sink,
    )
}

/// A windowed `SELECT` as a statement of its own.
pub(crate) fn compile_windowed_select(
    select: &Select,
    schemas: &[TableSchema],
    catalog: &[TableSchema],
) -> Result<Program, CodegenError> {
    let mut em = Emitter::new();
    em.enable_const_hoisting();
    let mut reg = RegAlloc::new();
    let init_addr = em.emit(Instruction::new(Opcode::Init, 0, 0, 0));
    let body_start = em.new_label();
    em.place(body_start);
    em.patch_p2(init_addr, body_start);

    let end_label = em.new_label();
    let mut sink = |em: &mut Emitter, _reg: &mut RegAlloc, first: i32, count: i32| {
        em.emit(Instruction::new(Opcode::ResultRow, first, count, 0));
        Ok(())
    };
    compile_windowed_scan(
        &mut em, &mut reg, select, schemas, catalog, end_label, &mut sink,
    )?;
    em.place(end_label);
    em.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    Ok(em.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FrameExclude;

    #[test]
    fn only_row_counted_windows_stream() {
        let frame = |unit, end| Frame {
            unit,
            start: Bound::Unbounded,
            end,
            exclude: None::<FrameExclude>,
        };
        let rows = |end| frame(FrameUnit::Rows, end);
        let whole = Frame::default();
        assert_eq!(lookahead("row_number", None, whole), Some(0));
        assert_eq!(lookahead("lag", None, whole), Some(0));
        for name in ["rank", "dense_rank", "percent_rank", "cume_dist", "ntile"] {
            assert_eq!(lookahead(name, None, rows(Bound::CurrentRow)), None);
        }
        for name in ["lead", "first_value", "last_value", "nth_value"] {
            assert_eq!(lookahead(name, None, rows(Bound::CurrentRow)), None);
        }
        assert_eq!(lookahead("sum", None, whole), None);
        for unit in [FrameUnit::Range, FrameUnit::Groups] {
            assert_eq!(lookahead("sum", None, frame(unit, Bound::CurrentRow)), None);
        }
        assert_eq!(lookahead("sum", None, rows(Bound::Unbounded)), None);
        assert_eq!(lookahead("sum", None, rows(Bound::Preceding(2.0))), Some(0));
        assert_eq!(lookahead("sum", None, rows(Bound::Following(2.0))), Some(2));
    }
}
