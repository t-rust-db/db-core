// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! The `RETURNING` clause of `INSERT`, `UPDATE` and `DELETE`: one
//! `ResultRow` per row the statement writes, read from the table itself.
//! The clause travels on the [`Emitter`], so the write sites need no
//! argument for it: without one, both entry points emit nothing.

use crate::codegen::row::expr::compile_value;
use crate::codegen::row::first_reg;
use crate::codegen::row::select::CodegenError;
use crate::codegen::row::{Emitter, RegAlloc, Scope, TableSchema};
use crate::parser::ast::{Expr, ExprKind, ResultColumn};
use crate::parser::Span;
use crate::vm::row::{Instruction, Opcode};

/// The clause of the statement being compiled, and what its subqueries read.
#[derive(Debug)]
pub(crate) struct Returning {
    pub(crate) columns: Vec<ResultColumn>,
    pub(crate) catalog: Vec<TableSchema>,
}

/// Returns the row under `cursor`.
pub(crate) fn emit_returning(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    cursor: i32,
) -> Result<(), CodegenError> {
    let Some(returning) = em.returning() else {
        return Ok(());
    };
    let scope = Scope::single(schema, cursor).with_catalog(returning.catalog.as_slice());
    let exprs = expressions(&returning.columns, schema)?;
    let out: Vec<i32> = exprs.iter().map(|_| reg.alloc()).collect();
    for (expr, &dest) in exprs.iter().zip(&out) {
        let value = compile_value(em, reg, &scope, expr)?;
        em.emit(Instruction::new(Opcode::Copy, value, dest, 0));
    }
    let count = i32::try_from(out.len()).unwrap_or(0);
    em.emit(Instruction::new(
        Opcode::ResultRow,
        first_reg(&out)?,
        count,
        0,
    ));
    Ok(())
}

/// Returns the row just written under the rowid in `rowid_reg`, through a
/// cursor of its own: the writing cursor keeps its place.
pub(crate) fn emit_returning_written(
    em: &mut Emitter,
    reg: &mut RegAlloc,
    schema: &TableSchema,
    rowid_reg: i32,
) -> Result<(), CodegenError> {
    if em.returning().is_none() {
        return Ok(());
    }
    let cursor = reg.alloc_cursor();
    let root_page = crate::codegen::row::index_maintenance::valid_table_root_page(schema)?;
    em.emit(Instruction::new(
        Opcode::OpenRead,
        cursor,
        root_page,
        schema.database_p3(),
    ));
    let done = em.new_label();
    let seek = em.emit(Instruction::new(Opcode::SeekRowid, cursor, 0, rowid_reg));
    em.patch_p2(seek, done);
    emit_returning(em, reg, schema, cursor)?;
    em.place(done);
    Ok(())
}

/// One expression per value returned: `*` spelled out.
fn expressions(columns: &[ResultColumn], schema: &TableSchema) -> Result<Vec<Expr>, CodegenError> {
    let mut exprs = Vec::new();
    for column in columns {
        match column {
            ResultColumn::Expr { expr, .. } => exprs.push(expr.clone()),
            ResultColumn::Star => exprs.extend(schema.columns.iter().map(|name| Expr {
                kind: ExprKind::Column {
                    table: None,
                    catalog: None,
                    name: name.clone(),
                },
                span: Span {
                    line: 0,
                    column: 0,
                    offset: 0,
                    len: 0,
                },
            })),
            // sqlite3 refuses `t.*` here.
            ResultColumn::TableStar { .. } => {
                return Err(CodegenError::Unsupported {
                    reason: "RETURNING may not use \"TABLE.*\" wildcards".to_string(),
                })
            }
        }
    }
    Ok(exprs)
}
