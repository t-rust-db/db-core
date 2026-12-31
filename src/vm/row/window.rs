// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! The window pass behind [`super::Opcode::Window`]: given every row of a
//! query, one more column per window function. Over a coroutine, a plan
//! with a `lookahead` hands rows on as they arrive (#1122).
use std::cmp::Ordering;
use std::ops::Range;

use super::aggregate::{finalize, step, AggState, AggregateError};
use super::cast::cast_to_numeric;
use super::cursor::{compare_keys, Cursor};
use super::program::SortKeyColumn;
use super::vm::ExecError;
use crate::types::{FrameExclude, FrameUnit};
use crate::value::{Collation, Value};

/// The window functions of one query.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowPlan {
    /// Columns of the rows read.
    pub width: usize,
    /// The functions, each adding one column, in this order.
    pub calls: Vec<WindowCall>,
    /// When every function can be answered from the rows up to this many
    /// after the current one, that number: rows then come out as they
    /// come in (#1122). `None` needs the whole input first.
    pub lookahead: Option<usize>,
}

/// One function over one window. Columns are named by their index in the
/// rows read.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowCall {
    /// The function's name, lowercased.
    pub name: String,
    /// The argument columns.
    pub args: Vec<usize>,
    /// What `min`/`max` compare under.
    pub collation: Collation,
    /// The `FILTER (WHERE ...)` column.
    pub filter: Option<usize>,
    /// The `PARTITION BY` columns, as sort keys.
    pub partition: Vec<SortKeyColumn>,
    /// The `ORDER BY` columns.
    pub order: Vec<SortKeyColumn>,
    /// The frame.
    pub frame: Frame,
}

/// A frame with its offsets resolved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    /// What the offsets count.
    pub unit: FrameUnit,
    /// The first end.
    pub start: Bound,
    /// The last end.
    pub end: Bound,
    /// Which rows are left out.
    /// `None` when no `EXCLUDE` was written.
    pub exclude: Option<FrameExclude>,
}

impl Default for Frame {
    /// `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW`.
    fn default() -> Self {
        Frame {
            unit: FrameUnit::Range,
            start: Bound::Unbounded,
            end: Bound::CurrentRow,
            exclude: None,
        }
    }
}

/// One end of a [`Frame`]; `Unbounded` preceding as a start, following as
/// an end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Bound {
    /// The partition's own edge.
    Unbounded,
    /// This far before the current row.
    Preceding(f64),
    /// The current row, or its peers.
    CurrentRow,
    /// This far after the current row.
    Following(f64),
}

/// The rows of one partition in window order, and their peer groups.
struct Partition {
    /// Row numbers into the input.
    rows: Vec<usize>,
    /// For each position, the number of its peer group.
    group: Vec<usize>,
    /// For each peer group, its first position and the one past its last.
    groups: Vec<(usize, usize)>,
}

/// `rows`, each with its window columns appended, in the order of the
/// first function's window.
pub(super) fn run(
    plan: &WindowPlan,
    mut rows: Vec<Vec<Value>>,
) -> Result<Vec<Vec<Value>>, AggregateError> {
    let mut columns: Vec<Vec<Value>> = Vec::with_capacity(plan.calls.len());
    let mut output_order: Vec<usize> = (0..rows.len()).collect();
    for (number, call) in plan.calls.iter().enumerate() {
        let partitions = partitions(call, &rows);
        let mut column = vec![Value::Null; rows.len()];
        for partition in &partitions {
            let all = 0..partition.rows.len();
            evaluate(
                call,
                partition,
                &rows,
                all,
                &mut Running::default(),
                &mut column,
            )?;
        }
        if number == 0 {
            output_order = partitions.iter().flat_map(|p| p.rows.clone()).collect();
        }
        columns.push(column);
    }
    for (at, row) in rows.iter_mut().enumerate() {
        row.resize(plan.width, Value::Null);
        row.extend(columns.iter().filter_map(|c| c.get(at).cloned()));
    }
    Ok(output_order
        .iter()
        .filter_map(|&at| rows.get_mut(at).map(std::mem::take))
        .collect())
}

