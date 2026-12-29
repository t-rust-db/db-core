//! Aggregate accumulator state for `AggStep`/`AggFinal` (db-core#62),
//! ported from sqlite-rs's `vdbe::aggregate`. **Single-group only** --
//! `GROUP BY` grouping itself lives in sqlite-rs's `hash_agg.rs`
//! (`HashAggOpen`/`HashAggStep`/`HashAggRewind`/`HashAggNext`), a
//! separate, larger mechanism not yet ported. This slice buys `SELECT
//! COUNT(*), SUM(x) FROM t`-shaped queries: one aggregate context per
//! `AggStep`/`AggFinal` slot, not one per group.
//!
//! `count`/`sum` were implemented first in sqlite-rs to prove the
//! opcode mechanism end-to-end; `avg`/`min`/`max` were added to the
//! same registry, ported here together since none adds real
//! complexity once `count`/`sum` exist.

use std::cmp::Ordering;

use super::coerce::coerce_text_to_numeric;
use super::compare::compare;
use crate::value::{Collation, Value};

/// Errors from stepping/finalizing an aggregate -- a minimal local
/// error type rather than porting sqlite-rs's full `functions::
/// FunctionError` registry (scalar functions are out of scope here,
/// db-core#18's own tracking scope).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AggregateError {
    /// No registered aggregate matches `name`.
    Unknown {
        /// The aggregate name that failed to resolve.
        name: String,
    },
    /// An all-integer `sum()` overflowed `i64` at some step (#892): sqlite3's
    /// `integer overflow`, even when later rows bring the total back in
    /// range. A REAL input after the overflow makes the sum REAL instead.
    IntegerOverflow,
    /// A window function's argument is out of its range, with sqlite3's
    /// message.
    Argument(&'static str),
}

impl std::fmt::Display for AggregateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Argument(message) => f.write_str(message),
            AggregateError::Unknown { name } => write!(f, "no such aggregate function: {name}"),
            AggregateError::IntegerOverflow => write!(f, "integer overflow"),
        }
    }
}

impl std::error::Error for AggregateError {}

/// `sum()`/`avg()`'s per-row argument, normalized to `Integer`/`Real`
/// (`None` for a missing/`NULL` arg, which the caller skips). As sqlite3
/// does, TEXT that is a number in full keeps that number's type; any other
/// TEXT, and every BLOB, adds its longest numeric prefix as a REAL.
fn numeric_arg(arg: Option<&Value>) -> Option<Value> {
    let approximate = |text: &str| match coerce_text_to_numeric(text) {
        #[allow(clippy::cast_precision_loss)]
        Value::Integer(i) => Value::Real(i as f64),
        other => other,
    };
    match arg {
        None | Some(Value::Null) => None,
        Some(v @ (Value::Integer(_) | Value::Real(_))) => Some(v.clone()),
        Some(Value::Text(s)) => {
            Some(crate::coerce::numeric_text(s).unwrap_or_else(|| approximate(s)))
        }
        Some(Value::Blob(b)) => Some(approximate(&String::from_utf8_lossy(b))),
    }
}

