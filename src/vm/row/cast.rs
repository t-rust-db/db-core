//! `CAST` value conversion, distinct from column-affinity coercion
//! ([`super::affinity::apply_affinity`]): `CAST` converts every source
//! type to the target affinity's storage class, parses only the
//! *longest numeric prefix* of a string (`'123abc'` casts to `123`, not
//! left as text), and never errors -- an unconvertible source becomes
//! `0`, `0.0`, or an empty/verbatim string as the target demands. Ported
//! from sqlite-rs's `vdbe::cast` (`sqlite3VdbeMemCast`, ADR 0008).

use super::affinity::Affinity;
use super::coerce::coerce_text_to_numeric;
use crate::value::{format_real, Value};

/// Casts `value` to `target`'s storage class. `NULL` casts to `NULL`
/// under every target -- the one rule common to all five arms.
pub fn cast_to(value: &Value, target: Affinity) -> Value {
    if matches!(value, Value::Null) {
        return Value::Null;
    }
    match target {
        Affinity::Text => cast_to_text(value),
        Affinity::Blob => cast_to_blob(value),
        Affinity::Integer => cast_to_integer(value),
        Affinity::Real => cast_to_real(value),
        Affinity::Numeric => cast_to_numeric(value),
    }
}

/// `CAST(x AS TEXT)`: numbers render as their decimal text; a blob's
/// raw bytes are reinterpreted as text verbatim; text is unchanged.
fn cast_to_text(value: &Value) -> Value {
    match value {
        Value::Text(_) => value.clone(),
        Value::Integer(i) => Value::Text(i.to_string().into()),
        Value::Real(r) => Value::Text(format_real(*r).into()),
        Value::Blob(bytes) => Value::Text(String::from_utf8_lossy(bytes).into_owned().into()),
        Value::Null => Value::Null,
    }
}

/// `CAST(x AS BLOB)`: the mirror of [`cast_to_text`] -- anything that
/// isn't already a blob first renders to its text form, then that
/// text's raw bytes become the blob.
fn cast_to_blob(value: &Value) -> Value {
    match value {
        Value::Blob(_) => value.clone(),
        Value::Text(s) => Value::Blob(s.as_bytes().into()),
        Value::Integer(i) => Value::Blob(i.to_string().into_bytes().into()),
        Value::Real(r) => Value::Blob(format_real(*r).into_bytes().into()),
        Value::Null => Value::Null,
    }
}

/// `CAST(x AS INTEGER)`: a REAL truncates toward zero, saturating at
/// `i64::MIN`/`MAX` for out-of-range magnitudes -- Rust's `as i64` float
/// cast already saturates rather than invoking UB, so no extra clamping
/// is needed. Text/blob take the longest numeric prefix.
fn cast_to_integer(value: &Value) -> Value {
    match value {
        Value::Integer(_) => value.clone(),
        Value::Real(r) => Value::Integer(real_to_i64(*r)),
        Value::Text(s) => integer_from_numeric(coerce_text_to_numeric(s)),
        Value::Blob(bytes) => {
            integer_from_numeric(coerce_text_to_numeric(&String::from_utf8_lossy(bytes)))
        }
        Value::Null => Value::Null,
    }
}

fn integer_from_numeric(numeric: Value) -> Value {
    match numeric {
        Value::Integer(i) => Value::Integer(i),
        Value::Real(r) => Value::Integer(real_to_i64(r)),
        _ => Value::Integer(0), // unreachable: coerce_text_to_numeric only returns Integer/Real
    }
}

#[allow(clippy::cast_possible_truncation)]
fn real_to_i64(r: f64) -> i64 {
    r as i64
}

/// `CAST(x AS REAL)`: an INTEGER converts exactly. Text/blob take the
/// longest numeric prefix, same as [`cast_to_integer`], but always land
/// as a float.
fn cast_to_real(value: &Value) -> Value {
    match value {
        Value::Real(_) => value.clone(),
        #[allow(clippy::cast_precision_loss)]
        Value::Integer(i) => Value::Real(*i as f64),
        Value::Text(s) => real_from_numeric(coerce_text_to_numeric(s)),
        Value::Blob(bytes) => {
            real_from_numeric(coerce_text_to_numeric(&String::from_utf8_lossy(bytes)))
        }
        Value::Null => Value::Null,
    }
}

