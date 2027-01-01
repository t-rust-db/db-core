//! The storage-agnostic cursor trait ADR 0008 calls for: `vm::row`
//! defines this boundary itself and an adapter crate (e.g. `db-storage`)
//! implements it over a real b-tree, rather than `vm::row` depending on
//! `db-storage` directly (ADR 0006's storage-agnostic stance for
//! `db-core`). [`InMemoryCursor`] is the mock implementation this
//! phase's tests exercise the dispatch loop against; real
//! `db-storage::row::btree::TableCursor` wiring is a follow-up (the
//! largest remaining sqlite-rs VDBE file, `cursor.rs`, 4,498 lines).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::aggregate::{AggState, AggregateError};
use super::program::{GroupKeyColumn, SortKeyColumn};
use super::record::{
    decode_column, decode_column_with, decode_record, encode_record, parse_header,
    parse_header_into, RecordError,
};
use crate::value::{Collation, TextEncoding, Value};

/// A storage failure under a cursor (#873): reading or writing the file
/// that backs it failed -- a corrupt page, an I/O error. The storage
/// adapters used to turn it into "no row" / "end of table", so a corrupt
/// file returned wrong answers (`count(*)` = 0, no rows) instead of an
/// error. Reaching the end, or a miss, is never an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorError(pub String);

impl std::fmt::Display for CursorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CursorError {}

/// What a cursor operation that can touch storage returns (#873).
pub type CursorResult<T> = Result<T, CursorError>;

/// A forward-scanning, row-at-a-time cursor over a table's rows.
/// Mirrors the read-only subset of sqlite-rs's `TableCursor` interface
/// that the `Rewind`/`Next`/`Column`/`Rowid` opcodes need.
pub trait Cursor {
    /// Positions the cursor at the first row. Returns `true` if a row
    /// exists (matches sqlite-rs's `Rewind`: "jump to p2 if empty", so
    /// `false` here is the jump condition).
    fn rewind(&mut self) -> CursorResult<bool>;

    /// Advances to the next row. Returns `true` if there was one.
    fn next(&mut self) -> CursorResult<bool>;

    /// Positions the cursor at the last row. Returns `true` if a row
    /// exists (matches sqlite-rs's `Last`). Default `false` so cursor
    /// kinds that don't support backward positioning yet don't each
    /// have to repeat the same stub.
    fn last(&mut self) -> CursorResult<bool> {
        Ok(false)
    }

    /// Moves to the previous row. Returns `true` if there was one.
    /// Default `false`, same rationale as [`Cursor::last`].
    fn prev(&mut self) -> CursorResult<bool> {
        Ok(false)
    }

    /// Reads column `col` of the current row; `None` if the cursor has no
    /// current row (`rewind`/`next` last returned `false`, or nothing has
    /// positioned it yet). The dispatch loop turns `None` into
    /// `ExecError::NoCurrentRow` -- a malformed program is a typed error,
    /// never a panic (db-core#231). A `col` past the row's width reads
    /// `Value::Null`, as in SQLite.
    fn column(&self, col: usize) -> CursorResult<Option<Value>>;

    /// The current row's rowid; `None` if there is no current row
    /// (db-core#231, same contract as [`Self::column`]).
    fn rowid(&self) -> Option<i64>;

    /// Seeks directly to the row with `rowid`, without a linear
    /// `rewind`/`next` scan (`Opcode::SeekRowid`). Returns `true` (and
    /// positions the cursor there) if it exists; `false` (and leaves
    /// the cursor with no current row) on a miss. Default `false` --
    /// unsupported, same rationale as [`Cursor::last`] -- so a real
    /// b-tree-backed adapter (db-core#81) is the one expected to
    /// override this with an actual key-based seek; this crate's own
    /// in-memory fixtures ([`InMemoryCursor`], [`EphemeralTableCursor`])
    /// override it too, cheaply, since they already index by rowid.
    fn seek(&mut self, _rowid: i64) -> CursorResult<bool> {
        Ok(false)
    }

    /// The current row's raw, still-encoded record bytes, for an
    /// adapter that wants to decode lazily rather than eagerly on
    /// every [`Cursor::column`] call (db-core#81) -- e.g. a real
    /// b-tree cursor already holds a page's raw bytes and would rather
    /// decode once, on demand, than per column. `None` if this cursor
    /// kind doesn't retain raw bytes (every cursor kind in this crate
    /// decodes eagerly at `insert` time instead, so none override this)
    /// or has no current row. Not consumed by any opcode dispatch in
    /// this crate today -- unlike [`Cursor::current_blob`] (the
    /// sorter's own record blob, which `Opcode::SorterData` does
    /// dispatch), this exists purely as a hook for a real adapter.
    fn payload(&self) -> CursorResult<Option<Rc<[u8]>>> {
        Ok(None)
    }

    /// Inserts a decoded row under `rowid`. Returns `false` if this
    /// cursor kind doesn't support insertion (e.g. [`InMemoryCursor`],
    /// a read-only fixture) -- `Opcode::Insert`'s dispatch turns that
    /// into an error. Default no-op so read-only cursor kinds don't
    /// each have to repeat the same stub.
    fn insert(&mut self, _rowid: i64, _values: Vec<Value>) -> CursorResult<bool> {
        Ok(false)
    }

    /// Buffers a record-encoded row for later sorting (`Opcode::
    /// SorterInsert`). Returns `false` if this cursor kind isn't a
    /// sorter. Default no-op, matching [`Cursor::insert`]'s convention.
    fn sorter_insert(&mut self, _blob: Rc<[u8]>) -> bool {
        false
    }

    /// The current row's raw record bytes (`Opcode::SorterData`) --
    /// `None` if this cursor kind isn't a sorter, or the sorter has no
    /// current row (unsorted, empty, or exhausted).
    fn current_blob(&self) -> Option<Value> {
        None
    }

    /// Deletes the row at the current position. Returns `false` if this
    /// cursor kind doesn't support deletion. Default no-op, same
    /// rationale as [`Cursor::insert`].
    fn delete(&mut self) -> CursorResult<bool> {
        Ok(false)
    }

    /// The rowid `Opcode::NewRowid` should hand out next for this
    /// cursor's table -- one past the largest rowid currently stored.
    /// Default `1`, matching sqlite-rs's behaviour for a table with no
    /// rows yet; cursor kinds that don't track insertion (e.g.
    /// read-only fixtures) never have `Opcode::NewRowid` run against
    /// them in practice.
    fn next_rowid(&self) -> CursorResult<i64> {
        Ok(1)
    }

    /// Inserts an index entry (`db-core#96`'s secondary-index
    /// maintenance): `key` is the indexed column values followed by the
    /// row's rowid, matching `IdxInsert`'s register-run convention.
    /// Returns `false` if this cursor kind isn't an index cursor.
    /// Storage-agnostic stand-in for a real b-tree index -- entries are
    /// looked up by exact equality ([`Cursor::idx_delete`]), not ordered
    /// range scan (that's `#94`'s index-scan codegen, a separate
    /// ticket).
    fn idx_insert(&mut self, _key: Vec<Value>) -> CursorResult<bool> {
        Ok(false)
    }

    /// Deletes the index entry equal to `key` (see [`Cursor::idx_insert`]).
    /// Returns `false` if no such entry exists, or this cursor kind
    /// isn't an index cursor.
    fn idx_delete(&mut self, _key: &[Value]) -> CursorResult<bool> {
        Ok(false)
    }

    /// Locates (creating on first sight) the group `blob` -- this
    /// row's `MakeRecord`-encoded bytes -- belongs to, making it the
    /// current group (`Opcode::HashAggFind`'s dispatch target); `blob`
    /// itself is retained only if this is the group's first row.
    /// Returns `false` if this cursor kind isn't a hash-aggregation
    /// cursor.
    fn hash_agg_find(&mut self, _blob: Rc<[u8]>) -> bool {
        false
    }

    /// Folds `args` into accumulator `slot` of the current group
    /// (`Opcode::HashAggStep`'s dispatch target). `Ok(false)` if this
    /// cursor kind isn't a hash-aggregation cursor, or no group is
    /// current yet.
    fn hash_agg_step(
        &mut self,
        _slot: usize,
        _name: &str,
        _args: &[Value],
        _collation: Collation,
    ) -> Result<bool, AggregateError> {
        Ok(false)
    }

    /// The current group's accumulators, indexed by `Opcode::
    /// HashAggStep`'s `p1` slot -- `Opcode::HashAggData`'s dispatch
    /// target installs these into `Vm`'s aggregate-context table so
    /// the ordinary `AggFinal` opcodes that follow need no
    /// hash-specific case at all. `None` if this cursor kind isn't a
    /// hash-aggregation cursor, or there is no current group.
    fn hash_agg_group_accumulators(&self) -> Option<&[Option<AggState>]> {
        None
    }

    /// A fast, O(1) row count for this cursor's table, if this cursor
    /// kind tracks one (`Opcode::Count`'s fast path, db-core#127). `None`
    /// (the default) tells the dispatcher to fall back to a full
    /// `rewind`/`next` scan instead.
    fn count(&self) -> CursorResult<Option<i64>> {
        Ok(None)
    }

    /// Appends `rowid` under `key` into this automatic-index cursor
    /// (`Opcode::AutoIndexInsert`, db-core#127) -- the transient index a
    /// join plan builds over one side's rows in memory, never touching
    /// storage. Returns `false` if this cursor kind isn't an
    /// automatic-index cursor.
    fn auto_index_insert(
        &mut self,
        _key: Vec<Value>,
        _collations: &[Collation],
        _rowid: i64,
    ) -> bool {
        false
    }

    /// Seeks this automatic-index cursor to the first entry equal to
    /// `key` (`Opcode::AutoIndexSeek`). Returns `false` (and leaves no
    /// current entry) on a miss, or if this cursor kind isn't an
    /// automatic-index cursor.
    fn auto_index_seek(&mut self, _key: &[Value], _collations: &[Collation]) -> bool {
        false
    }

    /// Advances this automatic-index cursor to the next entry sharing
    /// the current entry's key (`Opcode::AutoIndexNext`). Returns
    /// `false` if there wasn't one, or this cursor kind isn't an
    /// automatic-index cursor.
    fn auto_index_next(&mut self) -> bool {
        false
    }

    /// Seeks this index cursor to the first entry whose key equals
    /// `key` exactly (`Opcode::SeekIndexEq`/`Found`/`NoConflict`,
    /// db-core#126). Returns `false` (and leaves no current entry) on a
    /// miss, or if this cursor kind isn't an index cursor.
    fn seek_index_eq(&mut self, _key: &[Value], _collations: &[Collation]) -> CursorResult<bool> {
        Ok(false)
    }

    /// Seeks this index cursor to the first entry whose key is `>=`
    /// `key` (`Opcode::SeekIndexGE`, db-core#126). Returns `false` (and
    /// leaves no current entry) if no such entry exists, or this cursor
    /// kind isn't an index cursor.
    fn seek_index_ge(&mut self, _key: &[Value], _collations: &[Collation]) -> CursorResult<bool> {
        Ok(false)
    }

    /// Compares this index cursor's current entry's key against `key`
    /// (`Opcode::IdxCompareGT`/`IdxLE`, db-core#126). `None` if this
    /// cursor kind isn't an index cursor, or there is no current entry.
    fn idx_compare(&self, _key: &[Value], _collations: &[Collation]) -> Option<std::cmp::Ordering> {
        None
    }

    /// This index cursor's current entry's trailing rowid column
    /// (`Opcode::IdxRowid`, db-core#126) -- distinct from
    /// [`Cursor::rowid`] since an index entry's "rowid" is itself one
    /// more key column, not the entry's own identity the way a table
    /// cursor's rowid is. `None` if this cursor kind isn't an index
    /// cursor, or there is no current entry.
    fn idx_rowid(&self) -> Option<i64> {
        None
    }

