// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! The shared column of a `NATURAL`/`USING` join under a `RIGHT` or
//! `FULL` join, in `*` and under its unqualified name, as sqlite3 reads
//! it: the right-hand column under `RIGHT`, whose row is never the
//! null-extended one, and `coalesce(left, right)` under `FULL`.
//! Rewritten here, ahead of codegen.

use super::super::select::CodegenError;
use super::walk::each_expr_column_mut;
use crate::codegen::row::TableSchema;
use crate::parser::ast::{
    Expr, ExprKind, FunctionArgs, JoinConstraint, JoinOp, ResultColumn, Select, TableRef,
    TableRefKind,
};
use crate::parser::Span;
use crate::value::Collation;

const SPAN: Span = Span {
    line: 0,
    column: 0,
    offset: 0,
    len: 0,
};

/// One shared name and the expression it stands for.
struct Shared {
    name: String,
    expr: Expr,
}

/// `select` with each shared column of its joins spelled out, or `None`
/// when no join of it has one. It applies when one of them keeps unmatched right-hand rows. `schemas` follows `FROM` order.
pub(crate) fn coalesce_shared_columns(
    select: &Select,
    schemas: &[TableSchema],
) -> Result<Option<Select>, CodegenError> {
    let Some(from) = &select.from else {
        return Ok(None);
    };
    if !from
        .joins
        .iter()
        .any(|j| matches!(j.op, JoinOp::Right | JoinOp::Full))
    {
        return Ok(None);
    }
    let tables: Vec<(String, &TableSchema)> = std::iter::once(&from.first)
        .chain(from.joins.iter().map(|j| &j.table))
        .map(binding_name)
        .zip(schemas)
        .collect();

    let mut shared: Vec<Shared> = Vec::new();
    // The columns `*` leaves out: each join's right-hand copy.
    let mut hidden: Vec<(usize, String)> = Vec::new();
    for (i, join) in from.joins.iter().enumerate() {
        let right = i.saturating_add(1);
        let Some((right_name, right_schema)) = tables.get(right) else {
            break;
        };
        let names: Vec<String> = match &join.constraint {
            Some(JoinConstraint::Using(columns)) => columns.clone(),
            None if join.natural => right_schema.columns.clone(),
            Some(JoinConstraint::On(_)) | None => continue,
        };
        for name in names {
            let holder = tables.iter().take(right).find(|(_, s)| has(s, &name));
            let (Some((left_name, left_schema)), true) = (holder, has(right_schema, &name)) else {
                continue;
            };
            let right_column = column(right_name, &name);
            hidden.push((right, name.to_ascii_lowercase()));
            match shared
                .iter_mut()
                .find(|s| s.name.eq_ignore_ascii_case(&name))
            {
                // Every row of a RIGHT join has its right-hand side.
                Some(entry) if join.op == JoinOp::Right => entry.expr = right_column,
                Some(entry) => add_argument(&mut entry.expr, right_column),
                None if join.op == JoinOp::Right => shared.push(Shared {
                    expr: right_column,
                    name,
                }),
                None => {
                    let collation = left_schema
                        .columns
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(&name))
                        .and_then(|at| left_schema.column_collations.get(at))
                        .copied()
                        .unwrap_or(Collation::Binary);
                    shared.push(Shared {
                        expr: coalesce(column(left_name, &name), right_column, collation),
                        name,
                    });
                }
            }
        }
    }
    if shared.is_empty() {
        return Ok(None);
    }

    let mut rewritten = select.clone();
    let lookup = |name: &str| shared.iter().find(|s| s.name.eq_ignore_ascii_case(name));
    let mut columns = Vec::with_capacity(rewritten.columns.len());
    for result in std::mem::take(&mut rewritten.columns) {
        match result {
            ResultColumn::Star => {
                for (i, (table, schema)) in tables.iter().enumerate() {
                    for name in &schema.columns {
                        if hidden.contains(&(i, name.to_ascii_lowercase())) {
                            continue;
                        }
                        let expr =
                            lookup(name).map_or_else(|| column(table, name), |s| s.expr.clone());
                        columns.push(ResultColumn::Expr {
                            expr,
                            alias: Some(name.clone()),
                        });
                    }
                }
            }
            ResultColumn::Expr { expr, alias } => {
                let alias = alias.or_else(|| match &expr.kind {
                    ExprKind::Column {
                        table: None, name, ..
                    } if lookup(name).is_some() => Some(name.clone()),
                    _ => None,
                });
                columns.push(ResultColumn::Expr { expr, alias });
            }
            table_star @ ResultColumn::TableStar { .. } => columns.push(table_star),
        }
    }
    rewritten.columns = columns;

    let mut substitute = |expr: &mut Expr| {
        if let ExprKind::Column {
            table: None, name, ..
        } = &expr.kind
        {
            if let Some(s) = lookup(name) {
                *expr = s.expr.clone();
            }
        }
        Ok(())
    };
    for result in &mut rewritten.columns {
        if let ResultColumn::Expr { expr, .. } = result {
            each_expr_column_mut(expr, &mut substitute)?;
        }
    }
    for e in rewritten
        .where_clause
        .iter_mut()
        .chain(rewritten.group_by.iter_mut())
        .chain(rewritten.having.iter_mut())
        .chain(rewritten.order_by.iter_mut().map(|t| &mut t.expr))
    {
        each_expr_column_mut(e, &mut substitute)?;
    }
    Ok(Some(rewritten))
}

fn binding_name(table: &TableRef) -> String {
    table.alias.clone().unwrap_or_else(|| match &table.kind {
        TableRefKind::Name(name) => name.clone(),
        TableRefKind::Subquery(_) | TableRefKind::Unnest { .. } => String::new(),
    })
}

fn has(schema: &TableSchema, name: &str) -> bool {
    schema.columns.iter().any(|c| c.eq_ignore_ascii_case(name))
}

fn column(table: &str, name: &str) -> Expr {
    Expr {
        kind: ExprKind::Column {
            table: Some(table.to_string()),
            catalog: None,
            name: name.to_string(),
        },
        span: SPAN,
    }
}

/// `coalesce(left, right)`, compared as `left` is.
fn coalesce(left: Expr, right: Expr, collation: Collation) -> Expr {
    let call = Expr {
        kind: ExprKind::FunctionCall {
            name: "coalesce".to_string(),
            distinct: false,
            args: FunctionArgs::List(vec![left, right]),
            tail: None,
        },
        span: SPAN,
    };
    if collation == Collation::Binary {
        return call;
    }
    Expr {
        kind: ExprKind::Collate {
            expr: Box::new(call),
            collation: collation.name().to_string(),
        },
        span: SPAN,
    }
}

/// Appends a later join's copy to a shared column's `coalesce`.
fn add_argument(expr: &mut Expr, argument: Expr) {
    match &mut expr.kind {
        ExprKind::Collate { expr, .. } => add_argument(expr, argument),
        ExprKind::FunctionCall {
            args: FunctionArgs::List(list),
            ..
        } => list.push(argument),
        _ => {}
    }
}