fn real_from_numeric(numeric: Value) -> Value {
    match numeric {
        Value::Real(r) => Value::Real(r),
        #[allow(clippy::cast_precision_loss)]
        Value::Integer(i) => Value::Real(i as f64),
        _ => Value::Real(0.0), // unreachable: coerce_text_to_numeric only returns Integer/Real
    }
}

/// `CAST(x AS NUMERIC)`: an already-numeric value (INTEGER or REAL)
/// passes through untouched. Text/blob take the longest numeric prefix
/// and, unlike [`cast_to_real`], DO get downgraded to INTEGER when the
/// parsed value has no fractional part -- SQLite's `applyNumericAffinity`
/// rule, applied only to the text->number conversion step, never to a
/// value that was already numeric.
pub(super) fn cast_to_numeric(value: &Value) -> Value {
    match value {
        Value::Integer(_) | Value::Real(_) => value.clone(),
        Value::Text(s) => downgrade_whole_reals(coerce_text_to_numeric(s)),
        Value::Blob(bytes) => {
            downgrade_whole_reals(coerce_text_to_numeric(&String::from_utf8_lossy(bytes)))
        }
        Value::Null => Value::Null,
    }
}

fn downgrade_whole_reals(numeric: Value) -> Value {
    match numeric {
        Value::Real(r) if r.fract() == 0.0 && r.is_finite() && in_i64_range(r) => {
            Value::Integer(real_to_i64(r))
        }
        other => other,
    }
}