    /// `Found`/`NoConflict` on an ephemeral index (sqlite-rs
    /// `CursorSlot::Ephemeral`): membership of the normalized, encoded
    /// key, remembering it as the cursor's `last_key`. `None` means "not
    /// an ephemeral index" and the dispatcher falls back to
    /// [`Self::seek_index_eq`] (#134).
    fn found(&mut self, _key: &[Value], _collations: &[Collation]) -> Option<bool> {
        None
    }

    /// `IdxInsert` on an ephemeral index: store `stored` (the key columns
    /// plus `p5` trailing payload columns) under the normalized, encoded
    /// `key`. `None` means "not an ephemeral index" and the dispatcher
    /// falls back to [`Self::idx_insert`] (#134).
    fn ephemeral_idx_insert(
        &mut self,
        _key: &[Value],
        _collations: &[Collation],
        _stored: Vec<Value>,
    ) -> Option<bool> {
        None
    }

    /// `Insert` with the exact record bytes `MakeRecord` produced, so a
    /// storage-backed cursor writes them byte-for-byte instead of
    /// re-encoding decoded values. `None` means "decode and use
    /// [`Self::insert`]" (the in-memory cursors) (#134).
    fn insert_payload(&mut self, _rowid: i64, _payload: &Rc<[u8]>) -> CursorResult<Option<bool>> {
        Ok(None)
    }

    /// `Opcode::FilterAdd`: records `key` in this cursor's bloom
    /// pre-filter (db-core#527, mirroring sqlite3's own `FilterAdd`).
    /// The default is a no-op -- only [`EphemeralIndexCursor`] keeps a
    /// filter; every other cursor kind is either scanned directly (no
    /// probe to skip) or backed by a b-tree seek cheap enough that a
    /// bloom pre-check isn't worth the bits.
    fn filter_add(&mut self, _key: &[Value], _collations: &[Collation]) {}

    /// `Opcode::Filter`: `false` means `key` is **definitely absent** --
    /// codegen can jump straight past the exact `Found`/`NotFound` probe
    /// (db-core#527). The default is `true` ("maybe present"), which is
    /// always safe: it just means every row falls through to the real
    /// probe, exactly as if no `Filter` had been emitted.
    fn filter_maybe_present(&self, _key: &[Value], _collations: &[Collation]) -> bool {
        true
    }

    /// `Opcode::Update`: rewrites the current row to `payload` under the
    /// same `rowid`, as one combined operation rather than
    /// [`Self::delete`] followed by [`Self::insert_payload`] (db-core#524).
    /// `None` means "not supported directly" and the dispatcher falls
    /// back to that pair.
    fn update_payload(&mut self, _rowid: i64, _payload: &Rc<[u8]>) -> CursorResult<Option<bool>> {
        Ok(None)
    }

    /// `OpenDup`: a second cursor over the same underlying rows with a
    /// fresh position (sqlite-rs: ephemeral tables only). `None` means
    /// the dispatcher re-opens through the cursor factory instead (#134).
    fn dup(&self) -> Option<Box<dyn Cursor>> {
        None
    }

    /// First value `Sequence` hands out for this cursor kind — 1 for an
    /// ephemeral table, 0 otherwise (sqlite-rs) (#134).
    fn sequence_base(&self) -> i64 {
        0
    }
}

/// An in-memory table: a fixed set of rows, each a fixed-width `Vec<
/// Value>`, addressed by position (`rowid` is the 1-based row index).
/// The mock [`Cursor`] implementation this phase's tests scan against.
pub struct InMemoryCursor {
    rows: Vec<Vec<Value>>,
    pos: Option<usize>,
}

impl InMemoryCursor {
    /// Builds a cursor over `rows`, unpositioned until the first `rewind`/`last`.
    pub fn new(rows: Vec<Vec<Value>>) -> Self {
        InMemoryCursor { rows, pos: None }
    }
}

impl Cursor for InMemoryCursor {
    fn rewind(&mut self) -> CursorResult<bool> {
        Ok({
            self.pos = if self.rows.is_empty() { None } else { Some(0) };
            self.pos.is_some()
        })
    }

    fn next(&mut self) -> CursorResult<bool> {
        Ok({
            let next = self.pos.map_or(0, |p| p.saturating_add(1));
            if next < self.rows.len() {
                self.pos = Some(next);
                true
            } else {
                self.pos = None;
                false
            }
        })
    }

    fn last(&mut self) -> CursorResult<bool> {
        Ok({
            self.pos = self.rows.len().checked_sub(1);
            self.pos.is_some()
        })
    }

    fn prev(&mut self) -> CursorResult<bool> {
        Ok({
            // `checked_sub` folds the "already at the first entry" case into
            // the "not positioned" one: both leave the cursor off the table.
            self.pos = self.pos.and_then(|p| p.checked_sub(1));
            self.pos.is_some()
        })
    }

    fn column(&self, col: usize) -> CursorResult<Option<Value>> {
        let current = || -> Option<Value> {
            let row = self.rows.get(self.pos?)?;
            Some(row.get(col).cloned().unwrap_or(Value::Null))
        };
        Ok(current())
    }

    fn rowid(&self) -> Option<i64> {
        Some(i64::try_from(self.pos?).ok()?.saturating_add(1))
    }

    fn seek(&mut self, rowid: i64) -> CursorResult<bool> {
        Ok({
            let idx = usize::try_from(rowid.saturating_sub(1)).ok();
            match idx.filter(|&idx| idx < self.rows.len()) {
                Some(idx) => {
                    self.pos = Some(idx);
                    true
                }
                None => {
                    self.pos = None;
                    false
                }
            }
        })
    }

    fn delete(&mut self) -> CursorResult<bool> {
        Ok({
            let Some(pos) = self.pos else {
                return Ok(false);
            };
            if pos >= self.rows.len() {
                return Ok(false);
            }
            self.rows.remove(pos);
            self.pos = None;
            true
        })
    }
}

/// One materialized row of an ephemeral table: `(rowid, values)`.
type EphemeralRow = (i64, Vec<Value>);
/// Rows shared between an ephemeral table and its `OpenDup` siblings.
type SharedRows = Rc<RefCell<Vec<EphemeralRow>>>;

/// An in-memory table materialized by `Opcode::Insert` -- backs
/// `Opcode::OpenEphemeral`'s table-mode cursor (db-core#59), ported
/// from sqlite-rs's `cursor::EphemeralTableState`. Unlike
/// [`InMemoryCursor`]'s test fixture, rows arrive one at a time via
/// [`Cursor::insert`] (`Opcode::Insert`, called after `Opcode::
/// MakeRecord` encodes a row and `vm::row::vm`'s dispatch decodes it
/// straight back -- sqlite-rs's own "decode-once-at-insert" design),
/// each carrying an explicit caller-assigned rowid rather than an
/// implicit position-based one (codegen assigns sequential rowids
/// starting at 1, but nothing here enforces that).
///
/// **Kept sorted by rowid, and positioned by rowid rather than by Vec
/// index** (db-core#96): `DELETE`/`UPDATE` codegen deletes (and, for
/// `UPDATE`, re-inserts) the *current* row mid-scan, exactly like
/// sqlite-rs's own codegen does against a real b-tree cursor -- safe
/// there because a b-tree cursor's traversal is key-based, so a
/// concurrent delete/insert elsewhere in the tree never invalidates it
/// (see `stmt/delete.rs`'s doc comment). An index-based `pos: Option<
/// usize>` would *not* be safe: removing the current element shifts
/// every later index down by one, so `next()` would either skip a row
/// or (worse, since [`Cursor::insert`] appends) revisit an
/// already-updated one. Tracking `current_rowid` instead and searching
/// for "the smallest stored rowid greater than this" on every `next()`
/// reproduces the b-tree cursor's actual invariant with a `Vec`.
pub struct EphemeralTableCursor {
    /// Sorted ascending by rowid (the first element of each tuple);
    /// shared with any `OpenDup` sibling (sqlite-rs
    /// `EphemeralTableState::rows`, #134).
    rows: SharedRows,
    /// The rowid last positioned at, kept even after that row is
    /// deleted (a fence-post `next()`/`prev()` resume from) --
    /// [`Self::at_row`] says whether it still names a live row.
    current_rowid: Option<i64>,
    /// Where `current_rowid` was last seen in `rows` -- a hint for
    /// [`Self::row_index`] that turns the per-`column` binary search
    /// into one bounds-checked compare on the hot scan path (#254).
    /// Validated against the rowid on every use, so an `insert`/
    /// `delete` that shifts positions only costs the fallback search.
    current_index: Option<usize>,
    at_row: bool,
}

impl Default for EphemeralTableCursor {
    fn default() -> Self {
        EphemeralTableCursor {
            rows: Rc::new(RefCell::new(Vec::new())),
            current_rowid: None,
            current_index: None,
            at_row: false,
        }
    }
}

impl EphemeralTableCursor {
    /// Creates an empty ephemeral table with its own (unshared) row store.
    pub fn new() -> Self {
        EphemeralTableCursor::default()
    }

    fn row_index(&self, rowid: i64) -> Option<usize> {
        let rows = self.rows.borrow();
        if let Some(idx) = self.current_index {
            if rows.get(idx).is_some_and(|(r, _)| *r == rowid) {
                return Some(idx);
            }
        }
        rows.binary_search_by_key(&rowid, |(r, _)| *r).ok()
    }

    /// Positions at `found` = `(index into rows, rowid)`, or off-row.
    fn position_at(&mut self, found: Option<(usize, i64)>) -> bool {
        match found {
            Some((idx, rowid)) => {
                self.current_rowid = Some(rowid);
                self.current_index = Some(idx);
                self.at_row = true;
                true
            }
            None => {
                self.at_row = false;
                false
            }
        }
    }
}

impl Cursor for EphemeralTableCursor {
    fn rewind(&mut self) -> CursorResult<bool> {
        Ok({
            let first = self.rows.borrow().first().map(|(r, _)| (0, *r));
            if first.is_none() {
                self.current_rowid = None;
            }
            self.position_at(first)
        })
    }

    fn next(&mut self) -> CursorResult<bool> {
        Ok({
            let after = self.current_rowid.unwrap_or(i64::MIN);
            let found = {
                let rows = self.rows.borrow();
                // The cached index is the common case: the next row is the
                // one right after it. Fall back to the partition search when
                // the hint is stale (a sibling cursor inserted or deleted).
                let pos = match self.current_index {
                    Some(idx) if self.at_row && rows.get(idx).is_some_and(|(r, _)| *r == after) => {
                        idx.saturating_add(1)
                    }
                    _ => rows.partition_point(|(r, _)| *r <= after),
                };
                rows.get(pos).map(|(r, _)| (pos, *r))
            };
            self.position_at(found)
        })
    }

    fn last(&mut self) -> CursorResult<bool> {
        Ok({
            let last = {
                let rows = self.rows.borrow();
                rows.last().map(|(r, _)| (rows.len().saturating_sub(1), *r))
            };
            if last.is_none() {
                self.current_rowid = None;
            }
            self.position_at(last)
        })
    }

    fn prev(&mut self) -> CursorResult<bool> {
        Ok({
            let before = self.current_rowid.unwrap_or(i64::MAX);
            let found = {
                let rows = self.rows.borrow();
                let pos = rows.partition_point(|(r, _)| *r < before);
                pos.checked_sub(1)
                    .and_then(|p| rows.get(p).map(|(r, _)| (p, *r)))
            };
            self.position_at(found)
        })
    }

    fn column(&self, col: usize) -> CursorResult<Option<Value>> {
        let current = || -> Option<Value> {
            let rowid = self.rowid()?;
            // `at_row` says the rowid names a live row; if a sibling `OpenDup`
            // cursor deleted it meanwhile, that is "no current row" too.
            let idx = self.row_index(rowid)?;
            let rows = self.rows.borrow();
            let (_, values) = rows.get(idx)?;
            Some(values.get(col).cloned().unwrap_or(Value::Null))
        };
        Ok(current())
    }

