// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! What a subquery's arm sees of its own tables and of the outer row:
//! the outer references of a compound's arms (db-core#1103) and how
//! `IN (SELECT ...)` compares (db-core#1105).

use super::from_clause::resolve_from_table_schema;
use super::walk::{each_expr_column_mut, each_subquery_in_expr_mut};
use crate::codegen::row::expr::{
    collation_of, column_index, compile_value, expr_affinity, expr_collation, OuterValue,
};
use crate::codegen::row::select::{arm_as_select, CodegenError};
use crate::codegen::row::{Emitter, RegAlloc, Scope, TableBinding};
use crate::parser::ast::{Expr, ExprKind, JoinConstraint, ResultColumn, Select, TableRefKind};
use crate::value::Collation;
use crate::vm::row::{affinity_of, comparison_affinity, Affinity};

/// The scope of `select`'s own `FROM` tables, each under the name its
/// columns can be qualified with, and nothing of any enclosing query.
fn own_scope(select: &Select, outer_scope: &Scope) -> Result<Scope, CodegenError> {
    let mut scope = Scope::default().with_catalog(outer_scope.catalog.clone());
    let Some(from) = &select.from else {
        return Ok(scope);
    };
    for table_ref in std::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)) {
        let mut schema = resolve_from_table_schema(table_ref, &outer_scope.catalog)?;
        if let (TableRefKind::Name(_), Some(alias)) = (&table_ref.kind, &table_ref.alias) {
            schema.name.clone_from(alias);
        }
        scope.tables.push(TableBinding {
            alias: None,
            name: schema.name.clone(),
            schema: std::rc::Rc::new(schema),
            cursor: 0,
            forced_null: false,
            stats: crate::codegen::row::planner::Stats::default(),
        });
        scope.dedup_star.push(std::collections::HashSet::new());
    }
    Ok(scope)
}

/// Calls `outer` on each column reference of the arm `arm` that reads the
/// outer row: one that neither the arm's own tables or result aliases nor
/// those of the queries `between` it and the outer one name, and
/// `outer_scope` does. Subqueries nested in the arm are searched too.
fn each_outer_reference<F>(
    arm: &mut Select,
    outer_scope: &Scope,
    between: &[Scope],
    outer: &mut F,
) -> Result<(), CodegenError>
where
    F: FnMut(&mut Expr) -> Result<(), CodegenError>,
{
    let own = own_scope(arm, outer_scope)?;
    let aliases: Vec<String> = arm
        .columns
        .iter()
        .filter_map(|column| match column {
            ResultColumn::Expr { alias, .. } => alias.clone(),
            ResultColumn::Star | ResultColumn::TableStar { .. } => None,
        })
        .collect();
    // Both walks below call `outer`.
    let outer = std::cell::RefCell::new(outer);
    let mut column = |expr: &mut Expr| {
        let ExprKind::Column { table, name, .. } = &expr.kind else {
            return Ok(());
        };
        let tables = std::iter::once(&own)
            .chain(between)
            .flat_map(|scope| scope.tables.iter());
        let is_own = tables.into_iter().any(|b| {
            table.as_deref().is_none_or(|t| b.matches_qualifier(t))
                && column_index(&b.schema, name).is_some()
        });
        let is_alias = table.is_none() && aliases.iter().any(|a| a.eq_ignore_ascii_case(name));
        if is_own || is_alias || outer_scope.resolve(table.as_deref(), name).is_err() {
            return Ok(());
        }
        (outer.borrow_mut())(expr)
    };
    let mut exprs: Vec<&mut Expr> = Vec::new();
    for result in &mut arm.columns {
        if let ResultColumn::Expr { expr, alias } = result {
            // The result keeps its name once the column is replaced.
            if let (None, ExprKind::Column { name, .. }) = (&alias, &expr.kind) {
                *alias = Some(name.clone());
            }
            exprs.push(expr);
        }
    }
    let joins = arm.from.iter_mut().flat_map(|from| from.joins.iter_mut());
    exprs.extend(joins.filter_map(|join| match &mut join.constraint {
        Some(JoinConstraint::On(on)) => Some(on),
        _ => None,
    }));
    exprs.extend(arm.where_clause.iter_mut());
    exprs.extend(arm.group_by.iter_mut());
    exprs.extend(arm.having.iter_mut());
    let mut nested: Option<Vec<Scope>> = None;
    for expr in exprs {
        each_expr_column_mut(expr, &mut column)?;
        each_subquery_in_expr_mut(expr, &mut |inner| {
            let between = nested.get_or_insert_with(|| {
                let mut scopes = between.to_vec();
                scopes.push(own.clone());
                scopes
            });
            // The same `F` again: a closure here would nest a new type per level.
            let mut outer = outer.borrow_mut();
            *inner = each_compound_outer_reference(inner, outer_scope, between, &mut **outer)?;
            Ok(())
        })?;
    }
    Ok(())
}