/// Whether `r` falls within `i64`'s representable range -- guards the
/// `as i64` downgrade above.
fn in_i64_range(r: f64) -> bool {
    (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn cast_to_integer_matches_oracle_truth_table() {
        assert_eq!(
            cast_to(&text("apple"), Affinity::Integer),
            Value::Integer(0)
        );
        assert_eq!(
            cast_to(&text("123abc"), Affinity::Integer),
            Value::Integer(123)
        );
        assert_eq!(
            cast_to(&text("  42  "), Affinity::Integer),
            Value::Integer(42)
        );
        assert_eq!(cast_to(&Value::Null, Affinity::Integer), Value::Null);
        assert_eq!(
            cast_to(&Value::Real(3.9), Affinity::Integer),
            Value::Integer(3)
        );
        assert_eq!(
            cast_to(&Value::Real(-3.9), Affinity::Integer),
            Value::Integer(-3)
        );
        assert_eq!(
            cast_to(&Value::Blob(vec![0x41, 0x42].into()), Affinity::Integer),
            Value::Integer(0)
        );
        assert_eq!(
            cast_to(&Value::Real(1e300), Affinity::Integer),
            Value::Integer(i64::MAX)
        );
        assert_eq!(
            cast_to(&Value::Real(-1e300), Affinity::Integer),
            Value::Integer(i64::MIN)
        );
        assert_eq!(
            cast_to(&text("99999999999999999999"), Affinity::Integer),
            Value::Integer(i64::MAX)
        );
        assert_eq!(
            cast_to(&text("-99999999999999999999"), Affinity::Integer),
            Value::Integer(i64::MIN)
        );
        assert_eq!(
            cast_to(&Value::Blob(vec![0x34, 0x35].into()), Affinity::Integer),
            Value::Integer(45)
        );
    }

    #[test]
    fn cast_to_real_matches_oracle_truth_table() {
        assert_eq!(cast_to(&text("apple"), Affinity::Real), Value::Real(0.0));
        assert_eq!(cast_to(&text("3.5abc"), Affinity::Real), Value::Real(3.5));
        assert_eq!(
            cast_to(&Value::Integer(5), Affinity::Real),
            Value::Real(5.0)
        );
        assert_eq!(
            cast_to(&Value::Blob(vec![0x41, 0x42].into()), Affinity::Real),
            Value::Real(0.0)
        );
        assert_eq!(cast_to(&Value::Null, Affinity::Real), Value::Null);
    }

    #[test]
    fn cast_to_text_matches_oracle_truth_table() {
        assert_eq!(cast_to(&Value::Integer(5), Affinity::Text), text("5"));
        assert_eq!(cast_to(&Value::Real(5.5), Affinity::Text), text("5.5"));
        assert_eq!(
            cast_to(&Value::Blob(vec![0x41, 0x42].into()), Affinity::Text),
            text("AB")
        );
        assert_eq!(cast_to(&Value::Null, Affinity::Text), Value::Null);
    }

    #[test]
    fn cast_to_blob_matches_oracle_truth_table() {
        assert_eq!(
            cast_to(&text("abc"), Affinity::Blob),
            Value::Blob(b"abc".to_vec().into())
        );
        assert_eq!(
            cast_to(&Value::Integer(5), Affinity::Blob),
            Value::Blob(b"5".to_vec().into())
        );
        assert_eq!(cast_to(&Value::Null, Affinity::Blob), Value::Null);
    }

    #[test]
    fn cast_to_numeric_matches_oracle_truth_table() {
        assert_eq!(
            cast_to(&Value::Integer(5), Affinity::Numeric),
            Value::Integer(5)
        );
        assert_eq!(
            cast_to(&Value::Real(5.0), Affinity::Numeric),
            Value::Real(5.0)
        );
        assert_eq!(cast_to(&text("5.0"), Affinity::Numeric), Value::Integer(5));
        assert_eq!(cast_to(&text("5"), Affinity::Numeric), Value::Integer(5));
        assert_eq!(cast_to(&text("abc"), Affinity::Numeric), Value::Integer(0));
        assert_eq!(
            cast_to(&Value::Blob(vec![0x41, 0x42].into()), Affinity::Numeric),
            Value::Integer(0)
        );
        assert_eq!(cast_to(&Value::Null, Affinity::Numeric), Value::Null);
    }

    /// MC/DC vector (obligation `vm_row_cast_downgrade_whole_reals_930ffc0f`, `downgrade_whole_reals`'s
    /// decision `r.fract() == 0.0 && r.is_finite() && in_i64_range(r)`):
    /// baseline all three leaves true -- a whole, finite, in-range REAL
    /// downgrades to INTEGER.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cast_downgrade_whole_reals_930ffc0f__v1_whole_finite_in_range_downgrades() {
        assert_eq!(cast_to(&text("5.0"), Affinity::Numeric), Value::Integer(5));
    }

    /// MC/DC vector (obligation `vm_row_cast_downgrade_whole_reals_930ffc0f`): leaf A (`fract() == 0.0`)
    /// false -- a fractional REAL stays REAL. Independence pair for A
    /// against `mcdc__vm_row_cast_downgrade_whole_reals_930ffc0f__v1_whole_finite_in_range_downgrades`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cast_downgrade_whole_reals_930ffc0f__v2_fractional_real_stays_real() {
        assert_eq!(cast_to(&text("5.5"), Affinity::Numeric), Value::Real(5.5));
    }

    /// MC/DC vector (obligation `vm_row_cast_downgrade_whole_reals_930ffc0f`): leaf B (`is_finite()`)
    /// false -- an infinite REAL stays REAL (its `fract()` is NaN, so
    /// leaf A is collaterally false too, per IEEE-754: no infinite value
    /// is whole-valued). Exercises B's false branch alongside A's.
    /// `f64::MAX * 2.0` overflows to `f64::INFINITY` at parse time, since
    /// the custom numeric-prefix scanner delegates to `str::parse`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cast_downgrade_whole_reals_930ffc0f__v3_infinite_real_stays_real() {
        let doubled_max = format!("{}0", f64::MAX); // overflows f64::parse to +inf
        assert_eq!(
            cast_to(&text(&doubled_max), Affinity::Numeric),
            Value::Real(f64::INFINITY)
        );
    }

    /// MC/DC vector (obligation `vm_row_cast_downgrade_whole_reals_930ffc0f`): leaf C (`in_i64_range`)
    /// false, leaves A and B true -- a whole, finite REAL outside
    /// `i64`'s range stays REAL. Independence pair for C against
    /// `mcdc__vm_row_cast_downgrade_whole_reals_930ffc0f__v1_whole_finite_in_range_downgrades`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__vm_row_cast_downgrade_whole_reals_930ffc0f__v4_out_of_range_whole_real_stays_real() {
        assert_eq!(cast_to(&text("1e30"), Affinity::Numeric), Value::Real(1e30));
    }
}