    fn rowid(&self) -> Option<i64> {
        if !self.at_row {
            return None;
        }
        self.current_rowid
    }

    fn seek(&mut self, rowid: i64) -> CursorResult<bool> {
        Ok({
            let hit = self.row_index(rowid).map(|idx| (idx, rowid));
            self.position_at(hit)
        })
    }

    fn insert(&mut self, rowid: i64, values: Vec<Value>) -> CursorResult<bool> {
        Ok({
            let mut rows = self.rows.borrow_mut();
            let pos = rows.partition_point(|(r, _)| *r < rowid);
            if let Some(existing) = rows.get_mut(pos).filter(|(r, _)| *r == rowid) {
                existing.1 = values;
            } else {
                if rows.len() >= MAX_EPHEMERAL_ROWS {
                    return Err(CursorError(format!(
                        "temporary table exceeded the maximum row count ({MAX_EPHEMERAL_ROWS})"
                    )));
                }
                rows.insert(pos, (rowid, values));
            }
            true
        })
    }

    fn delete(&mut self) -> CursorResult<bool> {
        Ok({
            if !self.at_row {
                return Ok(false);
            }
            let Some(idx) = self.current_rowid.and_then(|rowid| self.row_index(rowid)) else {
                return Ok(false);
            };
            self.rows.borrow_mut().remove(idx);
            self.at_row = false;
            true
        })
    }

    fn next_rowid(&self) -> CursorResult<i64> {
        Ok({
            self.rows
                .borrow()
                .last()
                .map_or(0, |(rowid, _)| *rowid)
                .saturating_add(1)
        })
    }

    fn idx_insert(&mut self, key: Vec<Value>) -> CursorResult<bool> {
        Ok({
            self.rows.borrow_mut().push((0, key));
            true
        })
    }

    fn idx_delete(&mut self, key: &[Value]) -> CursorResult<bool> {
        Ok({
            let mut rows = self.rows.borrow_mut();
            let Some(pos) = rows.iter().position(|(_, values)| values == key) else {
                return Ok(false);
            };
            rows.remove(pos);
            true
        })
    }

    fn dup(&self) -> Option<Box<dyn Cursor>> {
        Some(Box::new(EphemeralTableCursor {
            rows: Rc::clone(&self.rows),
            current_rowid: None,
            current_index: None,
            at_row: false,
        }))
    }

    fn sequence_base(&self) -> i64 {
        1
    }
}

/// Row-count ceiling on an in-memory ephemeral table/index (sqlite-rs
/// #269): neither spills to disk, so an unbounded subquery could otherwise
/// grow memory without limit.
pub const MAX_EPHEMERAL_ROWS: usize = 1_000_000;

/// Folds `values` under `collations` the way sqlite-rs does before
/// encoding an ephemeral-index or auto-index key, so keys that compare
/// equal encode to the same bytes (#134): NOCASE/RTRIM text is folded,
/// and a REAL equal to an integer becomes that INTEGER (#1101).
pub fn normalize_key_values(values: &[Value], collations: &[Collation]) -> Vec<Value> {
    values
        .iter()
        .zip(
            collations
                .iter()
                .chain(std::iter::repeat(&Collation::Binary)),
        )
        .map(|(v, collation)| match (v, collation) {
            (Value::Text(s), Collation::NoCase) => {
                Value::Text(Rc::from(s.to_ascii_lowercase().as_str()))
            }
            (Value::Text(s), Collation::RTrim) => Value::Text(Rc::from(s.trim_end_matches(' '))),
            (Value::Real(r), _) => real_as_int(*r).map_or_else(|| v.clone(), Value::Integer),
            _ => v.clone(),
        })
        .collect()
}

/// The integer a REAL compares equal to, if any: the same window
/// `compare_int_real` accepts, so `2^53 + 1` never matches `2^53`.
fn real_as_int(r: f64) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0)
        .contains(&r)
        .then_some(r as i64)
        .filter(|i| *i as f64 == r)
}

fn encode_key(values: &[Value], collations: &[Collation]) -> Vec<u8> {
    encode_record(
        &normalize_key_values(values, collations),
        TextEncoding::Utf8,
    )
}

/// The key `EphemeralIndexCursor` last touched: either the untouched
/// `i64` from the #527 single-numeric-column fast path, or the encoded,
/// collation-normalized record `encode_key` produces for every other
/// key shape.
#[derive(Clone, PartialEq, Eq, Hash)]
enum EphKey {
    Int(i64),
    Encoded(Vec<u8>),
}

/// #527: `IN (SELECT int_col ...)`/`DISTINCT int_col` -- the common case
/// -- probes a single `INTEGER`-affinity column. `normalize_key_values`
/// only ever rewrites `Value::Text` (under NOCASE/RTRIM); an integer key
/// is untouched by any collation, so this fast path applies regardless
/// of what `collations` says. It skips `normalize_key_values`/
/// `encode_record` entirely (no clone, no heap allocation, no
/// varint/serial-type encoding) and goes straight into an `i64`-keyed
/// map. Any other shape (multi-column or non-integer) falls back to the
/// encoded path.
fn fast_int_key(key: &[Value]) -> Option<i64> {
    match key {
        [Value::Integer(i)] => Some(*i),
        [Value::Real(r)] => real_as_int(*r),
        _ => None,
    }
}

/// #527: bit width of `EphemeralIndexCursor`'s bloom pre-filter -- 65536
/// bits (8 KiB), the same order of magnitude as sqlite3's own per-cursor
/// bloom filter (~10 KB, `sqlite3BloomFilterInit`). Sized for the common
/// case (a low-selectivity `IN (SELECT ...)`/semi-join probe against a
/// materialized subquery result of up to a few hundred thousand rows);
/// past that the false-positive rate rises and the filter degrades
/// toward "always maybe", but `found()` always falls through to the
/// exact `HashMap` check on a "maybe" answer, so this never affects
/// correctness -- only how much of the O(1) hash lookup a miss avoids.
const BLOOM_BITS: usize = 1 << 16;
const BLOOM_WORDS: usize = BLOOM_BITS / 64;

/// Finalizer from MurmurHash3/splitmix64 -- a small, fast, well-mixed
/// avalanche so both halves of the 64-bit hash (used as two independent
/// bit positions below, Kirsch-Mitzenmacher style) are well distributed.
fn bloom_mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 33)).wrapping_mul(0xff51afd7ed558ccd);
    z = (z ^ (z >> 33)).wrapping_mul(0xc4ceb9fe1a85ec53);
    z ^ (z >> 33)
}

fn bloom_hash_int(key: i64) -> u64 {
    bloom_mix(key.cast_unsigned())
}

fn bloom_hash_bytes(bytes: &[u8]) -> u64 {
    // FNV-1a: fast, allocation-free, good enough avalanche for a bloom
    // filter's two derived bit positions (unlike SipHash, not DoS-hardened,
    // but this key space is server-controlled query data, not attacker input).
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    bloom_mix(h)
}

// `BLOOM_BITS`/64 are powers of two, so masking (never panics, unlike
// `%`/`/`) extracts both the bit index within `BLOOM_BITS` and the
// word/within-word split.
const BLOOM_BIT_MASK: u64 = (BLOOM_BITS as u64) - 1;
const WORD_BIT_MASK: usize = 63;
const WORD_SHIFT: u32 = 6; // 2^6 == 64

fn bloom_bit_positions(hash: u64) -> [usize; 2] {
    let h1 = hash & BLOOM_BIT_MASK;
    let h2 = (hash >> 32) & BLOOM_BIT_MASK;
    [
        usize::try_from(h1).unwrap_or(0),
        usize::try_from(h2).unwrap_or(0),
    ]
}

fn bloom_set(bits: &mut [u64; BLOOM_WORDS], hash: u64) {
    for bit in bloom_bit_positions(hash) {
        if let Some(word) = bits.get_mut(bit >> WORD_SHIFT) {
            *word |= 1 << (bit & WORD_BIT_MASK);
        }
    }
}

fn bloom_maybe_present(bits: &[u64; BLOOM_WORDS], hash: u64) -> bool {
    bloom_bit_positions(hash).into_iter().all(|bit| {
        bits.get(bit >> WORD_SHIFT)
            .is_some_and(|w| w & (1 << (bit & WORD_BIT_MASK)) != 0)
    })
}

/// sqlite-rs's `CursorSlot::Ephemeral` (`OpenEphemeral p5 = 0`, #134): the
/// in-memory index behind DISTINCT and `IN (SELECT …)` — entries keyed by
/// the encoded, collation-normalized key record, each holding the stored
/// values (key columns plus any trailing payload columns `IdxInsert`'s
/// `p5` asked for). `Found`/`IdxInsert` remember the key they touched so
/// a following `Delete` or `Column` acts on it. `int_entries` is the
/// #527 fast path for [`fast_int_key`]; every probe/insert/delete tries
/// it first and falls back to `entries` otherwise. `bloom` is a
/// mirror of sqlite3's own `Filter`/`FilterAdd` bloom pre-filter (its
/// `EXPLAIN` for this query shape emits exactly that pair ahead of its
/// `NotFound` probe): `ephemeral_idx_insert` sets two bits per key,
/// `found` checks them before the exact lookup and returns "absent"
/// immediately on a miss, skipping the `HashMap` entirely for
/// definitely-absent keys. `idx_delete`/`delete` never clear bits (a
/// standard bloom-filter limitation): a deleted key's bits can make a
/// later different key look "maybe present" when it isn't, but `found`
/// always falls through to the exact check on "maybe", so this can only
/// cost an avoidable lookup, never a wrong answer.
///
/// #525/#527: `Found`/`NotFound` (membership) is the only access pattern
/// codegen ever compiles against this cursor kind — no `IN (SELECT ...)`
/// or `DISTINCT` shape emits `IdxLE`/`IdxCompareGT` against an
/// `OpenEphemeral` slot (those always target a real b-tree/in-memory
/// index cursor opened via `OpenRead`, a separate cursor number). A
/// `HashMap` gives O(1) average membership instead of a `BTreeMap`'s
/// O(log n) descent, at the cost of the byte-ordering guarantee an
/// ordered-bound seek (`IdxLE`) would need — which this cursor kind
/// never receives, so [`Cursor::idx_compare`]'s default (`None`, "not an
/// index cursor for ordered seeks") is left un-overridden rather than
/// silently comparing in an arbitrary hash order.
pub struct EphemeralIndexCursor {
    entries: HashMap<Vec<u8>, Vec<Value>>,
    int_entries: HashMap<i64, Vec<Value>>,
    last_key: Option<EphKey>,
    /// #527: set by `ephemeral_idx_insert`, consulted by `found` before
    /// the exact `HashMap` lookup -- a "definitely absent" answer skips
    /// it entirely (see [`BLOOM_BITS`]'s doc for the correctness
    /// argument). Boxed so an empty/never-probed cursor (most `Column`-
    /// only or single-lookup use sites) doesn't pay the 8 KiB inline.
    bloom: Box<[u64; BLOOM_WORDS]>,
}

impl Default for EphemeralIndexCursor {
    fn default() -> Self {
        EphemeralIndexCursor {
            entries: HashMap::new(),
            int_entries: HashMap::new(),
            last_key: None,
            bloom: Box::new([0u64; BLOOM_WORDS]),
        }
    }
}

impl EphemeralIndexCursor {
    /// Creates an empty ephemeral index.
    pub fn new() -> Self {
        EphemeralIndexCursor::default()
    }

    fn len(&self) -> usize {
        self.entries.len().saturating_add(self.int_entries.len())
    }
}

impl Cursor for EphemeralIndexCursor {
    // Never scanned: sqlite-rs drives this kind only through
    // Found/IdxInsert/IdxDelete/Delete/Column/Sequence.
    fn rewind(&mut self) -> CursorResult<bool> {
        Ok(false)
    }

    fn next(&mut self) -> CursorResult<bool> {
        Ok(false)
    }