fn keys_of(row: &[Value], keys: &[SortKeyColumn]) -> Vec<Value> {
    keys.iter()
        .map(|k| row.get(k.index).cloned().unwrap_or(Value::Null))
        .collect()
}

/// `keys`, renumbered to index the row [`keys_of`] builds.
fn renumbered(keys: &[SortKeyColumn]) -> Vec<SortKeyColumn> {
    keys.iter()
        .enumerate()
        .map(|(index, k)| SortKeyColumn { index, ..*k })
        .collect()
}

fn partitions(call: &WindowCall, rows: &[Vec<Value>]) -> Vec<Partition> {
    let partition_keys = renumbered(&call.partition);
    let order_keys = renumbered(&call.order);
    let keyed: Vec<(Vec<Value>, Vec<Value>)> = rows
        .iter()
        .map(|row| (keys_of(row, &call.partition), keys_of(row, &call.order)))
        .collect();
    let compare = |a: usize, b: usize| match (keyed.get(a), keyed.get(b)) {
        (Some(a), Some(b)) => (
            compare_keys(&a.0, &b.0, &partition_keys),
            compare_keys(&a.1, &b.1, &order_keys),
        ),
        _ => (Ordering::Equal, Ordering::Equal),
    };
    let mut sorted: Vec<usize> = (0..rows.len()).collect();
    sorted.sort_by(|&a, &b| {
        let (partition, order) = compare(a, b);
        partition.then(order)
    });

    let mut partitions: Vec<Partition> = Vec::new();
    let mut previous: Option<usize> = None;
    for row in sorted {
        let (partition, order) =
            previous.map_or((Ordering::Less, Ordering::Less), |p| compare(p, row));
        if partition != Ordering::Equal {
            partitions.push(Partition {
                rows: Vec::new(),
                group: Vec::new(),
                groups: Vec::new(),
            });
        }
        if let Some(current) = partitions.last_mut() {
            let at = current.rows.len();
            if current.groups.is_empty() || order != Ordering::Equal {
                current.groups.push((at, at));
            }
            if let Some(last) = current.groups.last_mut() {
                last.1 = at.saturating_add(1);
            }
            current.group.push(current.groups.len().saturating_sub(1));
            current.rows.push(row);
        }
        previous = Some(row);
    }
    partitions
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn count(offset: f64) -> usize {
    offset as usize
}

fn as_number(value: &Value) -> Option<f64> {
    match value {
        #[allow(clippy::cast_precision_loss)]
        Value::Integer(i) => Some(*i as f64),
        Value::Real(r) => Some(*r),
        _ => None,
    }
}

/// `value` as a number, a string read as one; `NULL` is none.
fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Null => None,
        other => as_number(&cast_to_numeric(other)),
    }
}

/// The first position of the frame of position `at`, and the one past its
/// last.
fn frame_of(call: &WindowCall, p: &Partition, rows: &[Vec<Value>], at: usize) -> (usize, usize) {
    let len = p.rows.len();
    let group = p.group.get(at).copied().unwrap_or(0);
    let (peers_from, peers_to) = p.groups.get(group).copied().unwrap_or((0, len));
    let frame = &call.frame;
    let end_of = |bound: Bound, is_start: bool| -> usize {
        let edge = if is_start { 0 } else { len };
        let own = if is_start { peers_from } else { peers_to };
        match (bound, frame.unit) {
            (Bound::Unbounded, _) => edge,
            (Bound::CurrentRow, FrameUnit::Rows) => {
                if is_start {
                    at
                } else {
                    at.saturating_add(1)
                }
            }
            (Bound::CurrentRow, _) => own,
            (Bound::Preceding(n), FrameUnit::Rows) => {
                let first = if is_start { at } else { at.saturating_add(1) };
                first.saturating_sub(count(n))
            }
            (Bound::Following(n), FrameUnit::Rows) => {
                let first = if is_start { at } else { at.saturating_add(1) };
                first.saturating_add(count(n)).min(len)
            }
            (Bound::Preceding(n), FrameUnit::Groups) => match group.checked_sub(count(n)) {
                Some(g) => p
                    .groups
                    .get(g)
                    .map_or(edge, |&(from, to)| if is_start { from } else { to }),
                None => 0,
            },
            (Bound::Following(n), FrameUnit::Groups) => p
                .groups
                .get(group.saturating_add(count(n)))
                .map_or(len, |&(from, to)| if is_start { from } else { to }),
            (Bound::Preceding(n), FrameUnit::Range) => {
                range_end(call, p, rows, at, -n, is_start).unwrap_or(own)
            }
            (Bound::Following(n), FrameUnit::Range) => {
                range_end(call, p, rows, at, n, is_start).unwrap_or(own)
            }
        }
    };
    let start = end_of(frame.start, true);
    (start, end_of(frame.end, false).max(start))
}