/// [`each_outer_reference`] over every arm of the compound `subselect`.
fn each_compound_outer_reference<F>(
    subselect: &Select,
    outer_scope: &Scope,
    between: &[Scope],
    outer: &mut F,
) -> Result<Select, CodegenError>
where
    F: FnMut(&mut Expr) -> Result<(), CodegenError>,
{
    let mut out = subselect.clone();
    let mut first = Select {
        compound: Vec::new(),
        ..out.clone()
    };
    each_outer_reference(&mut first, outer_scope, between, outer)?;
    out.columns = first.columns;
    out.from = first.from;
    out.where_clause = first.where_clause;
    out.group_by = first.group_by;
    out.having = first.having;
    for arm in &mut out.compound {
        let mut select = arm_as_select(arm);
        each_outer_reference(&mut select, outer_scope, between, outer)?;
        arm.columns = select.columns;
        arm.from = select.from;
        arm.where_clause = select.where_clause;
        arm.group_by = select.group_by;
        arm.having = select.having;
    }
    Ok(out)
}

/// Whether any arm of the compound `subselect` reads the outer row
/// (`true` when that can't be told, which only costs a rebuild per row).
pub(super) fn compound_is_correlated(subselect: &Select, outer_scope: &Scope) -> bool {
    let mut correlated = false;
    let walked = each_compound_outer_reference(subselect, outer_scope, &[], &mut |_| {
        correlated = true;
        Ok(())
    });
    correlated || walked.is_err()
}

/// The compound `subselect` with each of its arms' outer references
/// replaced by a register holding the current outer row's value, loaded
/// here: the arms themselves then compile against their own tables only.
pub(super) fn bind_outer_references(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    outer_scope: &Scope,
    subselect: &Select,
) -> Result<Select, CodegenError> {
    each_compound_outer_reference(subselect, outer_scope, &[], &mut |expr| {
        let value = OuterValue {
            register: compile_value(em, reg, outer_scope, expr)?,
            affinity: expr_affinity(outer_scope, expr).unwrap_or(Affinity::Blob),
            collation: expr_collation(outer_scope, expr).unwrap_or(Collation::Binary),
        };
        expr.kind = value.into_expr_kind();
        Ok(())
    })
}

/// How one column of `lhs IN (SELECT ...)` compares.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Comparison {
    pub(crate) collation: Collation,
    pub(crate) affinity: Affinity,
}

/// How each of `lhs` compares with the subquery's column facing it, as in
/// sqlite3: the affinity of the two sides combined, and the collation of
/// an explicit `COLLATE` (left first), else of the left column, else of
/// the subquery's. A compound's columns are those of its *last* arm.
pub(super) fn in_comparisons(
    outer_scope: &Scope,
    lhs: &[Expr],
    subselect: &Select,
) -> Result<Vec<Comparison>, CodegenError> {
    let last = subselect.compound.last().map(arm_as_select);
    let mut arm = last.as_ref().unwrap_or(subselect);
    // `SELECT * FROM (...)`, which a `VALUES` list parses as, compares as
    // what it wraps: an expression there has no affinity of its own.
    let inner_last;
    if let (Some(from), [ResultColumn::Star]) = (&arm.from, arm.columns.as_slice()) {
        if let (true, TableRefKind::Subquery(inner)) = (from.joins.is_empty(), &from.first.kind) {
            inner_last = inner.compound.last().map(arm_as_select);
            arm = inner_last.as_ref().unwrap_or(inner);
        }
    }
    let scope = own_scope(arm, outer_scope)?.with_outer(outer_scope.clone());
    // (affinity, explicit collation, column collation) per result column.
    let mut columns = Vec::new();
    for column in &arm.columns {
        match column {
            ResultColumn::Expr { expr, .. } => columns.push((
                expr_affinity(&scope, expr),
                collation_of(expr),
                expr_collation(&scope, expr),
            )),
            ResultColumn::Star | ResultColumn::TableStar { .. } => {
                let of_star = |b: &&TableBinding| match column {
                    ResultColumn::TableStar { table } => b.matches_qualifier(table),
                    _ => true,
                };
                for binding in scope.tables.iter().filter(of_star) {
                    let schema = &binding.schema;
                    columns.extend((0..schema.columns.len()).map(|i| {
                        (
                            schema.column_types.get(i).map(|t| affinity_of(t)),
                            None,
                            schema.column_collations.get(i).copied(),
                        )
                    }));
                }
            }
        }
    }
    Ok(lhs
        .iter()
        .enumerate()
        .map(|(i, left)| {
            let (affinity, explicit, declared) =
                columns.get(i).copied().unwrap_or((None, None, None));
            Comparison {
                collation: collation_of(left)
                    .or(explicit)
                    .or_else(|| expr_collation(outer_scope, left))
                    .or(declared)
                    .unwrap_or(Collation::Binary),
                affinity: comparison_affinity(expr_affinity(outer_scope, left), affinity),
            }
        })
        .collect())
}

/// `register`, or a copy of it with `affinity` applied: what an `IN` set
/// stores and is probed with, `Found` comparing encoded keys.
pub(super) fn with_affinity(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    register: i32,
    affinity: Affinity,
) -> i32 {
    use crate::vm::row::{Instruction, Opcode};
    if affinity == Affinity::Blob {
        return register;
    }
    let copy = reg.alloc();
    em.emit(Instruction::new(Opcode::Copy, register, copy, 0));
    em.emit(Instruction::new(
        Opcode::Affinity,
        copy,
        i32::from(affinity.to_p4_byte()),
        0,
    ));
    copy
}