    fn column(&self, col: usize) -> CursorResult<Option<Value>> {
        let current = || -> Option<Value> {
            let values = match self.last_key.as_ref()? {
                EphKey::Int(i) => self.int_entries.get(i)?,
                EphKey::Encoded(k) => self.entries.get(k)?,
            };
            Some(values.get(col).cloned().unwrap_or(Value::Null))
        };
        Ok(current())
    }

    fn rowid(&self) -> Option<i64> {
        Some(0)
    }

    fn found(&mut self, key: &[Value], collations: &[Collation]) -> Option<bool> {
        if let Some(i) = fast_int_key(key) {
            let present = self.int_entries.contains_key(&i);
            self.last_key = Some(EphKey::Int(i));
            return Some(present);
        }
        let encoded = encode_key(key, collations);
        let present = self.entries.contains_key(&encoded);
        self.last_key = Some(EphKey::Encoded(encoded));
        Some(present)
    }

    fn ephemeral_idx_insert(
        &mut self,
        key: &[Value],
        collations: &[Collation],
        stored: Vec<Value>,
    ) -> Option<bool> {
        if let Some(i) = fast_int_key(key) {
            if !self.int_entries.contains_key(&i) && self.len() >= MAX_EPHEMERAL_ROWS {
                return Some(false);
            }
            self.int_entries.insert(i, stored);
            self.last_key = Some(EphKey::Int(i));
            return Some(true);
        }
        let encoded = encode_key(key, collations);
        if !self.entries.contains_key(&encoded) && self.len() >= MAX_EPHEMERAL_ROWS {
            return Some(false);
        }
        self.entries.insert(encoded.clone(), stored);
        self.last_key = Some(EphKey::Encoded(encoded));
        Some(true)
    }

    fn filter_add(&mut self, key: &[Value], collations: &[Collation]) {
        let hash = match fast_int_key(key) {
            Some(i) => bloom_hash_int(i),
            None => bloom_hash_bytes(&encode_key(key, collations)),
        };
        bloom_set(&mut self.bloom, hash);
    }

    fn filter_maybe_present(&self, key: &[Value], collations: &[Collation]) -> bool {
        let hash = match fast_int_key(key) {
            Some(i) => bloom_hash_int(i),
            None => bloom_hash_bytes(&encode_key(key, collations)),
        };
        bloom_maybe_present(&self.bloom, hash)
    }

    fn idx_delete(&mut self, key: &[Value]) -> CursorResult<bool> {
        Ok({
            if let Some(i) = fast_int_key(key) {
                self.int_entries.remove(&i);
                if self.last_key.as_ref() == Some(&EphKey::Int(i)) {
                    self.last_key = None;
                }
                return Ok(true);
            }
            let encoded = encode_key(key, &[]);
            self.entries.remove(&encoded);
            if self.last_key.as_ref() == Some(&EphKey::Encoded(encoded)) {
                self.last_key = None;
            }
            true
        })
    }

    fn delete(&mut self) -> CursorResult<bool> {
        Ok({
            match self.last_key.take() {
                Some(EphKey::Int(i)) => {
                    self.int_entries.remove(&i);
                }
                Some(EphKey::Encoded(k)) => {
                    self.entries.remove(&k);
                }
                None => {}
            }
            true
        })
    }

    // #525/#527: no `idx_compare` override — see the struct doc. `IdxLE`
    // against this cursor kind now hits [`Cursor::idx_compare`]'s default
    // (`None`), which the VM surfaces as a clear "not an index cursor"
    // error instead of silently comparing in the `HashMap`'s arbitrary
    // iteration order, should a future codegen change ever route one here.
}

/// `ORDER BY` buffering and sort, backing `Opcode::SorterOpen`/
/// `Insert`/`Sort`/`Next`/`Data` (db-core#69, extended to multi-key and
/// an optional top-K bound by db-core#87).
///
/// Rows buffer as raw record bytes (`SorterData` hands them back
/// unchanged) paired with their already-decoded sort-key values (so
/// `SorterSort`'s comparisons never re-decode); each key column is
/// decoded once at `sorter_insert` time via [`decode_column_with`], not the
/// whole row, matching sqlite-rs's "decode only what comparisons need"
/// design (its own `#507`/`#631`).
///
/// `bound`, when set (`Opcode::SorterOpen`'s `P5`/`P2`), caps the
/// buffer at that many rows: once over it, the buffer is re-sorted and
/// truncated to the bound, keeping only the best-so-far rows. This is
/// a correctness-equivalent, simpler stand-in for sqlite-rs's
/// heap-ordered O(log bound) eviction (`sorter.rs`'s `SorterState`) --
/// still never buffers (past the next truncation) more than a small
/// multiple of `bound` rows, just without that file's tighter
/// per-insert bound.
pub struct SorterCursor {
    keys: Vec<SortKeyColumn>,
    buffer: Vec<(Rc<[u8]>, RowKeys)>,
    sorted: bool,
    pos: Option<usize>,
    bound: Option<usize>,
    /// Scratch for parsing each inserted record's header.
    header: Vec<(u64, usize)>,
}

/// A buffered row's decoded sort-key values. The usual single key sits
/// inline: a `Vec` per row was an allocation and a free for each row
/// sorted (#1126).
enum RowKeys {
    One(Value),
    Many(Box<[Value]>),
}

impl RowKeys {
    fn values(&self) -> &[Value] {
        match self {
            RowKeys::One(value) => std::slice::from_ref(value),
            RowKeys::Many(values) => values,
        }
    }
}

impl SorterCursor {
    /// Creates an empty sorter ordering by `keys`, retaining at most
    /// `bound` rows when a `LIMIT` bound is known.
    pub fn new(keys: Vec<SortKeyColumn>, bound: Option<usize>) -> Self {
        SorterCursor {
            keys,
            buffer: Vec::new(),
            sorted: false,
            pos: None,
            bound,
            header: Vec::new(),
        }
    }

    /// The sort-key columns of `blob`; `None` if the blob is not a
    /// decodable record. A key column past the record's width decodes as
    /// NULL (SQLite), so `None` is real corruption, not a short row
    /// (db-core#232).
    fn decode_keys(&mut self, blob: &[u8]) -> Option<RowKeys> {
        // Parse the record header once for all key columns (#258 pattern).
        parse_header_into(blob, &mut self.header).ok()?;
        let header = &self.header;
        let decode =
            |k: &SortKeyColumn| decode_column_with(blob, header, k.index, TextEncoding::Utf8).ok();
        if let [key] = self.keys.as_slice() {
            return decode(key).map(RowKeys::One);
        }
        self.keys
            .iter()
            .map(decode)
            .collect::<Option<Vec<_>>>()
            .map(|values| RowKeys::Many(values.into_boxed_slice()))
    }
}

/// The sort order two already-decoded key values fall in, per `key`'s
/// direction/collation/NULLS placement.
fn compare_key(a: &Value, b: &Value, key: &SortKeyColumn) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => {
            if key.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Value::Null) => {
            if key.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        _ => {
            let ord = super::compare::compare(a, b, key.collation);
            if key.descending {
                ord.reverse()
            } else {
                ord
            }
        }
    }
}