/// A `RANGE` end `offset` away from position `at`'s ordering value, or
/// `None` when that value is no number, so only its peers count.
fn range_end(
    call: &WindowCall,
    p: &Partition,
    rows: &[Vec<Value>],
    at: usize,
    offset: f64,
    is_start: bool,
) -> Option<usize> {
    let key = call.order.first()?;
    let value = |position: usize| {
        p.rows
            .get(position)
            .and_then(|&row| rows.get(row))
            .and_then(|row| row.get(key.index))
            .and_then(as_number)
    };
    // In a descending window the values are negated, so "before" is
    // always "smaller".
    let sign = if key.descending { -1.0 } else { 1.0 };
    let limit = value(at)? * sign + offset;
    let len = p.rows.len();
    let position = if is_start {
        (0..len).find(|&i| value(i).is_some_and(|v| v * sign >= limit))
    } else {
        (0..len)
            .rev()
            .find(|&i| value(i).is_some_and(|v| v * sign <= limit))
            .map(|i| i.saturating_add(1))
    };
    Some(position.unwrap_or(if is_start { len } else { 0 }))
}

/// The positions in the frame of `at`, after `EXCLUDE`.
fn frame_rows(call: &WindowCall, p: &Partition, rows: &[Vec<Value>], at: usize) -> Vec<usize> {
    let (start, end) = frame_of(call, p, rows, at);
    let group = p.group.get(at).copied();
    (start..end)
        .filter(
            |&i| match call.frame.exclude.unwrap_or(FrameExclude::NoOthers) {
                FrameExclude::NoOthers => true,
                FrameExclude::CurrentRow => i != at,
                FrameExclude::Group => p.group.get(i).copied() != group,
                FrameExclude::Ties => i == at || p.group.get(i).copied() != group,
            },
        )
        .collect()
}

#[allow(clippy::cast_precision_loss)]
fn ratio(part: usize, whole: usize) -> Value {
    Value::Real(part as f64 / whole as f64)
}

fn integer(n: usize) -> Value {
    Value::Integer(i64::try_from(n).unwrap_or(i64::MAX))
}

/// An aggregate over a frame that only grows carries its state on.
#[derive(Default)]
struct Running {
    state: Option<AggState>,
    stepped: usize,
}

/// A window pass over input that is still arriving: one partition, in the
/// order the rows come.
pub(super) struct Stream {
    plan: WindowPlan,
    /// The cursor the input arrives in.
    pub(super) source: i32,
    /// Whether `source` has been positioned on its first row.
    started: bool,
    rows: Vec<Vec<Value>>,
    all: Partition,
    running: Vec<Running>,
    /// How many rows have been handed on.
    done: usize,
}

impl Stream {
    pub(super) fn new(plan: &WindowPlan, source: i32) -> Self {
        Stream {
            plan: plan.clone(),
            source,
            started: false,
            rows: Vec::new(),
            all: Partition {
                rows: Vec::new(),
                group: Vec::new(),
                groups: vec![(0, 0)],
            },
            running: plan.calls.iter().map(|_| Running::default()).collect(),
            done: 0,
        }
    }