/// One aggregate's running accumulator state, addressed by `Vm`'s
/// aggregate-context slot table the same way a cursor is addressed by
/// its cursor-slot table -- a disjoint slot table keyed by an opcode
/// operand (`AggStep`/`AggFinal`'s `p1`).
#[derive(Debug, Clone, PartialEq)]
pub enum AggState {
    /// `count(x)` skips NULL args; `count(*)` (zero args) counts every
    /// row regardless of value.
    Count(i64),
    /// `sum(x)`: integer inputs accumulate exactly in `int_total` until
    /// a REAL input is seen, after which the whole running total moves
    /// to `real_total` -- mirrors SQLite's own `sum()` promotion rule
    /// (an all-integer sum stays exact; one REAL input makes the
    /// result REAL). An integer step that overflows `i64` moves the total
    /// to `real_total` too, but marks it `overflowed`: unless a REAL input
    /// follows, `finalize` reports sqlite3's `integer overflow` (#892).
    Sum {
        /// Exact running total while every input has been an integer.
        int_total: i128,
        /// Running total once promoted to REAL.
        real_total: f64,
        /// Whether a REAL input has been seen (running total lives in `real_total`).
        saw_real: bool,
        /// Whether any non-NULL input has been seen (`sum()` of no rows is NULL).
        saw_any: bool,
        /// Whether an integer step overflowed `i64` with no REAL input
        /// since -- the sum is then an `integer overflow` error.
        overflowed: bool,
    },
    /// `avg(x)`: same integer/real promotion as `Sum`, plus a row
    /// count so `finalize` can divide -- `avg()` is always REAL (or
    /// NULL on zero non-null rows), never an exact integer.
    Avg {
        /// Exact running total while every input has been an integer.
        int_total: i128,
        /// Running total once promoted to REAL.
        real_total: f64,
        /// Whether a REAL input has been seen (running total lives in `real_total`).
        saw_real: bool,
        /// Number of non-NULL rows seen, the divisor for `finalize`.
        count: i64,
    },
    /// `min(x)`/`max(x)`: the running extremum, compared under
    /// SQLite's type-ordering rules (NULL < INTEGER/REAL < TEXT <
    /// BLOB). NULL args are skipped, matching `count(x)`'s NULL
    /// handling.
    Min(Option<Value>),
    /// `max(x)`: see `Min` -- the same running extremum, keeping the
    /// largest value seen so far instead of the smallest.
    Max(Option<Value>),
    /// `group_concat(x[, sep])`/`string_agg(x, sep)`: the text joined so
    /// far, `None` until a non-NULL `x` is seen.
    Concat(Option<String>),
}

impl AggState {
    fn initial(name: &str) -> Result<Self, AggregateError> {
        match name.to_ascii_lowercase().as_str() {
            "count" => Ok(AggState::Count(0)),
            // `total` accumulates as `sum` does and differs in `finalize`.
            "sum" | "total" => Ok(AggState::Sum {
                int_total: 0,
                real_total: 0.0,
                saw_real: false,
                saw_any: false,
                overflowed: false,
            }),
            "avg" => Ok(AggState::Avg {
                int_total: 0,
                real_total: 0.0,
                saw_real: false,
                count: 0,
            }),
            "min" => Ok(AggState::Min(None)),
            "max" => Ok(AggState::Max(None)),
            "group_concat" | "string_agg" => Ok(AggState::Concat(None)),
            other => Err(AggregateError::Unknown {
                name: other.to_string(),
            }),
        }
    }
}

/// Whether stepping `arg` makes its row the one a plain column beside this
/// `min`/`max` is read from: a new extremum, or no extremum so far.
pub(super) fn takes_row(state: Option<&AggState>, arg: &Value, collation: Collation) -> bool {
    let (current, wanted) = match state {
        Some(AggState::Min(current)) => (current, Ordering::Less),
        Some(AggState::Max(current)) => (current, Ordering::Greater),
        _ => return true,
    };
    match current {
        None => true,
        Some(best) => !matches!(arg, Value::Null) && compare(arg, best, collation) == wanted,
    }
}

