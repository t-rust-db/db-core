// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `REPLACE` of several rows into a table that its own `ON DELETE` actions
//! reach (#1065). sqlite3 runs the actions for each removed row before it
//! writes the next one, so later rows see what they did. Such a statement
//! runs as one program per row, under one undo point.

use std::collections::HashMap;

use crate::codegen::row::dispatch::dispatch_insert;
use crate::parser::ast::InsertSource;
use crate::parser::row::error::{parse_insert, ParseOutcome};
use crate::parser::row::tokenizer::{Keyword, TokenKind, Tokenizer};
use crate::value::Value;
use crate::vm::row::{execute, Program};

use super::{is_action, Cell, EngineError, ErrorKind, Guard, QueryResult, RowEngine};
use crate::engine::row::{bind_params, parameter_count};

impl Guard {
    /// Whether the actions of one row the statement writes can reach the
    /// rows it writes after it.
    pub(in crate::engine::row) fn acts_between_rows(&self) -> bool {
        self.keys
            .iter()
            .any(|w| w.rewrites && w.key.parent_deleted && is_action(w.key.on_delete))
    }
}

impl RowEngine {
    /// One program for each row of `stmt`, when it is an `INSERT` of
    /// several rows of `VALUES`. `None` also for an upsert or a subquery:
    /// sqlite3 evaluates a subquery before any row is written.
    pub(in crate::engine::row) fn row_programs(
        &self,
        stmt: &str,
    ) -> Result<Option<Vec<Program>>, EngineError> {
        let ParseOutcome::Accepted(insert) = parse_insert(stmt) else {
            return Ok(None);
        };
        let InsertSource::Values(rows) = &insert.source else {
            return Ok(None);
        };
        let subquery = Tokenizer::tokenize(stmt)
            .iter()
            .any(|t| matches!(t.kind, TokenKind::Keyword(Keyword::SELECT)));
        if rows.len() < 2 || !insert.upsert.is_empty() || subquery {
            return Ok(None);
        }
        let (schemas, views) = self.connection_catalog()?;
        rows.iter()
            .map(|row| {
                let mut one = (*insert).clone();
                one.source = InsertSource::Values(vec![row.clone()]);
                dispatch_insert(one, &schemas, &views)
                    .map_err(|e| EngineError::new(ErrorKind::Compile, e))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    /// Runs `programs` one after the other as one statement. `snapshots`
    /// is its undo point, one per file.
    pub(in crate::engine::row) fn run_rows_apart(
        &mut self,
        guard: Guard,
        programs: &[Program],
        params: Option<&[Value]>,
        snapshots: Vec<HashMap<u32, Vec<u8>>>,
    ) -> Result<QueryResult, EngineError> {
        let start = self.connection;
        match self.write_rows(guard, programs, params) {
            Ok((acted, deferred)) => {
                if self.autocommit {
                    self.flush_all()?;
                }
                self.defer_keys(deferred);
                // Every row counts for `changes()`, no action does.
                self.connection.changes = self
                    .connection
                    .total_changes
                    .saturating_sub(start.total_changes);
                self.connection.total_changes = self.connection.total_changes.saturating_add(acted);
                Ok(QueryResult::default())
            }
            Err(e) => {
                self.connection = start;
                self.undo(self.autocommit, snapshots, &e)?;
                Err(e)
            }
        }
    }

    /// The rows the actions wrote and the deferred keys broken.
    fn write_rows(
        &mut self,
        mut guard: Guard,
        programs: &[Program],
        params: Option<&[Value]>,
    ) -> Result<(i64, Vec<super::Watched>), EngineError> {
        let mut acted = 0i64;
        let mut written = Vec::new();
        for program in programs {
            self.refresh_guard(&mut guard)?;
            let mut vm = self.writable_vm();
            vm.track_written();
            // Parameters are numbered across the statement, so a row takes
            // the values up to its highest.
            let row_params = params.map(|p| p.get(..parameter_count(program)).unwrap_or(p));
            bind_params(&mut vm, program, row_params)?;
            execute(&mut vm, program).map_err(|e| EngineError::new(ErrorKind::Execute, e))?;
            let replaced: Vec<Vec<Cell>> = vm
                .replaced_rows()
                .iter()
                .map(|row| row.iter().cloned().map(Cell::from).collect())
                .collect();
            let moved = vm.moved_rows().to_vec();
            let changed =
                self.act_on_foreign_keys(&mut guard, &replaced, moved, vm.written_rows())?;
            acted = acted.saturating_add(changed);
            written.extend_from_slice(vm.written_rows());
            self.connection = vm.connection_state(true);
        }
        let deferred = self.verify_foreign_keys(guard, self.autocommit, &written)?;
        Ok((acted, deferred))
    }

    /// Brings what `guard` remembers of the rows up to the row about to be
    /// written. The orphans stay those from before the statement.
    fn refresh_guard(&self, guard: &mut Guard) -> Result<(), EngineError> {
        for watched in &mut guard.keys {
            let Some(engine) = self.database(watched.database) else {
                continue;
            };
            let key = &watched.key;
            if watched.parent_rows.is_some() {
                watched.parent_rows =
                    Some(engine.action_rows(&key.parent, &key.parent_columns, &key.comparisons)?);
            }
            if watched.lookup.is_none() {
                watched.before.referenced = engine.key_state(key)?.referenced;
            }
        }
        Ok(())
    }
}
