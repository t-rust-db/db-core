// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! A result column's alias named in `WHERE`, as sqlite3 allows it.
use crate::codegen::row::{CodegenError, TableSchema};
use crate::parser::ast::{Expr, ExprKind, ResultColumn, Select};

use super::walk::each_expr_column_mut;

/// `select` with each alias of its `WHERE` replaced by the expression it
/// names, or `None` when it names none. A column of a `FROM` table wins
/// over an alias of the same name.
pub(crate) fn resolve_where_aliases(
    select: &Select,
    schemas: &[TableSchema],
) -> Result<Option<Select>, CodegenError> {
    let Some(filter) = &select.where_clause else {
        return Ok(None);
    };
    let is_column = |name: &str| {
        ["rowid", "_rowid_", "oid"]
            .iter()
            .any(|r| r.eq_ignore_ascii_case(name))
            || schemas
                .iter()
                .any(|s| s.columns.iter().any(|c| c.eq_ignore_ascii_case(name)))
    };
    let aliased = |name: &str| -> Option<&Expr> {
        select.columns.iter().find_map(|result| match result {
            ResultColumn::Expr {
                expr,
                alias: Some(alias),
            } if alias.eq_ignore_ascii_case(name) => Some(expr),
            _ => None,
        })
    };
    let mut filter = filter.clone();
    let mut replaced = false;
    each_expr_column_mut(&mut filter, &mut |expr: &mut Expr| {
        if let ExprKind::Column {
            table: None, name, ..
        } = &expr.kind
        {
            if let (false, Some(named)) = (is_column(name), aliased(name)) {
                *expr = named.clone();
                replaced = true;
            }
        }
        Ok(())
    })?;
    Ok(replaced.then(|| Select {
        where_clause: Some(filter),
        ..select.clone()
    }))
}