/// `AggStep`: folds `args` into `state` (creating a fresh accumulator
/// via `name` on the first call for this context), returning the
/// updated state. `name` is only consulted to build the *initial*
/// state. `collation` governs `min`/`max`'s comparison only -- every
/// other kind ignores it.
pub fn step(
    name: &str,
    state: Option<AggState>,
    args: &[Value],
    collation: Collation,
) -> Result<AggState, AggregateError> {
    let mut state = match state {
        Some(s) => s,
        None => AggState::initial(name)?,
    };
    match &mut state {
        AggState::Concat(joined) => match args.first() {
            None | Some(Value::Null) => {}
            Some(value) => {
                let text = crate::functions::as_text(value);
                match joined {
                    // The separator is the one on the row being appended.
                    Some(joined) => {
                        match args.get(1) {
                            None => joined.push(','),
                            Some(separator) => {
                                joined.push_str(&crate::functions::as_text(separator));
                            }
                        }
                        joined.push_str(&text);
                    }
                    None => *joined = Some(text),
                }
            }
        },
        AggState::Count(n) => {
            if args.first().is_none_or(|v| !matches!(v, Value::Null)) {
                *n = n.saturating_add(1);
            }
        }
        AggState::Sum {
            int_total,
            real_total,
            saw_real,
            saw_any,
            overflowed,
        } => match numeric_arg(args.first()) {
            None => {}
            Some(Value::Integer(i)) => {
                *saw_any = true;
                if *saw_real {
                    *real_total += i as f64;
                } else {
                    // `int_total` stays inside `i64` until a step overflows
                    // it; sqlite3 then keeps summing approximately and
                    // fails at the end unless a REAL input follows.
                    match i64::try_from(*int_total)
                        .ok()
                        .and_then(|t| t.checked_add(i))
                    {
                        Some(total) => *int_total = i128::from(total),
                        None => {
                            *real_total += *int_total as f64 + i as f64;
                            *int_total = 0;
                            *saw_real = true;
                            *overflowed = true;
                        }
                    }
                }
            }
            Some(Value::Real(r)) => {
                *saw_any = true;
                *overflowed = false;
                if !*saw_real {
                    *real_total += *int_total as f64;
                    *int_total = 0;
                    *saw_real = true;
                }
                *real_total += r;
            }
            Some(Value::Null | Value::Text(_) | Value::Blob(_)) => {}
        },
        AggState::Avg {
            int_total,
            real_total,
            saw_real,
            count,
        } => match numeric_arg(args.first()) {
            None => {}
            Some(Value::Integer(i)) => {
                *count = count.saturating_add(1);
                if *saw_real {
                    *real_total += i as f64;
                } else {
                    *int_total = int_total.saturating_add(i128::from(i));
                }
            }
            Some(Value::Real(r)) => {
                *count = count.saturating_add(1);
                if !*saw_real {
                    *real_total += *int_total as f64;
                    *int_total = 0;
                    *saw_real = true;
                }
                *real_total += r;
            }
            Some(Value::Null | Value::Text(_) | Value::Blob(_)) => {}
        },
        AggState::Min(current) => {
            if let Some(v) = args.first().filter(|v| !matches!(v, Value::Null)) {
                if current
                    .as_ref()
                    .is_none_or(|c| compare(v, c, collation) == Ordering::Less)
                {
                    *current = Some(v.clone());
                }
            }
        }
        AggState::Max(current) => {
            if let Some(v) = args.first().filter(|v| !matches!(v, Value::Null)) {
                if current
                    .as_ref()
                    .is_none_or(|c| compare(v, c, collation) == Ordering::Greater)
                {
                    *current = Some(v.clone());
                }
            }
        }
    }
    Ok(state)
}