    /// Takes in the rows `source` has got since the last call.
    pub(super) fn read<C: Cursor + ?Sized>(&mut self, source: &mut C) -> Result<(), ExecError> {
        loop {
            let more = if self.started {
                source.next()?
            } else {
                source.rewind()?
            };
            if !more {
                return Ok(());
            }
            self.started = true;
            let row = read_row(self.plan.width, source)?;
            self.all.rows.push(self.rows.len());
            self.all.group.push(0);
            self.rows.push(row);
        }
    }

    /// Inserts into `dest` every row whose window values are now settled:
    /// all of them once the input is `complete`.
    pub(super) fn emit<C: Cursor + ?Sized>(
        &mut self,
        complete: bool,
        dest: &mut C,
    ) -> Result<(), ExecError> {
        let len = self.rows.len();
        let lookahead = self.plan.lookahead.unwrap_or(len);
        let ready = if complete {
            len
        } else {
            len.saturating_sub(lookahead)
        };
        if ready <= self.done {
            return Ok(());
        }
        if let Some(group) = self.all.groups.first_mut() {
            group.1 = len;
        }
        let range = self.done..ready;
        let mut out: Vec<Vec<Value>> = self
            .rows
            .get(range.clone())
            .map(<[_]>::to_vec)
            .unwrap_or_default();
        for (call, running) in self.plan.calls.iter().zip(&mut self.running) {
            let mut column = vec![Value::Null; range.len()];
            evaluate(
                call,
                &self.all,
                &self.rows,
                range.clone(),
                running,
                &mut column,
            )?;
            for (row, value) in out.iter_mut().zip(column) {
                row.push(value);
            }
        }
        insert(out, self.done, dest)?;
        self.done = ready;
        Ok(())
    }
}

