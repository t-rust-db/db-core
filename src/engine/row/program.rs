// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! Runs an already compiled [`Program`] over paged storage: the one place
//! where a [`Vm`] gets its storage hooks, for [`super::RowEngine`] and for
//! callers that compile programs themselves.
//!
//! These functions see opcodes, not SQL, so the checks [`super::RowEngine`]
//! makes from a statement's text (foreign keys, triggers) do not happen
//! here. Use [`super::RowEngine`] to run SQL.

use std::cell::RefCell;
use std::rc::Rc;

use super::adapter::{BtreeSchemaStorage, PagerTransaction, StorageFactory};
use crate::storage::row::header::DatabaseHeader;
use crate::storage::row::pager::Pager;
use crate::storage::row::vfs::PageSource;
use crate::value::Value;
use crate::vm::row::{execute, ExecError, Program, TransactionError, Vm};

/// A database `ATTACH`ed next to `main`.
pub(super) struct Attached {
    pub(super) index: u32,
    pub(super) pager: Rc<RefCell<Pager>>,
    pub(super) header: DatabaseHeader,
}

/// A `Vm` that can only read `source`.
pub(super) fn reader<P: PageSource + ?Sized + 'static>(
    source: Rc<P>,
    header: DatabaseHeader,
    attached: &[Attached],
) -> Vm {
    let mut vm = Vm::new();
    vm.set_text_encoding(header.text_encoding);
    let mut factory = StorageFactory::read_only(Rc::clone(&source), header);
    for db in attached {
        factory = factory.with_database(db.index, Rc::clone(&db.pager), None, db.header);
    }
    vm.set_cursor_factory(Box::new(factory));
    vm.set_transaction_hook(Box::new(PagerTransaction::read_only(source, header)));
    vm
}

/// A `Vm` that reads and writes `pager`; `autocommit` is `false` inside a
/// transaction an earlier program opened.
pub(super) fn writer(
    pager: &Rc<RefCell<Pager>>,
    header: DatabaseHeader,
    autocommit: bool,
    attached: &[Attached],
) -> Vm {
    let mut vm = Vm::new();
    vm.set_text_encoding(header.text_encoding);
    vm.set_autocommit(autocommit);
    let mut factory = StorageFactory::writable(Rc::clone(pager), Rc::clone(pager), header);
    let mut transaction = PagerTransaction::writable(Rc::clone(pager), Rc::clone(pager), header);
    for db in attached {
        factory = factory.with_database(
            db.index,
            Rc::clone(&db.pager),
            Some(Rc::clone(&db.pager)),
            db.header,
        );
        transaction = transaction.with_attached(Rc::clone(&db.pager));
    }
    vm.set_cursor_factory(Box::new(factory));
    vm.set_transaction_hook(Box::new(transaction));
    vm.set_schema_storage(Box::new(BtreeSchemaStorage::new(Rc::clone(pager), header)));
    vm
}

/// Runs `program` read-only over `source`: a `VfsPageSource`, a [`Pager`],
/// or a shared `Rc<RefCell<Pager>>`.
///
/// # Errors
/// Any [`ExecError`] the program raises, including a write opcode.
pub fn read<P: PageSource + ?Sized + 'static>(
    program: &Program,
    source: Rc<P>,
    header: DatabaseHeader,
) -> Result<Vec<Vec<Value>>, ExecError> {
    execute(&mut reader(source, header, &[]), program)
}

/// [`read`] with the program's parameters bound to `params`.
///
/// # Errors
/// As [`read`].
pub fn read_with_params<P: PageSource + ?Sized + 'static>(
    program: &Program,
    source: Rc<P>,
    header: DatabaseHeader,
    params: Vec<Value>,
) -> Result<Vec<Vec<Value>>, ExecError> {
    let mut vm = reader(source, header, &[]);
    vm.bind_params(params);
    execute(&mut vm, program)
}

/// Runs a write program over `pager` as its own transaction.
///
/// # Errors
/// Any [`ExecError`] the program raises, or a failed flush. Nothing the
/// program wrote reaches the file when it fails outside a transaction of
/// its own.
pub fn write(
    program: &Program,
    pager: Pager,
    header: DatabaseHeader,
) -> Result<Vec<Vec<Value>>, ExecError> {
    let pager = Rc::new(RefCell::new(pager));
    step(program, &pager, header, true).map(|outcome| outcome.rows)
}