/// Multi-key comparison: the first non-equal key column decides the
/// order, matching `ORDER BY col1, col2, ...`'s left-to-right tie-break.
pub(super) fn compare_keys(a: &[Value], b: &[Value], keys: &[SortKeyColumn]) -> std::cmp::Ordering {
    for ((va, vb), key) in a.iter().zip(b).zip(keys) {
        let ord = compare_key(va, vb, key);
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

impl Cursor for SorterCursor {
    /// Sorts the buffer (if not already sorted since the last insert)
    /// and positions at the first row -- `SorterSort`/`Sort`'s dispatch
    /// target.
    fn rewind(&mut self) -> CursorResult<bool> {
        Ok({
            if !self.sorted {
                let keys = &self.keys;
                self.buffer
                    .sort_by(|(_, a), (_, b)| compare_keys(a.values(), b.values(), keys));
                self.sorted = true;
            }
            self.pos = if self.buffer.is_empty() {
                None
            } else {
                Some(0)
            };
            self.pos.is_some()
        })
    }

    fn next(&mut self) -> CursorResult<bool> {
        Ok({
            let next = self.pos.map_or(0, |p| p.saturating_add(1));
            if next < self.buffer.len() {
                self.pos = Some(next);
                true
            } else {
                self.pos = None;
                false
            }
        })
    }

    fn column(&self, col: usize) -> CursorResult<Option<Value>> {
        let current = || -> Option<Value> {
            let (blob, _) = self.buffer.get(self.pos?)?;
            // `decode_column` walks the header once and decodes only `col`'s
            // body, rather than `decode_record`'s full-row decode (db-core#485)
            // -- a wide sorted projection would otherwise re-decode every
            // column's body on each of its `Column` opcodes.
            Some(decode_column(blob, col, TextEncoding::Utf8).unwrap_or(Value::Null))
        };
        Ok(current())
    }

    fn rowid(&self) -> Option<i64> {
        Some(0) // sorters have no rowid concept; sqlite-rs never calls Rowid on one either
    }

    /// Removes the current row: the priority queue of a recursive CTE
    /// with an ORDER BY takes its first row out this way (#1077).
    fn delete(&mut self) -> CursorResult<bool> {
        Ok(match self.pos.take() {
            Some(pos) if pos < self.buffer.len() => {
                self.buffer.remove(pos);
                true
            }
            _ => false,
        })
    }

    fn sorter_insert(&mut self, blob: Rc<[u8]>) -> bool {
        // Rejecting an undecodable blob here -- the one sorter entry point
        // with an error channel (the VM turns `false` into an error) -- is
        // what lets `column()` below treat decode as infallible.
        let Some(key_values) = self.decode_keys(&blob) else {
            return false;
        };
        self.buffer.push((blob, key_values));
        self.sorted = false;
        if let Some(bound) = self.bound {
            if self.buffer.len() > bound {
                let keys = &self.keys;
                self.buffer
                    .sort_by(|(_, a), (_, b)| compare_keys(a.values(), b.values(), keys));
                self.buffer.truncate(bound);
                self.sorted = true;
            }
        }
        true
    }

    fn current_blob(&self) -> Option<Value> {
        let pos = self.pos?;
        self.buffer
            .get(pos)
            .map(|(blob, _)| Value::Blob(blob.clone()))
    }
}

/// One `GROUP BY` group's accumulated state: the row retained to
/// answer plain (non-aggregate) column references, that row's already
/// -decoded key values (kept only to order the groups at
/// `HashAggRewind`), and one accumulator per `HashAggStep` slot.
struct GroupSlot {
    /// The `MakeRecord`-encoded *first* row seen for this group,
    /// handed back verbatim by `HashAggData`. First rather than last
    /// on purpose, matching SQLite's "arbitrary row" semantics for a
    /// plain column and the sort strategy's stable-sort tie-break.
    row: Rc<[u8]>,
    /// This group's key values, in key order.
    key_values: Vec<Value>,
    /// One accumulator per `HashAggStep` slot; `None` for a slot this
    /// group never stepped.
    accumulators: Vec<Option<AggState>>,
}

/// `GROUP BY` aggregation, backing `Opcode::HashAggOpen`/`Find`/`Step`/
/// `Rewind`/`Data`/`Next` (db-core#86). The O(n) alternative to
/// [`SorterCursor`]'s sort-then-group strategy -- see this module's own
/// scope note.
///
/// Group lookup hashes the key (`index`, db-core#486) and confirms the
/// hit with [`super::compare::compare`]'s collation-aware equality, so
/// the hash only has to be *consistent* with `compare` (`1` and `1.0`,
/// `'a'` and `'A'` under NOCASE, `'a '` and `'a'` under RTRIM hash
/// alike -- see [`hash_key_value`]) while equality itself is unchanged.
/// `HashAggRewind` still only sorts the `K` distinct groups, not all
/// `n` rows.
pub struct HashAggCursor {
    keys: Vec<GroupKeyColumn>,
    groups: Vec<GroupSlot>,
    /// Key hash -> positions in `groups` sharing that hash (a bucket
    /// is almost always one entry; collisions are resolved by
    /// `keys_equal`).
    index: HashMap<u64, Vec<usize>>,
    /// Group positions in output order, filled in by `rewind` (freezing
    /// the group set -- no further `hash_agg_find` after this).
    order: Vec<usize>,
    pos: Option<usize>,
    frozen: bool,
    /// The group `hash_agg_find` most recently located, which
    /// `hash_agg_step` folds into. `None` before the first find.
    current_group: Option<usize>,
}

impl HashAggCursor {
    /// Creates an empty hash aggregator grouping by `keys`.
    pub fn new(keys: Vec<GroupKeyColumn>) -> Self {
        HashAggCursor {
            keys,
            groups: Vec::new(),
            index: HashMap::new(),
            order: Vec::new(),
            pos: None,
            frozen: false,
            current_group: None,
        }
    }

    fn keys_equal(&self, a: &[Value], b: &[Value]) -> bool {
        self.keys.iter().enumerate().all(|(i, key)| {
            matches!(
                (a.get(i), b.get(i)),
                (Some(av), Some(bv)) if super::compare::compare(av, bv, key.collation) == std::cmp::Ordering::Equal
            )
        })
    }

    fn key_hash(&self, key_values: &[Value]) -> u64 {
        use std::hash::Hasher;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (key, value) in self.keys.iter().zip(key_values) {
            hash_key_value(&mut h, value, key.collation);
        }
        h.finish()
    }

    fn find_group(&self, hash: u64, key_values: &[Value]) -> Option<usize> {
        self.index.get(&hash)?.iter().copied().find(|&i| {
            self.groups
                .get(i)
                .is_some_and(|g| self.keys_equal(&g.key_values, key_values))
        })
    }
}

/// Feeds `value` to `h` such that two values `compare` reports `Equal`
/// under `collation` hash identically: NULL and the type classes get a
/// tag; a REAL that `compare_int_real` would equate with an INTEGER
/// hashes as that integer; NaNs (all mutually equal) hash as one
/// canonical NaN; NOCASE text hashes ASCII-lowercased and RTRIM text
/// hashes with trailing spaces stripped, matching `compare_text`.
fn hash_key_value<H: std::hash::Hasher>(h: &mut H, value: &Value, collation: Collation) {
    match value {
        Value::Null => h.write_u8(0),
        Value::Integer(i) => {
            h.write_u8(1);
            h.write_i64(*i);
        }
        Value::Real(r) => {
            let as_int = real_as_int(*r);
            match as_int {
                Some(i) => {
                    h.write_u8(1);
                    h.write_i64(i);
                }
                None => {
                    h.write_u8(2);
                    h.write_u64(if r.is_nan() {
                        f64::NAN.to_bits()
                    } else {
                        r.to_bits()
                    });
                }
            }
        }
        Value::Text(s) => {
            h.write_u8(3);
            match collation {
                Collation::Binary => h.write(s.as_bytes()),
                Collation::NoCase => {
                    for b in s.bytes() {
                        h.write_u8(b.to_ascii_lowercase());
                    }
                }
                Collation::RTrim => h.write(s.trim_end_matches(' ').as_bytes()),
            }
        }
        Value::Blob(b) => {
            h.write_u8(4);
            h.write(b);
        }
    }
}

impl Cursor for HashAggCursor {
    /// Freezes the group set, orders groups by key (ascending, per
    /// column, matching the sort strategy's group-boundary order), and
    /// positions at the first -- `HashAggRewind`'s dispatch target.
    fn rewind(&mut self) -> CursorResult<bool> {
        Ok({
            if !self.frozen {
                let keys = &self.keys;
                let mut order: Vec<(usize, &GroupSlot)> = self.groups.iter().enumerate().collect();
                order.sort_by(|(_, ga), (_, gb)| {
                    for ((va, vb), key) in ga.key_values.iter().zip(&gb.key_values).zip(keys) {
                        let ord = super::compare::compare(va, vb, key.collation);
                        if ord != std::cmp::Ordering::Equal {
                            return ord;
                        }
                    }
                    std::cmp::Ordering::Equal
                });
                self.order = order.into_iter().map(|(idx, _)| idx).collect();
                self.frozen = true;
            }
            self.pos = if self.order.is_empty() { None } else { Some(0) };
            self.pos.is_some()
        })
    }

    fn next(&mut self) -> CursorResult<bool> {
        Ok({
            let next = self.pos.map_or(0, |p| p.saturating_add(1));
            if next < self.order.len() {
                self.pos = Some(next);
                true
            } else {
                self.pos = None;
                false
            }
        })
    }

    fn column(&self, col: usize) -> CursorResult<Option<Value>> {
        let current = || -> Option<Value> {
            let group = self.groups.get(*self.order.get(self.pos?)?)?;
            // `hash_agg_find` decoded this row's blob, so `.ok()` is
            // unreachable; a `col` past the row's width is NULL.
            Some(
                decode_record(&group.row, TextEncoding::Utf8)
                    .ok()
                    .and_then(|values| values.get(col).cloned())
                    .unwrap_or(Value::Null),
            )
        };
        Ok(current())
    }

    fn rowid(&self) -> Option<i64> {
        Some(0) // groups have no rowid concept, same as SorterCursor
    }

    fn current_blob(&self) -> Option<Value> {
        let pos = self.pos?;
        let i = *self.order.get(pos)?;
        self.groups.get(i).map(|g| Value::Blob(g.row.clone()))
    }

    fn hash_agg_find(&mut self, blob: Rc<[u8]>) -> bool {
        // Same discipline as `SorterCursor::sorter_insert`: an undecodable
        // blob is rejected here (the VM turns `false` into an error) rather
        // than silently keyed as NULL, which would merge distinct groups.
        // Parse the record header once for all key columns (#258 pattern).
        let Ok(header) = parse_header(&blob) else {
            return false;
        };
        let Some(key_values) = self
            .keys
            .iter()
            .map(|k| {
                let mut value =
                    decode_column_with(&blob, &header, k.index, TextEncoding::Utf8).ok()?;
                super::affinity::apply_affinity(
                    &mut value,
                    super::affinity::Affinity::from_p4_byte(k.affinity),
                );
                Some(value)
            })
            .collect::<Option<Vec<Value>>>()
        else {
            return false;
        };
        let hash = self.key_hash(&key_values);
        let idx = match self.find_group(hash, &key_values) {
            Some(idx) => idx,
            None => {
                let idx = self.groups.len();
                self.groups.push(GroupSlot {
                    row: blob,
                    key_values,
                    accumulators: Vec::new(),
                });
                self.index.entry(hash).or_default().push(idx);
                idx
            }
        };
        self.current_group = Some(idx);
        true
    }

    fn hash_agg_step(
        &mut self,
        slot: usize,
        name: &str,
        args: &[Value],
        collation: Collation,
    ) -> Result<bool, AggregateError> {
        let Some(idx) = self.current_group else {
            return Ok(false);
        };
        let Some(group) = self.groups.get_mut(idx) else {
            return Ok(false);
        };
        if group.accumulators.len() <= slot {
            group.accumulators.resize(slot.saturating_add(1), None);
        }
        let Some(acc) = group.accumulators.get_mut(slot) else {
            return Ok(false);
        };
        let updated = super::aggregate::step(name, acc.take(), args, collation)?;
        *acc = Some(updated);
        Ok(true)
    }

    fn hash_agg_group_accumulators(&self) -> Option<&[Option<AggState>]> {
        // Before `rewind` freezes the group set, "current" means the
        // group `hash_agg_find` most recently located (the build
        // phase); after, it follows `pos`/`order` like `column`/
        // `current_blob` do (the output phase) -- `HashAggStep` and
        // `HashAggData` never interleave per sqlite-rs's own opcode
        // shape, so this never needs to serve both at once.
        let idx = if self.frozen {
            *self.order.get(self.pos?)?
        } else {
            self.current_group?
        };
        self.groups.get(idx).map(|g| g.accumulators.as_slice())
    }
}

/// A one-row cursor over an already-`MakeRecord`-encoded blob
/// (`Opcode::OpenPseudo`, db-core#125) -- sqlite-rs's `PseudoCursor`,
/// used to run a subquery's/join's inner side's result row back through
/// ordinary `Column` reads without a real table backing it.
///
/// **Simplification**: sqlite-rs's pseudo-cursor re-reads its content
/// register live on every `Column`, so it reflects whatever that
/// register holds *at read time* (the register is typically
/// overwritten once per outer-loop iteration by a preceding
/// `MakeRecord`). This type instead decodes the blob once, at
/// `OpenPseudo` time, and serves that same row for as long as the
/// cursor stays open -- correct for `OpenPseudo`'s common one-shot use
/// (open, read once, done) but not for a pseudo-cursor a codegen
/// re-populates across loop iterations without re-opening it. A real
/// live-register pseudo-cursor needs `Vm` access `Cursor` doesn't have;
/// revisit if a corpus test needs it.
#[derive(Default)]
pub struct PseudoCursor {
    values: Vec<Value>,
}

impl PseudoCursor {
    /// Builds a pseudo-cursor over `blob`'s already-`MakeRecord`-encoded
    /// row, decoded once up front (see this type's own doc). An
    /// undecodable blob is an error, not an empty row (db-core#232); the
    /// VM's `OpenPseudo` placeholder (no record yet) is `Self::default()`.
    pub fn new(blob: &[u8]) -> Result<Self, RecordError> {
        let values = decode_record(blob, TextEncoding::Utf8)?;
        Ok(PseudoCursor { values })
    }
}

impl Cursor for PseudoCursor {
    fn rewind(&mut self) -> CursorResult<bool> {
        Ok(true)
    }

    fn next(&mut self) -> CursorResult<bool> {
        Ok(false)
    }

    fn column(&self, col: usize) -> CursorResult<Option<Value>> {
        Ok(Some(self.values.get(col).cloned().unwrap_or(Value::Null)))
    }

    fn rowid(&self) -> Option<i64> {
        Some(0)
    }
}

/// A transient, in-memory join index (`Opcode::AutoIndexInsert`/`Seek`/
/// `Rowid`/`Next`, db-core#127) -- sqlite-rs's `AutoIndexState`, built
/// by a join plan over one side's rows when no real index serves the
/// join condition, and thrown away once the join finishes. Entries are
/// kept sorted by key so duplicate keys land contiguously
/// (`auto_index_next`'s "next entry sharing this key" walk).
#[derive(Default)]
pub struct AutoIndexCursor {
    /// Encoded, collation-normalized key -> rowids in insertion order
    /// (sqlite-rs `AutoIndexState::entries`, #134).
    entries: HashMap<Vec<u8>, Vec<i64>>,
    /// `(key, position within that key's rowid list)` after a hit.
    current: Option<(Vec<u8>, usize)>,
}

impl AutoIndexCursor {
    /// Creates an empty automatic index.
    pub fn new() -> Self {
        AutoIndexCursor::default()
    }
}

impl Cursor for AutoIndexCursor {
    // An automatic index is only ever driven by `auto_index_*` (never
    // `Rewind`/`Next`, per its own opcodes' doc), so these have no real
    // work to do.
    fn rewind(&mut self) -> CursorResult<bool> {
        Ok(false)
    }

    fn next(&mut self) -> CursorResult<bool> {
        Ok(false)
    }

    fn column(&self, _col: usize) -> CursorResult<Option<Value>> {
        Ok(Some(Value::Null))
    }

    fn rowid(&self) -> Option<i64> {
        let (key, pos) = self.current.as_ref()?;
        self.entries.get(key)?.get(*pos).copied()
    }

    fn auto_index_insert(&mut self, key: Vec<Value>, collations: &[Collation], rowid: i64) -> bool {
        self.entries
            .entry(encode_key(&key, collations))
            .or_default()
            .push(rowid);
        true
    }

    fn auto_index_seek(&mut self, key: &[Value], collations: &[Collation]) -> bool {
        let encoded = encode_key(key, collations);
        let has_match = self
            .entries
            .get(&encoded)
            .is_some_and(|rowids| !rowids.is_empty());
        self.current = has_match.then_some((encoded, 0));
        has_match
    }

    fn auto_index_next(&mut self) -> bool {
        let Some((key, pos)) = self.current.take() else {
            return false;
        };
        let len = self.entries.get(&key).map_or(0, Vec::len);
        let next_pos = pos.saturating_add(1);
        if next_pos < len {
            self.current = Some((key, next_pos));
            true
        } else {
            false
        }
    }
}

/// A storage-agnostic index-mode cursor (db-core#126) -- entries are
/// key columns plus a trailing rowid, kept sorted by key per `key_cols`
/// (reusing [`SortKeyColumn`]'s direction/collation/NULLS shape, the
/// same descriptor [`SorterCursor`] already keys on). The real adapter
/// over a b-tree index lives in the consumer (ADR 0008); this is purely
/// this crate's own test fixture, proven sufficient by
/// `cursor_conformance`'s index-contract checks.
pub struct InMemoryIndexCursor {
    key_cols: Vec<SortKeyColumn>,
    /// Sorted ascending per `key_cols`.
    entries: Vec<(Vec<Value>, i64)>,
    pos: Option<usize>,
}

impl InMemoryIndexCursor {
    /// Creates an empty index keyed by `key_cols`.
    pub fn new(key_cols: Vec<SortKeyColumn>) -> Self {
        InMemoryIndexCursor {
            key_cols,
            entries: Vec::new(),
            pos: None,
        }
    }

    /// The index key of `values`; `None` if the row is narrower than the
    /// index's columns -- indexing NULL for a missing column would corrupt
    /// seeks, so the insert is refused instead (db-core#232).
    fn key_of(&self, values: &[Value]) -> Option<Vec<Value>> {
        self.key_cols
            .iter()
            .map(|k| values.get(k.index).cloned())
            .collect()
    }
}

impl Cursor for InMemoryIndexCursor {
    fn rewind(&mut self) -> CursorResult<bool> {
        Ok({
            self.pos = if self.entries.is_empty() {
                None
            } else {
                Some(0)
            };
            self.pos.is_some()
        })
    }

    fn next(&mut self) -> CursorResult<bool> {
        Ok({
            let next = self.pos.map_or(0, |p| p.saturating_add(1));
            if next < self.entries.len() {
                self.pos = Some(next);
                true
            } else {
                self.pos = None;
                false
            }
        })
    }

    fn last(&mut self) -> CursorResult<bool> {
        Ok({
            self.pos = self.entries.len().checked_sub(1);
            self.pos.is_some()
        })
    }

    fn prev(&mut self) -> CursorResult<bool> {
        Ok({
            // `checked_sub` folds the "already at the first entry" case into
            // the "not positioned" one: both leave the cursor off the table.
            self.pos = self.pos.and_then(|p| p.checked_sub(1));
            self.pos.is_some()
        })
    }

    fn column(&self, col: usize) -> CursorResult<Option<Value>> {
        let current = || -> Option<Value> {
            let (key, _) = self.entries.get(self.pos?)?;
            Some(key.get(col).cloned().unwrap_or(Value::Null))
        };
        Ok(current())
    }

    fn rowid(&self) -> Option<i64> {
        let (_, rowid) = self.entries.get(self.pos?)?;
        Some(*rowid)
    }

    /// Inserts `values` (the row's indexed columns; extra columns
    /// beyond `key_cols`'s width are ignored) under `rowid`, keeping
    /// `entries` sorted -- this fixture's only way to build index data
    /// purely through the trait, matching `cursor_conformance`'s
    /// `build` helper.
    fn insert(&mut self, rowid: i64, values: Vec<Value>) -> CursorResult<bool> {
        Ok({
            let Some(key) = self.key_of(&values) else {
                return Ok(false);
            };
            let pos = self.entries.partition_point(|(k, _)| {
                compare_keys(k, &key, &self.key_cols) == std::cmp::Ordering::Less
            });
            self.entries.insert(pos, (key, rowid));
            true
        })
    }

    fn seek_index_eq(&mut self, key: &[Value], _collations: &[Collation]) -> CursorResult<bool> {
        Ok({
            let pos = self.entries.partition_point(|(k, _)| {
                compare_keys(k, key, &self.key_cols) == std::cmp::Ordering::Less
            });
            match self.entries.get(pos) {
                Some((k, _))
                    if compare_keys(k, key, &self.key_cols) == std::cmp::Ordering::Equal =>
                {
                    self.pos = Some(pos);
                    true
                }
                _ => {
                    self.pos = None;
                    false
                }
            }
        })
    }

    fn seek_index_ge(&mut self, key: &[Value], _collations: &[Collation]) -> CursorResult<bool> {
        Ok({
            let pos = self.entries.partition_point(|(k, _)| {
                compare_keys(k, key, &self.key_cols) == std::cmp::Ordering::Less
            });
            if pos < self.entries.len() {
                self.pos = Some(pos);
                true
            } else {
                self.pos = None;
                false
            }
        })
    }

    fn idx_compare(&self, key: &[Value], _collations: &[Collation]) -> Option<std::cmp::Ordering> {
        let pos = self.pos?;
        let (current, _) = self.entries.get(pos)?;
        Some(compare_keys(current, key, &self.key_cols))
    }

    fn idx_rowid(&self) -> Option<i64> {
        let pos = self.pos?;
        self.entries.get(pos).map(|(_, rowid)| *rowid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_cursor_rewind_reports_no_row() {
        let mut c = InMemoryCursor::new(vec![]);
        assert!(!c.rewind().unwrap());
    }

    #[test]
    fn rewind_then_next_walks_every_row_in_order() {
        let mut c = InMemoryCursor::new(vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)],
        ]);
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(1));
        assert_eq!(c.rowid().unwrap(), 1);
        assert!(c.next().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(2));
        assert!(c.next().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(3));
        assert!(!c.next().unwrap());
    }

    #[test]
    fn missing_column_reads_as_null() {
        let mut c = InMemoryCursor::new(vec![vec![Value::Integer(1)]]);
        c.rewind().unwrap();
        assert_eq!(c.column(5).unwrap().unwrap(), Value::Null);
    }

    #[test]
    fn in_memory_cursor_does_not_support_insert() {
        let mut c = InMemoryCursor::new(vec![]);
        assert!(!c.insert(1, vec![Value::Integer(1)]).unwrap());
    }

    #[test]
    fn last_then_prev_walks_every_row_in_reverse() {
        let mut c = InMemoryCursor::new(vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)],
        ]);
        assert!(c.last().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(3));
        assert!(c.prev().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(2));
        assert!(c.prev().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(1));
        assert!(!c.prev().unwrap());
    }

    #[test]
    fn empty_cursor_last_reports_no_row() {
        let mut c = InMemoryCursor::new(vec![]);
        assert!(!c.last().unwrap());
    }

    #[test]
    fn delete_removes_current_row_and_clears_position() {
        let mut c = InMemoryCursor::new(vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]);
        c.rewind().unwrap();
        assert!(c.delete().unwrap());
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(2));
    }

    #[test]
    fn delete_with_no_current_row_returns_false() {
        let mut c = InMemoryCursor::new(vec![vec![Value::Integer(1)]]);
        assert!(!c.delete().unwrap());
    }

    #[test]
    fn seek_positions_on_exact_rowid() {
        let mut c = InMemoryCursor::new(vec![
            vec![Value::Integer(10)],
            vec![Value::Integer(20)],
            vec![Value::Integer(30)],
        ]);
        assert!(c.seek(2).unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(20));
    }

    #[test]
    fn seek_misses_out_of_range_rowid() {
        let mut c = InMemoryCursor::new(vec![vec![Value::Integer(10)]]);
        assert!(!c.seek(2).unwrap());
        assert!(!c.seek(0).unwrap());
    }

    #[test]
    fn ephemeral_table_cursor_starts_empty() {
        let mut c = EphemeralTableCursor::new();
        assert!(!c.rewind().unwrap());
    }

    #[test]
    fn ephemeral_table_cursor_scans_inserted_rows_with_explicit_rowids() {
        let mut c = EphemeralTableCursor::new();
        assert!(c.insert(10, vec![Value::Integer(1)]).unwrap());
        assert!(c.insert(20, vec![Value::Integer(2)]).unwrap());
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(1));
        assert_eq!(c.rowid().unwrap(), 10);
        assert!(c.next().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(2));
        assert_eq!(c.rowid().unwrap(), 20);
        assert!(!c.next().unwrap());
    }

    fn ascending_key(index: usize) -> SortKeyColumn {
        SortKeyColumn {
            index,
            descending: false,
            collation: crate::value::Collation::Binary,
            nulls_first: false,
        }
    }

    #[test]
    fn sorter_cursor_sorts_buffered_rows_on_rewind() {
        let mut c = SorterCursor::new(vec![ascending_key(0)], None);
        for v in [30i64, 10, 20] {
            let blob =
                super::super::record::encode_record(&[Value::Integer(v)], TextEncoding::Utf8);
            assert!(c.sorter_insert(blob.into()));
        }
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(10));
        assert!(c.next().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(20));
        assert!(c.next().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(30));
        assert!(!c.next().unwrap());
    }

    #[test]
    fn sorter_cursor_descending_and_nulls_first() {
        let key = SortKeyColumn {
            index: 0,
            descending: true,
            collation: crate::value::Collation::Binary,
            nulls_first: true,
        };
        let mut c = SorterCursor::new(vec![key], None);
        for v in [Value::Integer(5), Value::Null, Value::Integer(-7)] {
            let blob = super::super::record::encode_record(&[v], TextEncoding::Utf8);
            c.sorter_insert(blob.into());
        }
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Null);
        assert!(c.next().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(5));
        assert!(c.next().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(-7));
        assert!(!c.next().unwrap());
    }

    #[test]
    fn empty_sorter_rewind_reports_no_row() {
        let mut c = SorterCursor::new(vec![ascending_key(0)], None);
        assert!(!c.rewind().unwrap());
        assert!(c.current_blob().is_none());
    }

    #[test]
    fn sorter_current_blob_returns_the_full_encoded_row() {
        let mut c = SorterCursor::new(vec![ascending_key(0)], None);
        let blob = super::super::record::encode_record(
            &[Value::Integer(1), Value::Text("payload".to_string().into())],
            TextEncoding::Utf8,
        );
        c.sorter_insert(blob.clone().into());
        c.rewind().unwrap();
        assert_eq!(c.current_blob(), Some(Value::Blob(blob.into())));
    }

    #[test]
    fn sorter_cursor_multi_key_breaks_ties_on_second_column() {
        let mut c = SorterCursor::new(vec![ascending_key(0), ascending_key(1)], None);
        for (a, b) in [(1i64, 20i64), (1, 10), (0, 5)] {
            let blob = super::super::record::encode_record(
                &[Value::Integer(a), Value::Integer(b)],
                TextEncoding::Utf8,
            );
            c.sorter_insert(blob.into());
        }
        assert!(c.rewind().unwrap());
        assert_eq!(
            (c.column(0).unwrap().unwrap(), c.column(1).unwrap().unwrap()),
            (Value::Integer(0), Value::Integer(5))
        );
        assert!(c.next().unwrap());
        assert_eq!(
            (c.column(0).unwrap().unwrap(), c.column(1).unwrap().unwrap()),
            (Value::Integer(1), Value::Integer(10))
        );
        assert!(c.next().unwrap());
        assert_eq!(
            (c.column(0).unwrap().unwrap(), c.column(1).unwrap().unwrap()),
            (Value::Integer(1), Value::Integer(20))
        );
        assert!(!c.next().unwrap());
    }

    #[test]
    fn sorter_cursor_bound_keeps_only_the_best_rows() {
        let mut c = SorterCursor::new(vec![ascending_key(0)], Some(2));
        for v in [5i64, 1, 4, 2, 3] {
            let blob =
                super::super::record::encode_record(&[Value::Integer(v)], TextEncoding::Utf8);
            c.sorter_insert(blob.into());
        }
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(1));
        assert!(c.next().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(2));
        assert!(!c.next().unwrap());
    }

    #[test]
    fn sorter_cursor_zero_bound_keeps_no_rows() {
        let mut c = SorterCursor::new(vec![ascending_key(0)], Some(0));
        let blob = super::super::record::encode_record(&[Value::Integer(1)], TextEncoding::Utf8);
        c.sorter_insert(blob.into());
        assert!(!c.rewind().unwrap());
    }

    #[test]
    fn ephemeral_table_cursor_last_then_prev_walks_in_reverse() {
        let mut c = EphemeralTableCursor::new();
        c.insert(10, vec![Value::Integer(1)]).unwrap();
        c.insert(20, vec![Value::Integer(2)]).unwrap();
        assert!(c.last().unwrap());
        assert_eq!(c.rowid().unwrap(), 20);
        assert!(c.prev().unwrap());
        assert_eq!(c.rowid().unwrap(), 10);
        assert!(!c.prev().unwrap());
    }

    #[test]
    fn ephemeral_table_cursor_delete_removes_current_row() {
        let mut c = EphemeralTableCursor::new();
        c.insert(10, vec![Value::Integer(1)]).unwrap();
        c.insert(20, vec![Value::Integer(2)]).unwrap();
        c.rewind().unwrap();
        assert!(c.delete().unwrap());
        assert!(c.rewind().unwrap());
        assert_eq!(c.rowid().unwrap(), 20);
    }

    #[test]
    fn ephemeral_table_cursor_seek_positions_on_exact_rowid() {
        let mut c = EphemeralTableCursor::new();
        c.insert(10, vec![Value::Integer(1)]).unwrap();
        c.insert(20, vec![Value::Integer(2)]).unwrap();
        assert!(c.seek(20).unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(2));
    }

    #[test]
    fn ephemeral_table_cursor_seek_misses_absent_rowid() {
        let mut c = EphemeralTableCursor::new();
        c.insert(10, vec![Value::Integer(1)]).unwrap();
        assert!(!c.seek(99).unwrap());
    }

    fn group_key(index: usize) -> GroupKeyColumn {
        GroupKeyColumn {
            index,
            collation: crate::value::Collation::Binary,
            affinity: b'A',
        }
    }

    fn make_row(values: &[Value]) -> Rc<[u8]> {
        super::super::record::encode_record(values, TextEncoding::Utf8).into()
    }

    #[test]
    fn hash_agg_cursor_groups_by_key_and_orders_by_key_on_rewind() {
        let mut c = HashAggCursor::new(vec![group_key(0)]);
        for group in ["b", "a", "b", "c"] {
            assert!(c.hash_agg_find(make_row(&[Value::Text(group.to_string().into())])));
        }
        assert!(c.rewind().unwrap());
        assert_eq!(
            c.column(0).unwrap().unwrap(),
            Value::Text("a".to_string().into())
        );
        assert!(c.next().unwrap());
        assert_eq!(
            c.column(0).unwrap().unwrap(),
            Value::Text("b".to_string().into())
        );
        assert!(c.next().unwrap());
        assert_eq!(
            c.column(0).unwrap().unwrap(),
            Value::Text("c".to_string().into())
        );
        assert!(!c.next().unwrap());
    }

    #[test]
    fn hash_agg_cursor_retains_first_row_seen_per_group() {
        let mut c = HashAggCursor::new(vec![group_key(0)]);
        assert!(c.hash_agg_find(make_row(&[Value::Integer(1), Value::Integer(100)])));
        assert!(c.hash_agg_find(make_row(&[Value::Integer(1), Value::Integer(200)])));
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(1).unwrap().unwrap(), Value::Integer(100));
    }

    #[test]
    fn hash_agg_cursor_steps_fold_into_the_current_group_only() {
        let mut c = HashAggCursor::new(vec![group_key(0)]);
        assert!(c.hash_agg_find(make_row(&[Value::Text("x".to_string().into())])));
        c.hash_agg_step(
            0,
            "count",
            &[Value::Integer(1)],
            crate::value::Collation::Binary,
        )
        .unwrap();
        c.hash_agg_step(
            0,
            "count",
            &[Value::Integer(1)],
            crate::value::Collation::Binary,
        )
        .unwrap();
        assert!(c.hash_agg_find(make_row(&[Value::Text("y".to_string().into())])));
        c.hash_agg_step(
            0,
            "count",
            &[Value::Integer(1)],
            crate::value::Collation::Binary,
        )
        .unwrap();

        assert!(c.rewind().unwrap());
        assert_eq!(
            c.column(0).unwrap().unwrap(),
            Value::Text("x".to_string().into())
        );
        assert_eq!(
            c.hash_agg_group_accumulators(),
            Some([Some(AggState::Count(2))].as_slice())
        );
        assert!(c.next().unwrap());
        assert_eq!(
            c.column(0).unwrap().unwrap(),
            Value::Text("y".to_string().into())
        );
        assert_eq!(
            c.hash_agg_group_accumulators(),
            Some([Some(AggState::Count(1))].as_slice())
        );
        assert!(!c.next().unwrap());
    }

    #[test]
    fn hash_agg_cursor_empty_rewind_reports_no_row() {
        let mut c = HashAggCursor::new(vec![group_key(0)]);
        assert!(!c.rewind().unwrap());
        assert!(c.current_blob().is_none());
    }

    fn asc_key(index: usize) -> SortKeyColumn {
        SortKeyColumn {
            index,
            descending: false,
            collation: crate::value::Collation::Binary,
            nulls_first: false,
        }
    }

    #[test]
    fn in_memory_index_cursor_seek_eq_finds_an_exact_key() {
        let mut c = InMemoryIndexCursor::new(vec![asc_key(0)]);
        c.insert(1, vec![Value::Integer(10)]).unwrap();
        c.insert(2, vec![Value::Integer(20)]).unwrap();
        assert!(c.seek_index_eq(&[Value::Integer(20)], &[]).unwrap());
        assert_eq!(c.idx_rowid(), Some(2));
        assert!(!c.seek_index_eq(&[Value::Integer(99)], &[]).unwrap());
    }

    #[test]
    fn in_memory_index_cursor_seek_ge_positions_at_the_first_not_less_key() {
        let mut c = InMemoryIndexCursor::new(vec![asc_key(0)]);
        c.insert(1, vec![Value::Integer(10)]).unwrap();
        c.insert(2, vec![Value::Integer(30)]).unwrap();
        assert!(c.seek_index_ge(&[Value::Integer(20)], &[]).unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(30));
        assert!(!c.seek_index_ge(&[Value::Integer(999)], &[]).unwrap());
    }

    #[test]
    fn in_memory_index_cursor_idx_compare_reports_current_vs_given_key() {
        let mut c = InMemoryIndexCursor::new(vec![asc_key(0)]);
        c.insert(1, vec![Value::Integer(10)]).unwrap();
        c.rewind().unwrap();
        assert_eq!(
            c.idx_compare(&[Value::Integer(5)], &[]),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            c.idx_compare(&[Value::Integer(10)], &[]),
            Some(std::cmp::Ordering::Equal)
        );
        assert_eq!(
            c.idx_compare(&[Value::Integer(15)], &[]),
            Some(std::cmp::Ordering::Less)
        );
    }

    #[test]
    fn in_memory_index_cursor_satisfies_the_conformance_suite() {
        super::super::cursor_conformance::assert_forward_scan_matches_insertion_order(|| {
            InMemoryIndexCursor::new(vec![asc_key(0)])
        });
    }

    #[test]
    fn auto_index_cursor_seeks_and_reads_rowid() {
        let mut c = AutoIndexCursor::new();
        assert!(c.auto_index_insert(vec![Value::Integer(1)], &[], 100));
        assert!(c.auto_index_insert(vec![Value::Integer(2)], &[], 200));
        assert!(c.auto_index_seek(&[Value::Integer(2)], &[]));
        assert_eq!(c.rowid().unwrap(), 200);
        assert!(!c.auto_index_seek(&[Value::Integer(99)], &[]));
    }

    #[test]
    fn auto_index_cursor_next_walks_duplicate_keys_only() {
        let mut c = AutoIndexCursor::new();
        assert!(c.auto_index_insert(vec![Value::Integer(1)], &[], 100));
        assert!(c.auto_index_insert(vec![Value::Integer(1)], &[], 200));
        assert!(c.auto_index_insert(vec![Value::Integer(2)], &[], 300));
        assert!(c.auto_index_seek(&[Value::Integer(1)], &[]));
        let first = c.rowid().unwrap();
        assert!(c.auto_index_next());
        let second = c.rowid().unwrap();
        assert_eq!(
            [first, second]
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            2
        );
        assert!(!c.auto_index_next());
    }

    #[test]
    fn pseudo_cursor_serves_the_decoded_row_repeatedly() {
        let blob = super::super::record::encode_record(
            &[Value::Integer(7), Value::Text("x".to_string().into())],
            TextEncoding::Utf8,
        );
        let mut c = PseudoCursor::new(&blob).unwrap();
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(7));
        assert_eq!(
            c.column(1).unwrap().unwrap(),
            Value::Text("x".to_string().into())
        );
        assert!(!c.next().unwrap());
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(0).unwrap().unwrap(), Value::Integer(7));
    }

    #[test]
    fn hash_agg_cursor_multi_key_groups_on_every_key_column() {
        let mut c = HashAggCursor::new(vec![group_key(0), group_key(1)]);
        assert!(c.hash_agg_find(make_row(&[Value::Integer(1), Value::Integer(1)])));
        assert!(c.hash_agg_find(make_row(&[Value::Integer(1), Value::Integer(2)])));
        assert!(c.hash_agg_find(make_row(&[Value::Integer(1), Value::Integer(1)])));
        c.hash_agg_step(
            0,
            "count",
            &[Value::Integer(1)],
            crate::value::Collation::Binary,
        )
        .unwrap();
        assert!(c.rewind().unwrap());
        assert_eq!(c.column(1).unwrap().unwrap(), Value::Integer(1));
        assert!(c.next().unwrap());
        assert_eq!(c.column(1).unwrap().unwrap(), Value::Integer(2));
        assert!(!c.next().unwrap());
    }

    /// The hash index must agree with `compare`: values `compare` calls
    /// `Equal` under the key's collation land in one group (#486).
    #[test]
    fn hash_agg_cursor_index_hashes_compare_equal_keys_alike() {
        fn groups_for(collation: Collation, rows: &[Value]) -> usize {
            let mut c = HashAggCursor::new(vec![GroupKeyColumn {
                index: 0,
                collation,
                affinity: b'A', // BLOB affinity: leave the key value as is
            }]);
            for v in rows {
                assert!(c.hash_agg_find(make_row(std::slice::from_ref(v))));
            }
            c.groups.len()
        }
        let text = |s: &str| Value::Text(s.into());
        // Integer vs equal-valued real, including both i64 extremes
        // `compare_int_real` still accepts, and -0.0 vs 0.
        assert_eq!(
            groups_for(
                Collation::Binary,
                &[
                    Value::Integer(1),
                    Value::Real(1.0),
                    Value::Real(-0.0),
                    Value::Integer(0)
                ]
            ),
            2
        );
        assert_eq!(
            groups_for(
                Collation::Binary,
                &[
                    Value::Integer(i64::MIN),
                    Value::Real(-9_223_372_036_854_775_808.0)
                ]
            ),
            1
        );
        assert_eq!(
            groups_for(
                Collation::Binary,
                &[
                    Value::Integer(i64::MAX),
                    Value::Real(9_223_372_036_854_775_808.0)
                ]
            ),
            2
        );
        // All NaNs are one group; a non-integral real is its own.
        assert_eq!(
            groups_for(
                Collation::Binary,
                &[
                    Value::Real(f64::NAN),
                    Value::Real(-f64::NAN),
                    Value::Real(1.5)
                ]
            ),
            2
        );
        // Text collations.
        assert_eq!(
            groups_for(Collation::Binary, &[text("a"), text("A"), text("a ")]),
            3
        );
        assert_eq!(
            groups_for(Collation::NoCase, &[text("a"), text("A"), text("a ")]),
            2
        );
        assert_eq!(
            groups_for(Collation::RTrim, &[text("a"), text("A"), text("a ")]),
            2
        );
        // Type classes never merge, NULL keys form one group.
        assert_eq!(
            groups_for(
                Collation::Binary,
                &[
                    Value::Null,
                    Value::Null,
                    Value::Integer(0),
                    text("0"),
                    Value::Blob(vec![b'0'].into())
                ]
            ),
            4
        );
    }

    /// A hash-bucket collision falls back to `keys_equal`, never merging
    /// distinct keys.
    #[test]
    fn hash_agg_cursor_bucket_collision_keeps_groups_distinct() {
        let mut c = HashAggCursor::new(vec![group_key(0)]);
        assert!(c.hash_agg_find(make_row(&[Value::Integer(1)])));
        assert!(c.hash_agg_find(make_row(&[Value::Integer(2)])));
        // Force both groups into one bucket, then re-find each.
        let all: Vec<usize> = c.index.values().flatten().copied().collect();
        c.index.clear();
        let h1 = c.key_hash(&[Value::Integer(1)]);
        let h2 = c.key_hash(&[Value::Integer(2)]);
        c.index.insert(h1, all.clone());
        c.index.insert(h2, all);
        assert!(c.hash_agg_find(make_row(&[Value::Integer(2)])));
        assert_eq!(c.current_group, Some(1));
        assert!(c.hash_agg_find(make_row(&[Value::Integer(1)])));
        assert_eq!(c.current_group, Some(0));
        assert_eq!(c.groups.len(), 2);
    }

    /// MC/DC vector (obligation `cursor_695`, `EphemeralIndexCursor::
    /// ephemeral_idx_insert`'s decision `!int_entries.contains_key(&i)
    /// && len() >= MAX_EPHEMERAL_ROWS`): both leaves true -- a genuinely
    /// new key once the table is already at capacity is rejected. A
    /// single-`INTEGER` key (#527) always takes the `int_entries` fast
    /// path, so the fixture pre-fills that map directly to
    /// `MAX_EPHEMERAL_ROWS` (rather than inserting a million real rows
    /// through the public API) since only `len()` matters here, not the
    /// entries' actual content.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_ephemeral_idx_insert_1d6450e4__v1_new_key_at_capacity_is_rejected() {
        let mut c = EphemeralIndexCursor {
            entries: HashMap::new(),
            int_entries: (0..MAX_EPHEMERAL_ROWS)
                .map(|i| (i64::try_from(i).unwrap_or(i64::MAX), Vec::new()))
                .collect(),
            last_key: None,
            bloom: Box::new([0u64; BLOOM_WORDS]),
        };
        let key = [Value::Integer(-1)];
        let collations = [Collation::Binary];
        assert_eq!(
            c.ephemeral_idx_insert(&key, &collations, vec![Value::Integer(-1)]),
            Some(false)
        );
    }

    /// MC/DC vector (obligation `cursor_695`): leaf A (`!contains_key`)
    /// true, leaf B (`len() >= MAX_EPHEMERAL_ROWS`) false -- an ordinary
    /// insert under capacity succeeds. Independence pair for B against
    /// `mcdc__vm_row_cursor_ephemeral_idx_insert_1d6450e4__v1_new_key_at_capacity_is_rejected`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_ephemeral_idx_insert_1d6450e4__v2_new_key_under_capacity_is_accepted() {
        let mut c = EphemeralIndexCursor::new();
        let key = [Value::Integer(1)];
        let collations = [Collation::Binary];
        assert_eq!(
            c.ephemeral_idx_insert(&key, &collations, vec![Value::Integer(1)]),
            Some(true)
        );
    }

    /// MC/DC vector (obligation `cursor_695`): leaf A false -- an
    /// already-present key is accepted (an update, not a new row) even
    /// with the table at capacity, since leaf B is never reached.
    /// Independence pair for A against
    /// `mcdc__vm_row_cursor_ephemeral_idx_insert_1d6450e4__v1_new_key_at_capacity_is_rejected`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_ephemeral_idx_insert_1d6450e4__v3_existing_key_at_capacity_is_still_accepted(
    ) {
        let key = [Value::Integer(-1)];
        let collations = [Collation::Binary];
        let mut int_entries: HashMap<i64, Vec<Value>> = (0..MAX_EPHEMERAL_ROWS)
            .map(|i| (i64::try_from(i).unwrap_or(i64::MAX), Vec::new()))
            .collect();
        int_entries.insert(-1, vec![Value::Integer(-1)]);
        let mut c = EphemeralIndexCursor {
            entries: HashMap::new(),
            int_entries,
            last_key: None,
            bloom: Box::new([0u64; BLOOM_WORDS]),
        };
        assert_eq!(
            c.ephemeral_idx_insert(&key, &collations, vec![Value::Integer(-2)]),
            Some(true)
        );
    }

    /// MC/DC vector (`EphemeralIndexCursor::ephemeral_idx_insert`'s
    /// encoded-path decision `!entries.contains_key(&encoded) &&
    /// len() >= MAX_EPHEMERAL_ROWS`): both leaves true -- a non-integer
    /// key (so [`fast_int_key`] declines it and it falls to `entries`,
    /// #527) is rejected once the table is at capacity. Independence
    /// pair for the int-path vectors above: same decision shape, the
    /// other `EphemeralIndexCursor` map.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_ephemeral_idx_insert_91321b7c__v1_new_key_at_capacity_is_rejected() {
        let mut c = EphemeralIndexCursor {
            entries: (0..MAX_EPHEMERAL_ROWS)
                .map(|i| (i.to_le_bytes().to_vec(), Vec::new()))
                .collect(),
            int_entries: HashMap::new(),
            last_key: None,
            bloom: Box::new([0u64; BLOOM_WORDS]),
        };
        let key = [Value::Text("z".into())];
        let collations = [Collation::Binary];
        assert_eq!(
            c.ephemeral_idx_insert(&key, &collations, vec![Value::Text("z".into())]),
            Some(false)
        );
    }

    /// MC/DC vector: leaf A (`!contains_key`) true, leaf B (`len() >=
    /// MAX_EPHEMERAL_ROWS`) false -- an ordinary non-integer-key insert
    /// under capacity succeeds. Independence pair for B against
    /// `mcdc__vm_row_cursor_ephemeral_idx_insert_91321b7c__v1_new_key_at_capacity_is_rejected`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_ephemeral_idx_insert_91321b7c__v2_new_key_under_capacity_is_accepted() {
        let mut c = EphemeralIndexCursor::new();
        let key = [Value::Text("a".into())];
        let collations = [Collation::Binary];
        assert_eq!(
            c.ephemeral_idx_insert(&key, &collations, vec![Value::Text("a".into())]),
            Some(true)
        );
    }

    /// MC/DC vector: leaf A false -- an already-present non-integer key
    /// is accepted (an update, not a new row) even with the table at
    /// capacity, since leaf B is never reached. Independence pair for A
    /// against
    /// `mcdc__vm_row_cursor_ephemeral_idx_insert_91321b7c__v1_new_key_at_capacity_is_rejected`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_ephemeral_idx_insert_91321b7c__v3_existing_key_at_capacity_is_still_accepted(
    ) {
        let key = [Value::Text("z".into())];
        let collations = [Collation::Binary];
        let encoded = encode_key(&key, &collations);
        let mut entries: HashMap<Vec<u8>, Vec<Value>> = (0..MAX_EPHEMERAL_ROWS)
            .map(|i| (i.to_le_bytes().to_vec(), Vec::new()))
            .collect();
        entries.insert(encoded, vec![Value::Text("z".into())]);
        let mut c = EphemeralIndexCursor {
            entries,
            int_entries: HashMap::new(),
            last_key: None,
            bloom: Box::new([0u64; BLOOM_WORDS]),
        };
        assert_eq!(
            c.ephemeral_idx_insert(&key, &collations, vec![Value::Text("z2".into())]),
            Some(true)
        );
    }

    /// db-core#232: an undecodable record is refused at the one entry
    /// point with an error channel, instead of being keyed/read as NULL.
    #[test]
    fn sorter_insert_refuses_an_undecodable_record() {
        let mut c = SorterCursor::new(vec![ascending_key(0)], None);
        assert!(!c.sorter_insert(vec![0xFF, 0xFF, 0xFF].into()));
        assert!(c.sorter_insert(make_row(&[Value::Integer(1)])));
    }

    #[test]
    fn hash_agg_find_refuses_an_undecodable_record() {
        let mut c = HashAggCursor::new(vec![group_key(0)]);
        assert!(!c.hash_agg_find(vec![0xFF, 0xFF, 0xFF].into()));
        assert!(c.hash_agg_find(make_row(&[Value::Integer(1)])));
    }

    #[test]
    fn pseudo_cursor_over_an_undecodable_record_is_an_error() {
        assert!(PseudoCursor::new(&[0xFF, 0xFF, 0xFF]).is_err());
        assert!(PseudoCursor::new(&make_row(&[Value::Integer(7)])).is_ok());
    }

    #[test]
    fn in_memory_index_refuses_a_row_narrower_than_its_key() {
        // Key on column 1; a one-column row cannot be indexed -- before,
        // it was indexed under NULL.
        let mut c = InMemoryIndexCursor::new(vec![ascending_key(1)]);
        assert!(!c.insert(1, vec![Value::Integer(1)]).unwrap());
        assert!(c
            .insert(2, vec![Value::Integer(1), Value::Integer(2)])
            .unwrap());
    }

    // #254 tagged MC/DC vectors (obligation `vm_row_cursor_next_664e4c8e`): `next()`'s
    // cached-index guard `self.at_row && rows[idx].rowid == after`.

    fn ephemeral_1_2_3() -> EphemeralTableCursor {
        let mut c = EphemeralTableCursor::new();
        for r in 1..=3 {
            c.insert(r, vec![Value::Integer(r * 10)]).unwrap();
        }
        c
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_next_664e4c8e__v1_valid_hint_steps_to_the_following_row() {
        let mut c = ephemeral_1_2_3();
        assert!(c.rewind().unwrap());
        assert!(c.next().unwrap());
        assert_eq!(c.rowid(), Some(2));
        assert_eq!(c.column(0).unwrap(), Some(Value::Integer(20)));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_next_664e4c8e__v2_after_a_delete_next_resumes_past_the_deleted_rowid() {
        let mut c = ephemeral_1_2_3();
        assert!(c.rewind().unwrap());
        assert!(c.next().unwrap());
        assert!(c.delete().unwrap()); // rowid 2 gone; at_row is now false
        assert!(c.next().unwrap());
        assert_eq!(c.rowid(), Some(3));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cursor_next_664e4c8e__v3_stale_hint_after_a_sibling_insert_falls_back_to_search(
    ) {
        let mut c = ephemeral_1_2_3();
        assert!(c.rewind().unwrap());
        assert!(c.next().unwrap()); // at rowid 2, index 1
        let mut sibling = c.dup().unwrap();
        assert!(sibling.insert(0, vec![Value::Integer(0)]).unwrap()); // shifts every index by one
        assert!(c.next().unwrap());
        assert_eq!(c.rowid(), Some(3));
        assert_eq!(c.column(0).unwrap(), Some(Value::Integer(30)));
    }
}