/// Writes `call`'s value for the rows of `p` in `range` into `out`, whose
/// first slot is the row `range.start`.
fn evaluate(
    call: &WindowCall,
    p: &Partition,
    rows: &[Vec<Value>],
    range: Range<usize>,
    running: &mut Running,
    out: &mut [Value],
) -> Result<(), AggregateError> {
    let len = p.rows.len();
    let cell = |position: usize, column: Option<&usize>| -> Value {
        p.rows
            .get(position)
            .and_then(|&row| rows.get(row))
            .zip(column)
            .and_then(|(row, &c)| row.get(c))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let argument = |position: usize, n: usize| cell(position, call.args.get(n));
    let excluding = !matches!(call.frame.exclude, None | Some(FrameExclude::NoOthers));
    let growing = call.frame.start == Bound::Unbounded && !excluding;
    let fold = |state: &mut Option<AggState>, position: usize| -> Result<(), AggregateError> {
        if call.filter.is_some() {
            let keep = numeric(&cell(position, call.filter.as_ref())).is_some_and(|v| v != 0.0);
            if !keep {
                return Ok(());
            }
        }
        let args: Vec<Value> = (0..call.args.len())
            .map(|n| argument(position, n))
            .collect();
        *state = Some(step(&call.name, state.take(), &args, call.collation)?);
        Ok(())
    };

    for (at, &row) in p.rows.iter().enumerate().take(range.end).skip(range.start) {
        let group = p.group.get(at).copied().unwrap_or(0);
        let (peers_from, peers_to) = p.groups.get(group).copied().unwrap_or((0, len));
        let value = match call.name.as_str() {
            "row_number" => integer(at.saturating_add(1)),
            "rank" => integer(peers_from.saturating_add(1)),
            "dense_rank" => integer(group.saturating_add(1)),
            "percent_rank" if len > 1 => ratio(peers_from, len.saturating_sub(1)),
            "percent_rank" => Value::Real(0.0),
            "cume_dist" => ratio(peers_to, len),
            "ntile" => {
                let buckets = numeric(&argument(0, 0))
                    .map(f64::trunc)
                    .filter(|&n| n >= 1.0)
                    .map(count)
                    .ok_or(AggregateError::Argument(
                        "argument of ntile must be a positive integer",
                    ))?;
                let size = len.checked_div(buckets).unwrap_or(0);
                let larger = len.checked_rem(buckets).unwrap_or(0);
                // The first `larger` buckets hold one row more.
                let in_larger = larger.saturating_mul(size.saturating_add(1));
                let bucket = match at.checked_sub(in_larger) {
                    None => at.checked_div(size.saturating_add(1)).unwrap_or(0),
                    Some(rest) => larger.saturating_add(rest.checked_div(size).unwrap_or(0)),
                };
                integer(bucket.saturating_add(1))
            }
            "lag" | "lead" => {
                let offset = match call.args.get(1) {
                    Some(_) => numeric(&argument(at, 1)),
                    None => Some(1.0),
                };
                let target = offset.and_then(|offset| {
                    let toward_start = (call.name == "lag") == (offset >= 0.0);
                    if toward_start {
                        at.checked_sub(count(offset.abs()))
                    } else {
                        Some(at.saturating_add(count(offset.abs())))
                    }
                });
                match target.filter(|&t| t < len) {
                    Some(t) => argument(t, 0),
                    None => argument(at, 2),
                }
            }
            "first_value" => frame_rows(call, p, rows, at)
                .first()
                .map_or(Value::Null, |&i| argument(i, 0)),
            "last_value" => frame_rows(call, p, rows, at)
                .last()
                .map_or(Value::Null, |&i| argument(i, 0)),
            "nth_value" => {
                let n = numeric(&argument(at, 1))
                    .filter(|&n| n >= 1.0 && n.fract() == 0.0)
                    .map(count)
                    .ok_or(AggregateError::Argument(
                        "second argument to nth_value must be a positive integer",
                    ))?;
                n.checked_sub(1)
                    .and_then(|n| frame_rows(call, p, rows, at).get(n).copied())
                    .map_or(Value::Null, |i| argument(i, 0))
            }
            _ => {
                if growing {
                    let (_, end) = frame_of(call, p, rows, at);
                    while running.stepped < end {
                        fold(&mut running.state, running.stepped)?;
                        running.stepped = running.stepped.saturating_add(1);
                    }
                    finalize(&call.name, running.state.as_ref())?
                } else {
                    let mut own = None;
                    let mut positions = frame_rows(call, p, rows, at);
                    // Of two values that compare equal, a sliding `min` or
                    // `max` returns the later row's, as sqlite does.
                    if call.frame.exclude.is_none() && matches!(call.name.as_str(), "min" | "max") {
                        positions.reverse();
                    }
                    for i in positions {
                        fold(&mut own, i)?;
                    }
                    finalize(&call.name, own.as_ref())?
                }
            }
        };
        if let Some(slot) = out.get_mut(row.saturating_sub(range.start)) {
            *slot = value;
        }
    }
    Ok(())
}

/// Reads every row of `source` and computes the plan's window functions
/// over them.
pub(super) fn materialize<C: Cursor + ?Sized>(
    plan: &WindowPlan,
    source: &mut C,
) -> Result<Vec<Vec<Value>>, ExecError> {
    let mut rows = Vec::new();
    let mut more = source.rewind()?;
    while more {
        rows.push(read_row(plan.width, source)?);
        more = source.next()?;
    }
    Ok(run(plan, rows)?)
}

fn read_row<C: Cursor + ?Sized>(width: usize, source: &mut C) -> Result<Vec<Value>, ExecError> {
    let mut row = Vec::with_capacity(width);
    for column in 0..width {
        row.push(source.column(column)?.unwrap_or(Value::Null));
    }
    Ok(row)
}

/// Inserts `rows` into `dest`, numbered in their order from `first + 1`.
pub(super) fn insert<C: Cursor + ?Sized>(
    rows: Vec<Vec<Value>>,
    first: usize,
    dest: &mut C,
) -> Result<(), ExecError> {
    for (at, row) in rows.into_iter().enumerate() {
        let at = first.saturating_add(at);
        let rowid = i64::try_from(at).unwrap_or(i64::MAX).saturating_add(1);
        if !dest.insert(rowid, row)? {
            return Err(ExecError::MalformedInstruction {
                opcode: "Window",
                reason: "cursor slot does not support insertion".to_string(),
            });
        }
    }
    Ok(())
}