/// What one [`step`] did.
#[derive(Debug)]
pub struct Step {
    /// The rows the program returned.
    pub rows: Vec<Vec<Value>>,
    /// `false` while a transaction is open: pass it to the next [`step`].
    pub autocommit: bool,
}

/// Runs one program of a session over a shared `pager`, so that `BEGIN` in
/// one program and `COMMIT` in a later one see each other. Outside a
/// transaction the program is flushed when it halts cleanly and rolled back
/// when it fails.
///
/// # Errors
/// Any [`ExecError`] the program raises, or a failed flush or rollback.
pub fn step(
    program: &Program,
    pager: &Rc<RefCell<Pager>>,
    header: DatabaseHeader,
    autocommit: bool,
) -> Result<Step, ExecError> {
    let mut vm = writer(pager, header, autocommit, &[]);
    let rows = match execute(&mut vm, program) {
        Ok(rows) => rows,
        Err(e) => {
            if vm.autocommit() {
                pager.borrow_mut().rollback().map_err(|r| {
                    transaction_error(format!("{e}; rolling back its writes also failed: {r}"))
                })?;
            }
            return Err(e);
        }
    };
    if vm.autocommit() {
        pager.borrow_mut().flush().map_err(|e| {
            transaction_error(format!(
                "failed to flush pending writes on statement commit: {e}"
            ))
        })?;
    }
    Ok(Step {
        rows,
        autocommit: vm.autocommit(),
    })
}

fn transaction_error(message: String) -> ExecError {
    ExecError::TransactionFailed(TransactionError(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::row::compile_statement;
    use crate::engine::row::dump::open;
    use crate::engine::row::{CreateOptions, RowEngine};
    use crate::storage::row::btree::TableCursor;
    use crate::storage::row::schema::read_schema;
    use crate::storage::row::vfs::UnixVfs;

    /// A failed statement leaves nothing behind for the next one to flush.
    #[test]
    fn a_failed_step_outside_a_transaction_is_rolled_back() {
        let path = std::env::temp_dir().join(format!("db-core-step-{}.db", std::process::id()));
        std::fs::remove_file(&path).ok();
        drop(
            RowEngine::create(
                &path,
                CreateOptions::default(),
                "CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (9);",
            )
            .unwrap(),
        );
        let (header, pager) = open(&UnixVfs, &path).unwrap();
        let schemas = {
            let mut cursor = TableCursor::new(&pager, &header, 1);
            read_schema(&mut cursor, header.text_encoding).unwrap()
        };
        let compile = |sql| compile_statement(sql, &schemas, &[]).unwrap();
        let pager = Rc::new(RefCell::new(pager));
        let duplicate = compile("INSERT INTO t VALUES (1), (9)");
        assert!(step(&duplicate, &pager, header, true).is_err());
        step(&compile("INSERT INTO t VALUES (2)"), &pager, header, true).unwrap();
        let rows = step(&compile("SELECT id FROM t"), &pager, header, true)
            .unwrap()
            .rows;
        std::fs::remove_file(&path).ok();
        assert_eq!(rows, vec![vec![Value::Integer(2)], vec![Value::Integer(9)]]);
    }

    #[test]
    fn write_then_read_with_and_without_parameters() {
        let path = std::env::temp_dir().join(format!("db-core-program-{}.db", std::process::id()));
        std::fs::remove_file(&path).ok();
        drop(
            RowEngine::create(
                &path,
                CreateOptions::default(),
                "CREATE TABLE t (id INTEGER PRIMARY KEY);",
            )
            .unwrap(),
        );
        let (header, pager) = open(&UnixVfs, &path).unwrap();
        let schemas = {
            let mut cursor = TableCursor::new(&pager, &header, 1);
            read_schema(&mut cursor, header.text_encoding).unwrap()
        };
        let compile = |sql| compile_statement(sql, &schemas, &[]).unwrap();
        write(&compile("INSERT INTO t VALUES (1), (2)"), pager, header).unwrap();

        let (header, pager) = open(&UnixVfs, &path).unwrap();
        let source = Rc::new(pager);
        let all = read(&compile("SELECT id FROM t"), Rc::clone(&source), header).unwrap();
        let bound = read_with_params(
            &compile("SELECT id FROM t WHERE id = ?"),
            source,
            header,
            vec![Value::Integer(2)],
        )
        .unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(all, vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]);
        assert_eq!(bound, vec![vec![Value::Integer(2)]]);
    }
}