/// `AggFinal`: produces the result for a context that has seen zero or
/// more `AggStep` calls. `state = None` means zero rows were
/// aggregated -- `count` finalizes to 0, everything else to NULL,
/// matching SQLite's own zero-row aggregate results.
pub fn finalize(name: &str, state: Option<&AggState>) -> Result<Value, AggregateError> {
    match state {
        None => match name.to_ascii_lowercase().as_str() {
            "count" => Ok(Value::Integer(0)),
            "sum" | "avg" | "min" | "max" | "group_concat" | "string_agg" => Ok(Value::Null),
            "total" => Ok(Value::Real(0.0)),
            other => Err(AggregateError::Unknown {
                name: other.to_string(),
            }),
        },
        Some(AggState::Count(n)) => Ok(Value::Integer(*n)),
        Some(AggState::Concat(joined)) => Ok(joined
            .as_deref()
            .map_or(Value::Null, |text| Value::Text(text.into()))),
        Some(AggState::Sum {
            int_total,
            real_total,
            saw_real,
            saw_any,
            overflowed,
        }) => {
            // `total()` is always REAL, 0.0 over no rows, and never overflows.
            if name.eq_ignore_ascii_case("total") {
                #[allow(clippy::cast_precision_loss)]
                let total = *real_total + *int_total as f64;
                return Ok(Value::Real(total));
            }
            if !saw_any {
                return Ok(Value::Null);
            }
            if *overflowed {
                return Err(AggregateError::IntegerOverflow);
            }
            #[allow(clippy::cast_precision_loss)]
            if *saw_real {
                Ok(Value::Real(*real_total + *int_total as f64))
            } else {
                i64::try_from(*int_total)
                    .map(Value::Integer)
                    .map_err(|_| AggregateError::IntegerOverflow)
            }
        }
        Some(AggState::Avg {
            int_total,
            real_total,
            saw_real,
            count,
        }) => {
            if *count == 0 {
                return Ok(Value::Null);
            }
            #[allow(clippy::cast_precision_loss)]
            let total = if *saw_real {
                *real_total + *int_total as f64
            } else {
                *int_total as f64
            };
            #[allow(clippy::cast_precision_loss)]
            Ok(Value::Real(total / *count as f64))
        }
        Some(AggState::Min(v)) | Some(AggState::Max(v)) => Ok(v.clone().unwrap_or(Value::Null)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_star_counts_every_row_regardless_of_args() {
        let mut state = None;
        for _ in 0..4 {
            state = Some(step("count", state, &[], Collation::Binary).unwrap());
        }
        assert_eq!(
            finalize("count", state.as_ref()).unwrap(),
            Value::Integer(4)
        );
    }

    #[test]
    fn count_x_skips_null_args() {
        let mut state = None;
        for v in [Value::Integer(1), Value::Null, Value::Integer(2)] {
            state = Some(step("count", state, &[v], Collation::Binary).unwrap());
        }
        assert_eq!(
            finalize("count", state.as_ref()).unwrap(),
            Value::Integer(2)
        );
    }

    #[test]
    fn count_with_zero_rows_finalizes_to_zero() {
        assert_eq!(finalize("count", None).unwrap(), Value::Integer(0));
    }

    /// sqlite3's `sum()` over `values` (#892): `Err` for its
    /// `integer overflow`.
    fn sum_of(values: &[Value]) -> Result<Value, AggregateError> {
        let mut state = None;
        for v in values {
            state = Some(step("sum", state, std::slice::from_ref(v), Collation::Binary).unwrap());
        }
        finalize("sum", state.as_ref())
    }

    #[test]
    fn sum_overflow_at_any_step_is_an_error_unless_a_real_follows() {
        let max = Value::Integer(i64::MAX);
        let min = Value::Integer(i64::MIN);
        let int = Value::Integer;
        // Overflow mid-sum is an error even though the total comes back.
        assert_eq!(
            sum_of(&[max.clone(), int(1), int(-5)]),
            Err(AggregateError::IntegerOverflow)
        );
        assert_eq!(
            sum_of(&[min.clone(), int(-1), int(5)]),
            Err(AggregateError::IntegerOverflow)
        );
        // A REAL after the overflow makes the sum REAL; one before it
        // means the integers never overflow.
        assert!(matches!(
            sum_of(&[max.clone(), int(1), Value::Real(1.5)]),
            Ok(Value::Real(_))
        ));
        assert!(matches!(
            sum_of(&[Value::Real(1.5), max.clone(), int(1)]),
            Ok(Value::Real(_))
        ));
        // Reaching the bounds exactly is fine.
        assert_eq!(sum_of(&[max.clone(), int(-1), int(1)]), Ok(max));
        assert_eq!(sum_of(&[int(1), min.clone(), int(-1)]), Ok(min));
    }

    #[test]
    fn sum_of_all_integers_stays_exact_integer() {
        let mut state = None;
        for v in [1i64, 2, 3] {
            state = Some(step("sum", state, &[Value::Integer(v)], Collation::Binary).unwrap());
        }
        assert_eq!(finalize("sum", state.as_ref()).unwrap(), Value::Integer(6));
    }

    #[test]
    fn sum_promotes_to_real_once_any_real_input_seen() {
        let mut state = None;
        state = Some(step("sum", state, &[Value::Integer(1)], Collation::Binary).unwrap());
        state = Some(step("sum", state, &[Value::Real(0.5)], Collation::Binary).unwrap());
        assert_eq!(finalize("sum", state.as_ref()).unwrap(), Value::Real(1.5));
    }

    #[test]
    fn sum_skips_null_and_finalizes_null_on_zero_rows() {
        assert_eq!(finalize("sum", None).unwrap(), Value::Null);
        let state = step("sum", None, &[Value::Null], Collation::Binary).unwrap();
        assert_eq!(finalize("sum", Some(&state)).unwrap(), Value::Null);
    }

    #[test]
    fn avg_of_integers_divides_to_real() {
        let mut state = None;
        for v in [1i64, 2, 3] {
            state = Some(step("avg", state, &[Value::Integer(v)], Collation::Binary).unwrap());
        }
        assert_eq!(finalize("avg", state.as_ref()).unwrap(), Value::Real(2.0));
    }

    #[test]
    fn avg_promotes_to_real_once_any_real_input_seen() {
        let mut state = None;
        state = Some(step("avg", state, &[Value::Integer(1)], Collation::Binary).unwrap());
        state = Some(step("avg", state, &[Value::Real(3.0)], Collation::Binary).unwrap());
        assert_eq!(finalize("avg", state.as_ref()).unwrap(), Value::Real(2.0));
    }

    #[test]
    fn avg_skips_null_and_finalizes_null_on_zero_rows() {
        assert_eq!(finalize("avg", None).unwrap(), Value::Null);
        let state = step("avg", None, &[Value::Null], Collation::Binary).unwrap();
        assert_eq!(finalize("avg", Some(&state)).unwrap(), Value::Null);
    }

    #[test]
    fn min_tracks_running_minimum_and_skips_null() {
        let mut state = None;
        for v in [
            Value::Integer(5),
            Value::Null,
            Value::Integer(2),
            Value::Integer(9),
        ] {
            state = Some(step("min", state, &[v], Collation::Binary).unwrap());
        }
        assert_eq!(finalize("min", state.as_ref()).unwrap(), Value::Integer(2));
    }

    #[test]
    fn max_tracks_running_maximum_and_skips_null() {
        let mut state = None;
        for v in [
            Value::Integer(5),
            Value::Null,
            Value::Integer(2),
            Value::Integer(9),
        ] {
            state = Some(step("max", state, &[v], Collation::Binary).unwrap());
        }
        assert_eq!(finalize("max", state.as_ref()).unwrap(), Value::Integer(9));
    }

    #[test]
    fn min_max_use_type_ordering_for_mixed_types() {
        let mut state = None;
        for v in [Value::Integer(1), Value::Text("a".into())] {
            state = Some(step("max", state, &[v], Collation::Binary).unwrap());
        }
        assert_eq!(
            finalize("max", state.as_ref()).unwrap(),
            Value::Text("a".into())
        );
    }

    /// `min`/`max` honour a non-BINARY collation -- ASCII binary order
    /// puts every uppercase letter before every lowercase one, so
    /// `{'B', 'a'}` distinguishes BINARY (`min` picks `'B'`) from
    /// NOCASE (`min` picks `'a'`).
    #[test]
    fn min_max_honour_the_given_collation() {
        let mut state = None;
        for v in [Value::Text("B".into()), Value::Text("a".into())] {
            state = Some(step("min", state, &[v], Collation::Binary).unwrap());
        }
        assert_eq!(
            finalize("min", state.as_ref()).unwrap(),
            Value::Text("B".into())
        );

        let mut state = None;
        for v in [Value::Text("B".into()), Value::Text("a".into())] {
            state = Some(step("min", state, &[v], Collation::NoCase).unwrap());
        }
        assert_eq!(
            finalize("min", state.as_ref()).unwrap(),
            Value::Text("a".into())
        );
    }

    #[test]
    fn min_max_with_zero_rows_finalizes_null() {
        assert_eq!(finalize("min", None).unwrap(), Value::Null);
        assert_eq!(finalize("max", None).unwrap(), Value::Null);
    }

    #[test]
    fn unknown_aggregate_name_errors() {
        assert!(matches!(
            step("median", None, &[Value::Integer(1)], Collation::Binary),
            Err(AggregateError::Unknown { .. })
        ));
    }
}
