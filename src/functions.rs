//! Scalar function set (db-core#64), ported from sqlite-rs's
//! `vdbe::functions` -- pure `fn(&[Value]) -> Result<Value,
//! FunctionError>` implementations plus a name+arity registry, backing
//! `Opcode::Function`. Crate-root, feature-free, no dependencies beyond
//! [`crate::value`]/[`crate::compare`]/[`crate::coerce`] (ADR 0011/#122,
//! mirroring [`crate::value`]'s own ADR 0010 hoist): `vm::row`
//! re-exports it today, and `vm::batch`/`vm::stream` can call
//! [`call`] directly once either needs scalar functions of its own.
//!
//! **First slice** (db-core#64): `abs`/`length`/`upper`/`lower`/
//! `coalesce`/`ifnull`/`nullif`/`typeof`.
//!
//! **Second slice** (db-core#68): `sign`/`zeroblob`/`iif`/scalar
//! `min`/`max`/`sqlite_version`/`round`/`hex`/`unhex`/`instr`/`quote`.
//!
//! **Third slice** (db-core#90): `substr`/`trim`/`ltrim`/`rtrim`/
//! `replace`, and `like`/`glob` with their recursive pattern matchers
//! (`like_match`/`glob_match`, exposed for reuse by the `LIKE`/`GLOB`
//! operators, not just the scalar functions). This closes the gap
//! against sqlite-rs's `vdbe::functions` entirely -- there is no
//! `printf`/date-time family in sqlite-rs's own registry to still
//! port. sqlite-rs's `vdbe::result`/`vdbe::arithmetic` (the other two
//! files db-core#90 named) needed no porting at all: every opcode
//! either backs already has a `super::vm` dispatch arm (`Integer`/
//! `Int64`/`Real`/`Blob`/`Null`/`Variable`/`String8`/`Copy`/
//! `MakeRecord`/`ResultRow`, and `Add`/`Subtract`/`Multiply`/`Divide`/
//! `Remainder`/`BitAnd`/`BitOr`/`ShiftLeft`/`ShiftRight`/`Concat`/
//! `Not`/`BitNot`).

// Every `args[n]` index below is provably in-bounds, as in sqlite-rs's
// `vdbe::functions`: `call()`'s registry match arms gate on exact arity
// before dispatching, so each function body only indexes positions its
// own arm guarantees are present.
#![allow(
    clippy::indexing_slicing,
    reason = "`call()` matches on exact arity before dispatching, so each body only indexes argument positions its arm guarantees"
)]

use std::cmp::Ordering;

use crate::compare::compare;
use crate::value::{len_to_i64, Collation, Value};

// sqlite3 built-ins by family (#651); each adds its own names to
// [`lookup`] through its own `lookup`.
#[cfg(feature = "vm-batch")]
pub(crate) mod date_trunc;
// `pub(crate)` for the column dialect's TIMESTAMP entry points and names
// (#1046): the engine rewrites calls to them and reads the column units.
pub(crate) mod datetime;
pub(crate) mod extension;
pub(crate) mod fp;
mod json;
mod math;
mod text;

pub use extension::register;

/// The ways a scalar function call can fail to evaluate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunctionError {
    /// No registered function matches `name` at the given `arity`.
    Unknown {
        /// The unrecognized function name.
        name: String,
        /// The argument count it was called with.
        arity: usize,
    },
    /// An arithmetic result overflowed `i64`.
    IntegerOverflow,
    /// A runtime error sqlite3 raises from the function itself, with its
    /// message (`malformed JSON`, ...) (#651).
    Sql(String),
    /// A string or blob would exceed [`MAX_LENGTH`] (sqlite3's
    /// `SQLITE_MAX_LENGTH`): "string or blob too big" (#659).
    TooBig,
}

impl std::fmt::Display for FunctionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FunctionError::Unknown { name, arity } => {
                write!(f, "unknown function {name} with {arity} argument(s)")
            }
            FunctionError::IntegerOverflow => write!(f, "integer overflow"),
            FunctionError::Sql(message) => write!(f, "{message}"),
            FunctionError::TooBig => write!(f, "string or blob too big"),
        }
    }
}

impl std::error::Error for FunctionError {}

/// Renders `v` the way `CAST(v AS TEXT)` would, for `length()` on
/// non-blob arguments -- an integer/real's *text* representation, not
/// its storage bytes.
pub(super) fn as_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => crate::value::format_real(*r),
        Value::Text(s) => s.to_string(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn value_f64(v: &Value) -> f64 {
    match v {
        Value::Integer(i) => *i as f64,
        Value::Real(r) => *r,
        Value::Text(s) => match crate::coerce::coerce_text_to_numeric(s) {
            Value::Integer(i) => i as f64,
            Value::Real(r) => r,
            _ => 0.0,
        },
        // A BLOB's bytes read as text (#946).
        Value::Blob(b) => value_f64(&Value::Text(String::from_utf8_lossy(b).into_owned().into())),
        Value::Null => 0.0,
    }
}

fn length(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(match &args[0] {
        Value::Null => Value::Null,
        Value::Blob(b) => Value::Integer(len_to_i64(b.len())),
        // sqlite3 counts the characters before the first NUL (#651). ASCII
        // text is one byte per character, so a 100 MB string is not walked
        // character by character (#877).
        Value::Text(s) => {
            let text = s
                .find('\0')
                .map_or(&**s, |nul| s.get(..nul).unwrap_or_default());
            let chars = if text.is_ascii() {
                text.len()
            } else {
                text.chars().count()
            };
            Value::Integer(len_to_i64(chars))
        }
        other => Value::Integer(len_to_i64(as_text(other).chars().count())),
    })
}

fn upper(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(match &args[0] {
        Value::Null => Value::Null,
        other => Value::Text(as_text(other).to_ascii_uppercase().into()),
    })
}

fn lower(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(match &args[0] {
        Value::Null => Value::Null,
        other => Value::Text(as_text(other).to_ascii_lowercase().into()),
    })
}

fn abs(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(match &args[0] {
        Value::Null => Value::Null,
        Value::Integer(i) => Value::Integer(i.checked_abs().ok_or(FunctionError::IntegerOverflow)?),
        Value::Real(r) => Value::Real(r.abs()),
        // Text/blob arguments always coerce through the REAL path --
        // even a clean integer-looking string like '5' yields REAL
        // 5.0, matching sqlite-rs's own oracle-verified behavior.
        other => Value::Real(value_f64(other).abs()),
    })
}

fn coalesce(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(args
        .iter()
        .find(|v| !matches!(v, Value::Null))
        .cloned()
        .unwrap_or(Value::Null))
}

fn nullif(args: &[Value]) -> Result<Value, FunctionError> {
    nullif_collated(args, Collation::Binary)
}

fn nullif_collated(args: &[Value], collation: Collation) -> Result<Value, FunctionError> {
    let (a, b) = (&args[0], &args[1]);
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return Ok(a.clone());
    }
    if compare(a, b, collation) == Ordering::Equal {
        Ok(Value::Null)
    } else {
        Ok(a.clone())
    }
}

fn typeof_fn(args: &[Value]) -> Result<Value, FunctionError> {
    let s = match &args[0] {
        Value::Null => "null",
        Value::Integer(_) => "integer",
        Value::Real(_) => "real",
        Value::Text(_) => "text",
        Value::Blob(_) => "blob",
    };
    Ok(Value::Text(s.to_string().into()))
}

fn sqlite_version(_args: &[Value]) -> Result<Value, FunctionError> {
    Ok(Value::Text("3.54.1".to_string().into()))
}

fn hex(args: &[Value]) -> Result<Value, FunctionError> {
    let bytes: Vec<u8> = match &args[0] {
        Value::Blob(b) => b.to_vec(),
        other => as_text(other).into_bytes(),
    };
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        out.push_str(&format!("{b:02X}"));
    }
    Ok(Value::Text(out.into()))
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c.saturating_sub(b'0')),
        b'a'..=b'f' => Some(c.saturating_sub(b'a').saturating_add(10)),
        b'A'..=b'F' => Some(c.saturating_sub(b'A').saturating_add(10)),
        _ => None,
    }
}

fn unhex(args: &[Value]) -> Result<Value, FunctionError> {
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let text = as_text(&args[0]);
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Ok(Value::Null);
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let (Some(hi), Some(lo)) = (hex_digit(pair[0]), hex_digit(pair[1])) else {
            return Ok(Value::Null);
        };
        out.push((hi << 4) | lo);
    }
    Ok(Value::Blob(out.into()))
}

/// Renders a blob the way `sqlite3`'s `quote()` does: `X'` + uppercase
/// hex + `'`.
fn format_blob(b: &[u8]) -> String {
    let mut s = String::with_capacity(3usize.saturating_add(b.len().saturating_mul(2)));
    s.push_str("X'");
    for byte in b {
        s.push_str(&format!("{byte:02X}"));
    }
    s.push('\'');
    s
}

fn sql_quote_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len().saturating_add(2));
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push('\'');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

fn quote(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(Value::Text(match &args[0] {
        Value::Null => "NULL".to_string().into(),
        Value::Integer(i) => i.to_string().into(),
        Value::Real(r) => crate::value::format_real(*r).into(),
        Value::Text(s) => sql_quote_text(s).into(),
        Value::Blob(b) => format_blob(b).into(),
    }))
}

fn scalar_min(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(extremum(args, false, Collation::Binary))
}

fn scalar_max(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(extremum(args, true, Collation::Binary))
}

/// The multi-argument `min`/`max`. Of equal values sqlite3 answers with the
/// last for `min` and the first for `max`.
fn extremum(args: &[Value], max: bool, collation: Collation) -> Value {
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Value::Null;
    }
    let mut best: Option<&Value> = None;
    for arg in args {
        let takes = best.is_none_or(|b| {
            let ordering = compare(arg, b, collation);
            if max {
                ordering == Ordering::Greater
            } else {
                ordering != Ordering::Greater
            }
        });
        if takes {
            best = Some(arg);
        }
    }
    best.cloned().unwrap_or(Value::Null)
}

/// [`call`] for the functions that compare their arguments, under the
/// collation the row codegen found on them.
#[cfg(feature = "vm-row")]
pub(crate) fn call_collated(
    name: &str,
    args: &[Value],
    collation: Collation,
) -> Result<Value, FunctionError> {
    match (name, args.len()) {
        ("nullif", 2) => nullif_collated(args, collation),
        ("min", n) if n > 1 => Ok(extremum(args, false, collation)),
        ("max", n) if n > 1 => Ok(extremum(args, true, collation)),
        _ => call(name, args),
    }
}

/// Half-away-from-zero rounding to `digits` decimal places, always
/// returning REAL (matches SQLite's `round()`, which never returns
/// INTEGER even for a whole-number result).
fn round_fn(args: &[Value]) -> Result<Value, FunctionError> {
    if matches!(args[0], Value::Null) || matches!(args.get(1), Some(Value::Null)) {
        return Ok(Value::Null);
    }
    let x = value_f64(&args[0]);
    let digits = args
        .get(1)
        .map_or(0, crate::coerce::cast_to_integer)
        .clamp(0, 30);
    // `digits` is clamped to 0..=30 above; an exact power of ten (#1002).
    let scale = crate::coerce::pow10(u32::try_from(digits).unwrap_or(0));
    let scaled = x * scale;
    let rounded = if scaled >= 0.0 {
        (scaled + 0.5).floor()
    } else {
        (scaled - 0.5).ceil()
    };
    Ok(Value::Real(rounded / scale))
}

fn sign(args: &[Value]) -> Result<Value, FunctionError> {
    // A number, or text that is one entirely; anything else is NULL.
    let n = match &args[0] {
        Value::Integer(i) => Some(*i as f64),
        Value::Real(r) => Some(*r),
        Value::Text(s) => crate::coerce::numeric_text(s).map(|v| value_f64(&v)),
        Value::Null | Value::Blob(_) => None,
    };
    Ok(n.map_or(Value::Null, |n| {
        Value::Integer(if n > 0.0 {
            1
        } else if n < 0.0 {
            -1
        } else {
            0
        })
    }))
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn instr(args: &[Value]) -> Result<Value, FunctionError> {
    if matches!(args[0], Value::Null) || matches!(args[1], Value::Null) {
        return Ok(Value::Null);
    }
    let pos = if let Value::Blob(hay) = &args[0] {
        match &args[1] {
            Value::Blob(b) => find_bytes(hay, b),
            other => find_bytes(hay, as_text(other).as_bytes()),
        }
    } else {
        let haystack = as_text(&args[0]);
        let needle = as_text(&args[1]);
        haystack
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(haystack.len()))
            .position(|i| haystack.get(i..).is_some_and(|h| h.starts_with(&needle)))
    };
    Ok(Value::Integer(
        pos.map_or(0, |p| len_to_i64(p).saturating_add(1)),
    ))
}

/// sqlite3's default `SQLITE_MAX_LENGTH`: the longest string or blob a
/// function builds. Past it the call is [`FunctionError::TooBig`], as in
/// sqlite3, never a huge allocation (#659).
pub const MAX_LENGTH: usize = 1_000_000_000;

/// `zeroblob(N)`: `N` zero bytes (fewer than 0 is 0); more than
/// [`MAX_LENGTH`] is "string or blob too big".
fn zeroblob(args: &[Value]) -> Result<Value, FunctionError> {
    let n = crate::coerce::cast_to_integer(&args[0]).max(0);
    let n = usize::try_from(n)
        .ok()
        .filter(|n| *n <= MAX_LENGTH)
        .ok_or(FunctionError::TooBig)?;
    Ok(Value::Blob(vec![0u8; n].into()))
}

/// `substr(x, y[, z])`: `y` (1-based, negative counts from the end)
/// selects the starting character/byte, `z` (defaulting to "the
/// rest") the count; a negative `z` extends backward from `y` instead
/// of forward. Operates on bytes for a BLOB argument, characters for
/// everything else (`CAST(x AS TEXT)` first).
#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
pub(super) fn substr(args: &[Value]) -> Result<Value, FunctionError> {
    if matches!(args[1], Value::Null) || args.get(2).is_some_and(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let mut p1 = crate::coerce::cast_to_integer(&args[1]);
    let (mut p2, neg_p2) = match args.get(2) {
        Some(z) => {
            let raw = crate::coerce::cast_to_integer(z);
            if raw < 0 {
                (raw.saturating_neg(), true)
            } else {
                (raw, false)
            }
        }
        None => (i64::MAX / 2, false),
    };

    let blob = match &args[0] {
        Value::Blob(b) => Some(b),
        _ => None,
    };
    let len: i64 = if let Some(b) = blob {
        len_to_i64(b.len())
    } else if p1 < 0 {
        len_to_i64(as_text(&args[0]).chars().count())
    } else {
        0
    };

    if p1 < 0 {
        p1 = p1.saturating_add(len);
        if p1 < 0 {
            p2 = p2.saturating_add(p1);
            if p2 < 0 {
                p2 = 0;
            }
            p1 = 0;
        }
    } else if p1 > 0 {
        p1 = p1.saturating_sub(1);
    } else if p2 > 0 {
        p2 = p2.saturating_sub(1);
    }

    if neg_p2 {
        p1 = p1.saturating_sub(p2);
        if p1 < 0 {
            p2 = p2.saturating_add(p1);
            p1 = 0;
        }
    }
    let p1 = p1.max(0) as usize;
    let p2 = p2.max(0) as usize;

    if let Some(b) = blob {
        let start = p1.min(b.len());
        let end = start.saturating_add(p2).min(b.len());
        Ok(Value::Blob(b[start..end].to_vec().into()))
    } else {
        let text = as_text(&args[0]);
        let out: String = text.chars().skip(p1).take(p2).collect();
        Ok(Value::Text(out.into()))
    }
}

/// `trim`/`ltrim`/`rtrim`'s second argument: the charset to strip,
/// defaulting to a single space.
fn trim_charset(args: &[Value]) -> String {
    args.get(1).map_or(" ".to_string(), as_text)
}

fn trim_fn(args: &[Value]) -> Result<Value, FunctionError> {
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let charset: Vec<char> = trim_charset(args).chars().collect();
    let s = as_text(&args[0]);
    Ok(Value::Text(
        s.trim_matches(|c| charset.contains(&c)).to_string().into(),
    ))
}

fn ltrim_fn(args: &[Value]) -> Result<Value, FunctionError> {
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let charset: Vec<char> = trim_charset(args).chars().collect();
    let s = as_text(&args[0]);
    Ok(Value::Text(
        s.trim_start_matches(|c| charset.contains(&c))
            .to_string()
            .into(),
    ))
}

fn rtrim_fn(args: &[Value]) -> Result<Value, FunctionError> {
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let charset: Vec<char> = trim_charset(args).chars().collect();
    let s = as_text(&args[0]);
    Ok(Value::Text(
        s.trim_end_matches(|c| charset.contains(&c))
            .to_string()
            .into(),
    ))
}

fn replace_fn(args: &[Value]) -> Result<Value, FunctionError> {
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let s = as_text(&args[0]);
    let from = as_text(&args[1]);
    let to = as_text(&args[2]);
    if from.is_empty() {
        return Ok(Value::Text(s.into()));
    }
    Ok(Value::Text(s.replace(&from, &to).into()))
}

/// SQLite `LIKE`: `%` matches any run of characters, `_` matches
/// exactly one, everything else (case-insensitively, ASCII-only)
/// matches itself -- or, if `escape` is set, `escape` followed by `%`/
/// `_`/`escape` matches that character literally. Exposed (not just
/// the `like()` scalar function) so codegen's `LIKE` operator can call
/// it directly without going through the function-call machinery.
pub fn like_match(text: &str, pattern: &str, escape: Option<char>) -> bool {
    let t: Vec<char> = text.chars().collect();
    wildcard_match(&t, &like_tokens(pattern, escape), Case::FoldAscii)
}

/// `LIKE` as DuckDB matches it: case-sensitive, `%` and `_` the only
/// wildcards (#679). The column engine's `LIKE`; its `ILIKE` lowercases
/// both sides first. sqlite3's [`like_match`] folds ASCII case instead.
pub fn like_match_exact(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    wildcard_match(&t, &like_tokens(pattern, None), Case::Exact)
}

/// SQLite `GLOB`: case-sensitive, `*` = any run, `?` = any one char,
/// `[...]`/`[^...]` character classes (with `-` ranges). Exposed for
/// the same reason as [`like_match`].
pub fn glob_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    wildcard_match(&t, &glob_tokens(pattern), Case::Exact)
}

/// sqlite3's `SQLITE_MAX_LIKE_PATTERN_LENGTH`: `like()`/`glob()` refuse a
/// longer pattern (in bytes) with [`PATTERN_TOO_COMPLEX`] (#871).
const MAX_LIKE_PATTERN_LENGTH: usize = 50_000;

/// sqlite3's message for a pattern over [`MAX_LIKE_PATTERN_LENGTH`].
const PATTERN_TOO_COMPLEX: &str = "LIKE or GLOB pattern too complex";

/// How a literal pattern character compares with a text character.
#[derive(Clone, Copy)]
enum Case {
    Exact,
    /// sqlite3's `LIKE`: ASCII letters match either case.
    FoldAscii,
}

/// One element of a compiled `LIKE`/`GLOB` pattern. Every kind but
/// `AnyRun` consumes exactly one text character, which is what lets
/// [`wildcard_match`] backtrack to the latest `AnyRun` only.
enum Token {
    /// `%` / `*`: any run of characters, including none.
    AnyRun,
    /// `_` / `?`: any one character.
    AnyOne,
    /// A literal (or escaped metacharacter).
    Char(char),
    /// `[...]` / `[^...]`: inclusive ranges (a single char is `(c, c)`).
    Class {
        negate: bool,
        ranges: Vec<(char, char)>,
    },
    /// An unterminated `[` or a trailing `ESCAPE`: matches nothing, so
    /// the pattern can't match.
    Never,
}

impl Token {
    fn matches(&self, c: char, case: Case) -> bool {
        match self {
            Token::AnyRun | Token::AnyOne => true,
            Token::Char(p) => match case {
                Case::Exact => *p == c,
                Case::FoldAscii => p.eq_ignore_ascii_case(&c),
            },
            Token::Class { negate, ranges } => {
                ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi) != *negate
            }
            Token::Never => false,
        }
    }
}

/// `pattern` as `LIKE` tokens: `escape` followed by any character is that
/// character literally; an `escape` with nothing after it matches nothing,
/// as in sqlite3's `patternCompare` (`'a\' LIKE 'a\' ESCAPE '\'` is 0).
fn like_tokens(pattern: &str, escape: Option<char>) -> Vec<Token> {
    let p: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while let Some(&c) = p.get(i) {
        let next = p.get(i.saturating_add(1)).copied();
        let (token, width) = match next {
            Some(literal) if Some(c) == escape => (Token::Char(literal), 2),
            None if Some(c) == escape => (Token::Never, 1),
            _ => match c {
                '%' => (Token::AnyRun, 1),
                '_' => (Token::AnyOne, 1),
                c => (Token::Char(c), 1),
            },
        };
        tokens.push(token);
        i = i.saturating_add(width);
    }
    tokens
}

/// `pattern` as `GLOB` tokens.
fn glob_tokens(pattern: &str) -> Vec<Token> {
    let p: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while let Some(&c) = p.get(i) {
        let (token, next) = match c {
            '*' => (Token::AnyRun, i.saturating_add(1)),
            '?' => (Token::AnyOne, i.saturating_add(1)),
            '[' => match glob_class(&p, i) {
                Some((token, next)) => (token, next),
                None => (Token::Never, p.len()),
            },
            c => (Token::Char(c), i.saturating_add(1)),
        };
        tokens.push(token);
        i = next;
    }
    tokens
}

/// Parses a `[...]`/`[^...]` class starting at `p[start]` (`p[start]
/// == '['`); returns the class and the index just past the `]`, or
/// `None` for an unterminated class.
fn glob_class(p: &[char], start: usize) -> Option<(Token, usize)> {
    let mut i = start.saturating_add(1);
    let negate = p.get(i) == Some(&'^');
    if negate {
        i = i.saturating_add(1);
    }
    let class_start = i;
    let mut ranges = Vec::new();
    loop {
        let c = *p.get(i)?;
        if c == ']' && i > class_start {
            return Some((Token::Class { negate, ranges }, i.saturating_add(1)));
        }
        match (p.get(i.saturating_add(1)), p.get(i.saturating_add(2))) {
            (Some('-'), Some(&hi)) if hi != ']' => {
                ranges.push((c, hi));
                i = i.saturating_add(3);
            }
            _ => {
                ranges.push((c, c));
                i = i.saturating_add(1);
            }
        }
    }
}

/// Matches `t` against compiled `tokens` without recursion (#871): on a
/// mismatch, retry from the most recent `AnyRun` with it absorbing one
/// more character. Only the latest `AnyRun` ever needs revisiting since
/// every other token consumes exactly one character, so this is
/// O(|t| * |tokens|) time and O(1) stack -- the recursive matcher it
/// replaces was exponential in the number of `%`s and overflowed the
/// stack on a long pattern.
fn wildcard_match(t: &[char], tokens: &[Token], case: Case) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    // (token index just past the latest `AnyRun`, text index it resumes at)
    let mut resume: Option<(usize, usize)> = None;
    loop {
        match tokens.get(pi) {
            Some(Token::AnyRun) => {
                pi = pi.saturating_add(1);
                resume = Some((pi, ti));
                continue;
            }
            Some(token) => {
                if let Some(&c) = t.get(ti) {
                    if token.matches(c, case) {
                        ti = ti.saturating_add(1);
                        pi = pi.saturating_add(1);
                        continue;
                    }
                }
            }
            None if ti == t.len() => return true,
            None => {}
        }
        match resume {
            Some((after_run, absorbed)) if absorbed < t.len() => {
                let absorbed = absorbed.saturating_add(1);
                resume = Some((after_run, absorbed));
                pi = after_run;
                ti = absorbed;
            }
            _ => return false,
        }
    }
}

/// `like(pattern, text[, escape])` -- note SQLite's argument order is
/// (pattern, text), the reverse of the `text LIKE pattern` syntax.
fn like_fn(args: &[Value]) -> Result<Value, FunctionError> {
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let pattern = as_text(&args[0]);
    if pattern.len() > MAX_LIKE_PATTERN_LENGTH {
        return Err(FunctionError::Sql(PATTERN_TOO_COMPLEX.into()));
    }
    let escape = match args.get(2) {
        Some(e) => {
            let e = as_text(e);
            let mut chars = e.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => {
                    return Err(FunctionError::Sql(
                        "ESCAPE expression must be a single character".into(),
                    ))
                }
            }
        }
        None => None,
    };
    let text = as_text(&args[1]);
    Ok(Value::Integer(i64::from(like_match(
        &text, &pattern, escape,
    ))))
}

/// `glob(pattern, text)` -- same reversed argument order as `like()`.
fn glob_fn(args: &[Value]) -> Result<Value, FunctionError> {
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let pattern = as_text(&args[0]);
    if pattern.len() > MAX_LIKE_PATTERN_LENGTH {
        return Err(FunctionError::Sql(PATTERN_TOO_COMPLEX.into()));
    }
    let text = as_text(&args[1]);
    Ok(Value::Integer(i64::from(glob_match(&text, &pattern))))
}

/// `iif(B1, V1, ..., [E])`/`if(...)`: the value after the first true
/// condition, else `E` (NULL without one). The row codegen compiles it
/// as the lazy `CASE` it is in sqlite3 (#651); this is the eager form.
fn iif(args: &[Value]) -> Result<Value, FunctionError> {
    let (pairs, rest) = args.as_chunks::<2>();
    for [cond, value] in pairs {
        if is_true(cond) {
            return Ok(value.clone());
        }
    }
    Ok(rest.first().cloned().unwrap_or(Value::Null))
}

/// Whether `v` is true as a condition: non-zero once read as a number,
/// a blob as the text of its bytes.
fn is_true(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Blob(b) => is_true(&Value::Text(String::from_utf8_lossy(b).as_ref().into())),
        Value::Integer(i) => *i != 0,
        Value::Real(r) => *r != 0.0,
        Value::Text(s) => match crate::coerce::coerce_text_to_numeric(s) {
            Value::Integer(i) => i != 0,
            Value::Real(r) => r != 0.0,
            _ => false,
        },
    }
}

/// Every overlapping 3-byte window of `text`'s UTF-8 bytes, in order.
/// Pure byte-level windowing, not grapheme- or even char-boundary-aware
/// -- deliberately: this matches how SQLite's own FTS trigram tokenizer
/// and tools like ripgrep/tgrep define a trigram, so an index built
/// from this stays comparable with theirs. `text` shorter than 3 bytes
/// yields no trigrams. Not a SQL scalar function (no caller needs one
/// yet) -- a shared primitive for a future trigram-accelerated `LIKE`/
/// `GLOB` index here, and for sqlite-rs's `sqlgrep` (t-rust-db/sqlite-rs#34).
pub fn trigrams(text: &str) -> impl Iterator<Item = [u8; 3]> + '_ {
    text.as_bytes().windows(3).filter_map(|w| w.try_into().ok())
}

/// Packs a trigram into an `i64` b-tree rowid key (big-endian byte
/// order, zero-extended) -- the natural key for a trigram->posting-list
/// table, whether that table lives in this crate's own future index or
/// in an external cache file (`sqlgrep`'s `trigrams` table,
/// t-rust-db/sqlite-rs#34).
pub fn trigram_key(t: [u8; 3]) -> i64 {
    i64::from(t[0]) << 16 | i64::from(t[1]) << 8 | i64::from(t[2])
}

/// The path of a column-dialect JSON call as DuckDB reads it: a path that
/// does not start with `$` is a key (`'a'` is `'$.a'`).
#[cfg(feature = "vm-batch")]
fn late_json_args(args: &[Value]) -> Option<[Value; 2]> {
    let [doc, path] = args else {
        return None;
    };
    if matches!(doc, Value::Null) || matches!(path, Value::Null) {
        return None;
    }
    let path = as_text(path);
    let path = if path.starts_with('$') {
        path.to_string()
    } else {
        format!("$.{path}")
    };
    Some([doc.clone(), Value::Text(path.into())])
}

/// The JSON text of the value at `args`' path, or `Err` for malformed JSON.
/// The row engine's subtyped extract goes through the SQL value, which
/// turns a boolean into `1`/`0`; `json_type` gives it back.
#[cfg(feature = "vm-batch")]
fn late_json_text(args: &[Value; 2]) -> Result<Value, FunctionError> {
    let text = call(JSON_EXTRACT_SUBTYPED, args)?;
    if let Ok(Value::Text(kind)) = call("json_type", args) {
        if matches!(&*kind, "true" | "false") {
            return Ok(Value::Text(kind));
        }
    }
    Ok(text)
}

/// The batch engine's `json_extract(text, path)` (#307, ADR 0018): as in
/// DuckDB (ADR 0030, #839) the JSON text of the value -- a string quoted,
/// a number or boolean as written, an object or array whole. The path
/// indexes arrays (`$.a[0]`, `$.a[#-1]`). Malformed JSON, a missing path
/// and a JSON `null` are `Value::Null`, not an error, per this module's
/// null-propagation convention (`substr`, `instr`). The row engine's
/// `json_extract` is sqlite3's ([`json`], #651).
#[cfg(feature = "vm-batch")]
pub(crate) fn late_json_extract(args: &[Value]) -> Result<Value, FunctionError> {
    Ok(late_json_args(args)
        .and_then(|a| late_json_text(&a).ok())
        .unwrap_or(Value::Null))
}

/// The batch engine's `json_extract_string(text, path)` and `->>`: the
/// value as text -- a string unquoted, a number or boolean as written, an
/// object or array whole; NULL for a missing path or a JSON `null` (#839).
#[cfg(feature = "vm-batch")]
pub(crate) fn late_json_extract_string(args: &[Value]) -> Result<Value, FunctionError> {
    let Some(args) = late_json_args(args) else {
        return Ok(Value::Null);
    };
    Ok(match late_json_text(&args) {
        Ok(Value::Text(t)) if t.starts_with('"') => {
            call("json_extract", &args).unwrap_or(Value::Null)
        }
        Ok(v) => v,
        Err(_) => Value::Null,
    })
}

/// `logfmt_extract(text, key)` -- late parse of a `key=value` line
/// (#307). A bare key (no `=value`) does not count as a match -- there
/// is no "present but valueless" `Value` to return; missing/malformed
/// input returns `Value::Null`.
fn logfmt_extract(args: &[Value]) -> Result<Value, FunctionError> {
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let text = as_text(&args[0]);
    let key = as_text(&args[1]);
    let found = crate::logfmt_scan::scan(&text).find_map(|(k, v)| if k == key { v } else { None });
    Ok(match found {
        Some(v) => Value::Text(v.to_string().into()),
        None => Value::Null,
    })
}

/// `regexp_extract(text, pattern, group)` -- capture-group extraction
/// from the first match of `pattern` in `text` (#307); `group` 0 is the
/// whole match. As in DuckDB (#679), no match, a group that did not take
/// part in the match and an out-of-range group give `''`; NULL comes only
/// from a NULL argument. A malformed pattern, or one using syntax outside
/// [`regex_lite`]'s subset, is an error (#929), never matched literally.
fn regexp_extract(args: &[Value]) -> Result<Value, FunctionError> {
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(Value::Null);
    }
    let text = as_text(&args[0]);
    let pattern = as_text(&args[1]);
    let group = crate::coerce::cast_to_integer(&args[2]);
    let Ok(group) = usize::try_from(group) else {
        return Ok(Value::Null);
    };
    let re = regex_lite::compile(&pattern)
        .map_err(|reason| FunctionError::Sql(format!("regexp_extract: {reason}")))?;
    let found = regex_lite::find(&re, &text).and_then(|m| m.group(group).map(|s| s.to_string()));
    Ok(Value::Text(found.unwrap_or_default().into()))
}

/// Why `pattern` can't be a `regexp_extract` pattern, if it can't (#929):
/// the column parser checks a literal pattern before the query reads any
/// row, as DuckDB does, so the error doesn't depend on the data.
#[cfg(feature = "parser-column")]
pub(crate) fn regexp_pattern_error(pattern: &str) -> Option<String> {
    regex_lite::compile(pattern)
        .err()
        .map(|reason| format!("regexp_extract: {reason}"))
}

/// A small hand-rolled regex subset for `regexp_extract` (#307): literal
/// characters, `.` (any char but `\n`, as in RE2), `*`/`+`/`?` quantifiers
/// on the preceding atom, `[...]`/`[^...]` character classes (with `-`
/// ranges, mirroring [`glob_class`]'s syntax), `\` to escape a
/// punctuation character, `^`/`$` anchoring the start/end of the text
/// (#929; RE2's default, not per line), and `(...)` capture groups
/// numbered by position of the opening paren (group 0 is the whole match).
/// ADR 0011 keeps `functions` dependency-free, so this is a matcher, not
/// the `regex` crate. Syntax outside the subset -- alternation, counted
/// repetition, letter escapes (`\d`, `\w`, `\n`, ...), `(?` groups, a
/// quantifier on a group, an anchor or nothing, lazy or doubled
/// quantifiers, escapes or `[:` inside a class -- is refused by
/// [`compile`] rather than read as literal characters (#929): DuckDB
/// supports it, so a literal reading is a wrong answer.
mod regex_lite {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Atom {
        Lit(char),
        Any,
        Class { negate: bool },
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Quant {
        One,
        Star,
        Plus,
        Opt,
    }

    #[derive(Debug, Clone)]
    enum ClassItem {
        Char(char),
        Range(char, char),
    }

    #[derive(Debug, Clone)]
    enum Node {
        Atom {
            atom: Atom,
            items: Vec<ClassItem>,
            quant: Quant,
        },
        /// `(`; `skip` is set for an optional group `(...)?` (#929): the
        /// node index just past its `)`, where matching resumes when the
        /// group is left out.
        GroupOpen {
            skip: Option<usize>,
        },
        GroupClose(usize),
        /// `^`: the start of the text.
        Start,
        /// `$`: the end of the text.
        End,
    }

    /// A compiled pattern: a flat node list plus the number of capture
    /// groups (excluding group 0, the whole match).
    pub struct Compiled {
        nodes: Vec<Node>,
        group_count: usize,
    }

    /// Compile `pattern`, or the reason it can't be: malformed syntax
    /// (unterminated class or group, unmatched `)`, trailing backslash) or
    /// syntax outside the subset (see the module docs, #929).
    pub fn compile(pattern: &str) -> Result<Compiled, String> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut nodes = Vec::new();
        let mut i = 0usize;
        let mut next_group = 1usize;
        let mut open_groups: Vec<(usize, usize)> = Vec::new();
        let overflow = || "pattern too long".to_string();
        while let Some(&c) = chars.get(i) {
            match c {
                '(' => {
                    if chars.get(i.saturating_add(1)) == Some(&'?') {
                        return Err("`(?` groups are not supported".into());
                    }
                    open_groups.push((next_group, nodes.len()));
                    nodes.push(Node::GroupOpen { skip: None });
                    next_group = next_group.checked_add(1).ok_or_else(overflow)?;
                    i = i.saturating_add(1);
                }
                ')' => {
                    let (idx, open_at) = open_groups.pop().ok_or("unmatched `)`")?;
                    nodes.push(Node::GroupClose(idx));
                    i = i.saturating_add(1);
                    // `(...)?` is an optional group; `*`, `+` on a group
                    // would need repeated captures, not in the subset.
                    if chars.get(i) == Some(&'?') {
                        i = i.saturating_add(1);
                        let after = nodes.len();
                        if let Some(Node::GroupOpen { skip }) = nodes.get_mut(open_at) {
                            *skip = Some(after);
                        }
                    }
                    no_quantifier(&chars, i, "a group")?;
                }
                '^' | '$' => {
                    nodes.push(if c == '^' { Node::Start } else { Node::End });
                    i = i.saturating_add(1);
                    no_quantifier(&chars, i, "an anchor")?;
                }
                '|' => return Err("alternation `|` is not supported".into()),
                '{' => return Err("counted repetition `{...}` is not supported".into()),
                '*' | '+' | '?' => {
                    return Err(format!(
                    "`{c}` has nothing to repeat (lazy and doubled quantifiers are not supported)"
                ))
                }
                '.' => {
                    i = i.saturating_add(1);
                    let quant = take_quant(&chars, &mut i);
                    nodes.push(Node::Atom {
                        atom: Atom::Any,
                        items: Vec::new(),
                        quant,
                    });
                }
                '[' => {
                    let (negate, items, next_i) = parse_class(&chars, i)?;
                    i = next_i;
                    let quant = take_quant(&chars, &mut i);
                    nodes.push(Node::Atom {
                        atom: Atom::Class { negate },
                        items,
                        quant,
                    });
                }
                '\\' => {
                    let c = *chars.get(i.saturating_add(1)).ok_or("trailing backslash")?;
                    if c.is_ascii_alphanumeric() {
                        return Err(format!("escape `\\{c}` is not supported"));
                    }
                    i = i.saturating_add(2);
                    let quant = take_quant(&chars, &mut i);
                    nodes.push(Node::Atom {
                        atom: Atom::Lit(c),
                        items: Vec::new(),
                        quant,
                    });
                }
                c => {
                    i = i.saturating_add(1);
                    let quant = take_quant(&chars, &mut i);
                    nodes.push(Node::Atom {
                        atom: Atom::Lit(c),
                        items: Vec::new(),
                        quant,
                    });
                }
            }
        }
        if !open_groups.is_empty() {
            return Err("missing `)`".into());
        }
        Ok(Compiled {
            nodes,
            group_count: next_group.saturating_sub(1),
        })
    }

    /// Refuses a quantifier at `chars[i]`, right after `what` (a group or
    /// an anchor), which the subset can't repeat.
    fn no_quantifier(chars: &[char], i: usize, what: &str) -> Result<(), String> {
        match chars.get(i) {
            Some(q @ ('*' | '+' | '?' | '{')) => {
                Err(format!("a quantifier `{q}` on {what} is not supported"))
            }
            _ => Ok(()),
        }
    }

    fn take_quant(chars: &[char], i: &mut usize) -> Quant {
        match chars.get(*i) {
            Some('*') => {
                *i = i.saturating_add(1);
                Quant::Star
            }
            Some('+') => {
                *i = i.saturating_add(1);
                Quant::Plus
            }
            Some('?') => {
                *i = i.saturating_add(1);
                Quant::Opt
            }
            _ => Quant::One,
        }
    }

    /// Parses a `[...]`/`[^...]` class starting at `chars[start]`
    /// (`chars[start] == '['`); returns `(negate, items, index just past
    /// the closing ']')`, or why it can't: unterminated, or an escape or
    /// `[:` inside it, which RE2 reads as a shorthand or a named class.
    fn parse_class(chars: &[char], start: usize) -> Result<(bool, Vec<ClassItem>, usize), String> {
        let mut i = start.saturating_add(1);
        let negate = chars.get(i) == Some(&'^');
        if negate {
            i = i.saturating_add(1);
        }
        let class_start = i;
        let mut items = Vec::new();
        loop {
            let c = *chars.get(i).ok_or("missing `]`")?;
            if c == ']' && i > class_start {
                return Ok((negate, items, i.saturating_add(1)));
            }
            if c == '\\' {
                return Err("an escape inside `[...]` is not supported".into());
            }
            if c == '[' && chars.get(i.saturating_add(1)) == Some(&':') {
                return Err("a named class `[:...:]` is not supported".into());
            }
            let hi = chars.get(i.saturating_add(2)).copied();
            if i.saturating_add(2) < chars.len()
                && chars.get(i.saturating_add(1)) == Some(&'-')
                && hi != Some(']')
            {
                items.push(ClassItem::Range(c, hi.unwrap_or(c)));
                i = i.saturating_add(3);
            } else {
                items.push(ClassItem::Char(c));
                i = i.saturating_add(1);
            }
        }
    }

    fn class_matches(items: &[ClassItem], negate: bool, c: char) -> bool {
        let hit = items.iter().any(|item| match item {
            ClassItem::Char(x) => *x == c,
            ClassItem::Range(lo, hi) => c >= *lo && c <= *hi,
        });
        hit != negate
    }

    fn atom_matches(atom: Atom, items: &[ClassItem], c: char) -> bool {
        match atom {
            Atom::Lit(x) => x == c,
            Atom::Any => c != '\n',
            Atom::Class { negate } => class_matches(items, negate, c),
        }
    }

    /// One match: the whole-match span plus each capture group's span
    /// (character offsets into the scanned text), 1-indexed by group
    /// number.
    pub struct Match {
        text: Vec<char>,
        whole: (usize, usize),
        groups: Vec<Option<(usize, usize)>>,
    }

    impl Match {
        /// Group 0 is the whole match; group N (1-based) is the Nth
        /// capture group, or `None` if it didn't participate or `group`
        /// is out of range.
        pub fn group(&self, n: usize) -> Option<String> {
            let span = if n == 0 {
                Some(self.whole)
            } else {
                *self.groups.get(n.checked_sub(1)?)?
            };
            span.map(|(s, e)| self.text[s..e].iter().collect())
        }
    }

    /// Find the first match of `re` anywhere in `text`, trying every
    /// start offset left to right (an unanchored search; a `^` node fails
    /// at every offset but 0).
    pub fn find(re: &Compiled, text: &str) -> Option<Match> {
        let chars: Vec<char> = text.chars().collect();
        for start in 0..=chars.len() {
            let mut groups = vec![None; re.group_count];
            let mut open: Vec<usize> = Vec::new();
            if let Some(end) = match_seq(&re.nodes, 0, &chars, start, &mut groups, &mut open) {
                return Some(Match {
                    text: chars,
                    whole: (start, end),
                    groups,
                });
            }
        }
        None
    }

    fn match_seq(
        nodes: &[Node],
        ni: usize,
        text: &[char],
        ti: usize,
        groups: &mut Vec<Option<(usize, usize)>>,
        open: &mut Vec<usize>,
    ) -> Option<usize> {
        let Some(node) = nodes.get(ni) else {
            return Some(ti);
        };
        match node {
            Node::GroupOpen { skip } => {
                open.push(ti);
                let r = match_seq(nodes, ni.saturating_add(1), text, ti, groups, open);
                if r.is_none() {
                    open.pop();
                }
                // An optional group is tried first (greedy), then left
                // out: its captures stay unset, so they extract as `''`.
                match (r, skip) {
                    (None, Some(after)) => match_seq(nodes, *after, text, ti, groups, open),
                    (r, _) => r,
                }
            }
            Node::Start if ti == 0 => {
                match_seq(nodes, ni.saturating_add(1), text, ti, groups, open)
            }
            Node::End if ti == text.len() => {
                match_seq(nodes, ni.saturating_add(1), text, ti, groups, open)
            }
            Node::Start | Node::End => None,
            Node::GroupClose(idx) => {
                let start = *open.last()?;
                open.pop();
                let slot = idx.checked_sub(1)?;
                let previous = groups.get(slot).copied().unwrap_or(None);
                if let Some(g) = groups.get_mut(slot) {
                    *g = Some((start, ti));
                }
                let r = match_seq(nodes, ni.saturating_add(1), text, ti, groups, open);
                if r.is_none() {
                    if let Some(g) = groups.get_mut(slot) {
                        *g = previous;
                    }
                    open.push(start);
                }
                r
            }
            Node::Atom { atom, items, quant } => match quant {
                Quant::One => {
                    let c = *text.get(ti)?;
                    if atom_matches(*atom, items, c) {
                        match_seq(
                            nodes,
                            ni.saturating_add(1),
                            text,
                            ti.saturating_add(1),
                            groups,
                            open,
                        )
                    } else {
                        None
                    }
                }
                Quant::Opt => try_repeat(nodes, ni, *atom, items, 0, 1, text, ti, groups, open),
                Quant::Star => try_repeat(
                    nodes,
                    ni,
                    *atom,
                    items,
                    0,
                    usize::MAX,
                    text,
                    ti,
                    groups,
                    open,
                ),
                Quant::Plus => try_repeat(
                    nodes,
                    ni,
                    *atom,
                    items,
                    1,
                    usize::MAX,
                    text,
                    ti,
                    groups,
                    open,
                ),
            },
        }
    }

    /// Greedy quantifier: collects every consecutive match of `atom`
    /// starting at `ti`, then backtracks from the longest run down to
    /// `min` repeats looking for one from which the rest of the pattern
    /// also matches.
    #[allow(clippy::too_many_arguments)]
    fn try_repeat(
        nodes: &[Node],
        ni: usize,
        atom: Atom,
        items: &[ClassItem],
        min: usize,
        max: usize,
        text: &[char],
        ti: usize,
        groups: &mut Vec<Option<(usize, usize)>>,
        open: &mut Vec<usize>,
    ) -> Option<usize> {
        let mut positions = vec![ti];
        let mut cur = ti;
        while positions.len().saturating_sub(1) < max
            && text.get(cur).is_some_and(|c| atom_matches(atom, items, *c))
        {
            cur = cur.saturating_add(1);
            positions.push(cur);
        }
        let last = positions.len().saturating_sub(1);
        if min > last {
            return None;
        }
        for k in (min..=last).rev() {
            if let Some(end) = match_seq(
                nodes,
                ni.saturating_add(1),
                text,
                positions[k],
                groups,
                open,
            ) {
                return Some(end);
            }
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn extract(pattern: &str, text: &str, group: usize) -> Option<String> {
            find(&compile(pattern).ok()?, text)?.group(group)
        }

        #[test]
        fn matches_literal_substring() {
            assert_eq!(extract("bc", "abcd", 0), Some("bc".to_string()));
        }

        #[test]
        fn dot_matches_any_char() {
            assert_eq!(extract("a.c", "xabcx", 0), Some("abc".to_string()));
        }

        #[test]
        fn star_matches_zero_or_more() {
            assert_eq!(extract("ab*c", "ac", 0), Some("ac".to_string()));
            assert_eq!(extract("ab*c", "abbbc", 0), Some("abbbc".to_string()));
        }

        #[test]
        fn plus_requires_at_least_one() {
            assert_eq!(extract("ab+c", "ac", 0), None);
            assert_eq!(extract("ab+c", "abc", 0), Some("abc".to_string()));
        }

        #[test]
        fn opt_matches_zero_or_one() {
            assert_eq!(extract("ab?c", "ac", 0), Some("ac".to_string()));
            assert_eq!(extract("ab?c", "abc", 0), Some("abc".to_string()));
        }

        #[test]
        fn char_class_and_range() {
            assert_eq!(
                extract("[0-9]+", "port 8080 ok", 0),
                Some("8080".to_string())
            );
            assert_eq!(extract("[^0-9]+", "8080abc", 0), Some("abc".to_string()));
        }

        #[test]
        fn capture_group_extracts_submatch() {
            assert_eq!(
                extract(r"duration=([0-9]+)ms", "duration=184ms", 1),
                Some("184".to_string())
            );
            assert_eq!(
                extract(r"duration=([0-9]+)ms", "duration=184ms", 0),
                Some("duration=184ms".to_string())
            );
        }

        #[test]
        fn no_match_returns_none() {
            assert_eq!(extract("xyz", "abc", 0), None);
        }

        #[test]
        fn escaped_metachar_is_literal() {
            assert_eq!(extract(r"a\.b", "a.b", 0), Some("a.b".to_string()));
            assert_eq!(extract(r"a\.b", "axb", 0), None);
        }

        #[test]
        fn unterminated_group_fails_to_compile() {
            assert_eq!(compile("(abc").err().as_deref(), Some("missing `)`"));
        }

        #[test]
        fn unterminated_class_fails_to_compile() {
            assert_eq!(compile("[abc").err().as_deref(), Some("missing `]`"));
        }

        /// MC/DC vector (obligation `functions_parse_class_ef4a98fa`, `parse_class`'s
        /// terminator check `chars[i] == ']' && i > class_start`): leaf A
        /// false (not a `]`) -- an ordinary class member, scanning
        /// continues.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_ef4a98fa__v1_non_bracket_continues() {
            assert_eq!(extract("[ab]", "xaz", 0), Some("a".to_string()));
        }

        /// MC/DC vector (obligation `functions_parse_class_ef4a98fa`): leaf A true, leaf B
        /// (past the class start) false -- a `]` as the very first class
        /// character is a literal member, not the terminator.
        /// Independence pair for B against `mcdc__functions_parse_class_ef4a98fa__
        /// v3_bracket_past_start_terminates`.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_ef4a98fa__v2_leading_bracket_is_literal_member() {
            assert_eq!(extract("[]a]", "x]z", 0), Some("]".to_string()));
        }

        /// MC/DC vector (obligation `functions_parse_class_ef4a98fa`): both leaves true --
        /// a `]` past the class start terminates the class. Independence
        /// pair for A against `mcdc__functions_parse_class_ef4a98fa__v1_non_bracket_
        /// continues`.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_ef4a98fa__v3_bracket_past_start_terminates() {
            assert_eq!(extract("[a]b", "xay", 0), None);
            assert_eq!(extract("[a]b", "xaby", 0), Some("ab".to_string()));
        }

        /// MC/DC vector (obligation `functions_parse_class_65753e42`, `parse_class`'s
        /// range-detection decision `i+2 < chars.len() && chars[i+1] ==
        /// '-' && chars[i+2] != ']'`, 3 conditions): all leaves true -- a
        /// real range like `a-z`.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_65753e42__v1_all_true_is_range() {
            assert_eq!(extract("[a-z]", "XmY", 0), Some("m".to_string()));
        }

        /// MC/DC vector (obligation `functions_parse_class_65753e42`): leaves A and B
        /// true, leaf C (`chars[i+2] != ']'`) false -- `-` immediately
        /// followed by the class terminator is not a range, so `-` is a
        /// literal member.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_65753e42__v2_dash_before_terminator_is_literal() {
            assert_eq!(extract("[a-]", "x-y", 0), Some("-".to_string()));
        }

        /// MC/DC vector (obligation `functions_parse_class_65753e42`): leaf A true, leaf B
        /// (`chars[i+1] == '-'`) false -- no dash follows, so it's a
        /// plain class member, not a range.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_65753e42__v3_no_dash_is_not_range() {
            assert_eq!(extract("[ab]", "xbz", 0), Some("b".to_string()));
        }

        /// MC/DC vector (obligation `functions_parse_class_65753e42`): leaf A
        /// (`i+2 < chars.len()`) false -- too close to the end of the
        /// class for a range, so treated as a literal member.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_65753e42__v4_too_short_for_range() {
            assert_eq!(extract("[a]", "xay", 0), Some("a".to_string()));
        }

        // MC/DC vectors (obligation `functions_parse_class_88962881`, #929):
        // `c == '[' && chars.get(i + 1) == Some(&':')` -- a named class.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_88962881__v1_named_class_is_refused() {
            assert!(compile("[[:alpha:]]").is_err());
        }

        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_88962881__v2_other_member_continues() {
            assert_eq!(extract("[a:]", "x:y", 0), Some(":".to_string()));
        }

        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_parse_class_88962881__v3_bracket_member_is_literal() {
            assert_eq!(extract("[[a]", "x[y", 0), Some("[".to_string()));
        }

        /// MC/DC vector (obligation `functions_try_repeat_d84b03c5`, `try_repeat`'s
        /// collection-loop decision `positions.len() - 1 < max &&
        /// text.get(cur).is_some_and(...)`): both leaves true -- under
        /// the repeat cap and the next character still matches, so
        /// collection continues.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_try_repeat_d84b03c5__v1_under_cap_and_matches_continues() {
            assert_eq!(extract("ab+c", "abbbc", 0), Some("abbbc".to_string()));
        }

        /// MC/DC vector (obligation `functions_try_repeat_d84b03c5`): leaf A true, leaf
        /// B false -- still under the cap, but the next character
        /// doesn't match the atom, so collection stops with zero
        /// repeats.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_try_repeat_d84b03c5__v2_under_cap_but_no_match_stops() {
            assert_eq!(extract("ab*c", "ac", 0), Some("ac".to_string()));
        }

        /// MC/DC vector (obligation `functions_try_repeat_d84b03c5`): leaf A false --
        /// the repeat cap is reached, so collection stops regardless of
        /// whether another character would have matched.
        #[test]
        #[allow(non_snake_case)]
        fn mcdc__functions_try_repeat_d84b03c5__v3_cap_reached_stops() {
            assert_eq!(extract("ab?c", "abc", 0), Some("abc".to_string()));
        }
    }
}

type ScalarFn = fn(&[Value]) -> Result<Value, FunctionError>;

/// A function that reads `'now'`, given as nanoseconds since the epoch.
type ScalarAtFn = fn(&[Value], i64) -> Result<Value, FunctionError>;

/// [`call`] with `'now'` fixed to `now_ns`, as the row VM calls every
/// function: one instant for the whole statement, as sqlite3 keeps it
/// (#651).
pub fn call_at(name: &str, args: &[Value], now_ns: i64) -> Result<Value, FunctionError> {
    match datetime::lookup_at(&name.to_ascii_lowercase(), args.len()) {
        Some(f) => f(args, now_ns),
        None => call(name, args),
    }
}

/// [`call`] for a JSON function whose arguments at the positions in
/// `json` carry sqlite3's JSON subtype, which the row codegen decides
/// (#651): `json_array(json('[1]'))` nests the array where
/// `json_array('[1]')` quotes the text.
#[cfg(feature = "vm-row")]
pub(crate) fn call_marked(
    name: &str,
    args: &[Value],
    json: &[usize],
) -> Result<Value, FunctionError> {
    json::call_marked(&name.to_ascii_lowercase(), args, json).unwrap_or_else(|| call(name, args))
}

/// The internal name the row codegen gives `json_extract(X, P)` when its
/// result feeds a JSON function: sqlite3's result there is JSON for an
/// object or array and a plain value otherwise, which this variant
/// returns as JSON text either way (#651). SQL cannot name it unquoted.
pub(crate) const JSON_EXTRACT_SUBTYPED: &str = "json_extract;subtype";

/// The internal name of `json_quote(X)` that keeps NULL as NULL, which
/// the row codegen wraps a plain value in where a JSON function's
/// argument is JSON on other rows (#651). SQL cannot name it unquoted.
pub(crate) const JSON_QUOTE_NULLABLE: &str = "json_quote;nullable";

/// Every scalar function `call` dispatches, by family, kept next to it
/// deliberately so the two can't drift apart -- adding a name here
/// without a matching arm in `call` (or vice versa) is a copy/paste error
/// away, not a silent divergence discovered later; a test checks every
/// name here is callable. A name not here is "no such function" when the
/// statement is prepared, as in sqlite3 (#651). A client-side completion popup
/// (t-rust-db/db-studio#46) consumes this instead of hand-maintaining
/// its own function-name list. Aggregate names (`COUNT`/`SUM`/...) and
/// window functions aren't included -- they're recognized by each
/// planner's own validator (e.g. `parser::column::is_known_agg_name`),
/// not this scalar registry.
pub const SCALAR_FUNCTION_NAMES: &[&str] = &[
    // Core (sqlite-rs #64/#68/#90, #307).
    "length",
    "upper",
    "lower",
    "abs",
    "coalesce",
    "ifnull",
    "nullif",
    "typeof",
    "sqlite_version",
    "hex",
    "unhex",
    "quote",
    "min",
    "max",
    "round",
    "sign",
    "instr",
    "zeroblob",
    "iif",
    "if",
    "substr",
    "trim",
    "ltrim",
    "rtrim",
    "replace",
    "like",
    "glob",
    "json_extract",
    "logfmt_extract",
    "regexp_extract",
    // Text and connection state (#651).
    "changes",
    "char",
    "concat",
    "concat_ws",
    "format",
    "last_insert_rowid",
    "likelihood",
    "likely",
    "octet_length",
    "printf",
    "random",
    "randomblob",
    "sqlite_compileoption_get",
    "sqlite_compileoption_used",
    "sqlite_offset",
    "sqlite_source_id",
    "substring",
    "total_changes",
    "unicode",
    "unistr",
    "unlikely",
    // Math (#651).
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atan2",
    "atanh",
    "ceil",
    "ceiling",
    "cos",
    "cosh",
    "degrees",
    "exp",
    "floor",
    "ln",
    "log",
    "log10",
    "log2",
    "mod",
    "pi",
    "pow",
    "power",
    "radians",
    "sin",
    "sinh",
    "sqrt",
    "tan",
    "tanh",
    "trunc",
    // Date and time (#651).
    "date",
    "datetime",
    "julianday",
    "strftime",
    "time",
    "timediff",
    "unixepoch",
    // JSON (#651).
    "json",
    "json_array",
    "json_array_length",
    "json_error_position",
    "json_insert",
    "json_object",
    "json_patch",
    "json_quote",
    "json_remove",
    "json_replace",
    "json_set",
    "json_type",
    "json_valid",
];

/// Dispatches `name(args)` by name and arity into this module's
/// registry, per `Opcode::Function`.
pub fn call(name: &str, args: &[Value]) -> Result<Value, FunctionError> {
    match lookup(name, args.len()) {
        Some(f) => f(args),
        None => Err(FunctionError::Unknown {
            name: name.to_string(),
            arity: args.len(),
        }),
    }
}

/// Whether [`call`] knows `name` at `arity`: codegen refuses an unknown
/// call up front, as sqlite3 does when it prepares the statement (#562).
pub fn exists(name: &str, arity: usize) -> bool {
    lookup(name, arity).is_some()
}

/// What sqlite3 says when it prepares a call to `name` with `arity`
/// arguments, if it refuses it (#562): `None` for a function [`call`]
/// implements at that arity.
pub fn prepare_error(name: &str, arity: usize) -> Option<String> {
    if exists(name, arity) {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let known = SCALAR_FUNCTION_NAMES.contains(&lower.as_str()) || extension::has_name(&lower);
    Some(if known {
        format!("wrong number of arguments to function {lower}()")
    } else {
        format!("no such function: {name}")
    })
}

/// The registry entry for `name` (any case) at `arity`.
fn lookup(name: &str, arity: usize) -> Option<ScalarFn> {
    let lower = name.to_ascii_lowercase();
    core_lookup(&lower, arity)
        .or_else(|| text::lookup(&lower, arity))
        .or_else(|| math::lookup(&lower, arity))
        .or_else(|| datetime::lookup(&lower, arity))
        .or_else(|| json::lookup(&lower, arity))
        .or_else(|| extension::lookup(&lower, arity))
}

/// The functions ported from sqlite-rs (#64, #68, #90) and #307's.
/// The numeric scalars the column dialect and batch VM take over the row
/// engine's kernels (#788), by name and arity: unlike `json_extract` and
/// friends, they accept any expression for an argument, an aggregate
/// included (`ROUND(SUM(x) / 100.0, 2)`). The parser's and the planner's
/// allow-lists both read this one table.
#[cfg(feature = "parser-column")]
pub(crate) const NUMERIC_SCALARS: [(&str, usize); 5] = [
    ("round", 1),
    ("round", 2),
    ("abs", 1),
    // Blob <-> text (#868): not numeric, but the same shape, any one
    // argument, an aggregate included (`hex(max(blob))`).
    ("hex", 1),
    ("unhex", 1),
];

/// Whether `name`/`arity` is one of [`NUMERIC_SCALARS`].
#[cfg(feature = "parser-column")]
pub(crate) fn is_numeric_scalar(name: &str, arity: usize) -> bool {
    NUMERIC_SCALARS
        .iter()
        .any(|(f, n)| f.eq_ignore_ascii_case(name) && *n == arity)
}

/// #948: `CAST(x AS <type>)` in the column dialect is rewritten to one of
/// these calls (a TIMESTAMP's casts are #1046's own), which the batch VM
/// answers on the value with DuckDB's rules (`vm::batch::cast`).
#[cfg(any(feature = "parser-column", feature = "vm-batch"))]
pub(crate) const CAST_VARCHAR_FN: &str = "__cast_varchar";
#[cfg(any(feature = "parser-column", feature = "vm-batch"))]
pub(crate) const CAST_INTEGER_FN: &str = "__cast_integer";
#[cfg(any(feature = "parser-column", feature = "vm-batch"))]
pub(crate) const CAST_BIGINT_FN: &str = "__cast_bigint";
#[cfg(any(feature = "parser-column", feature = "vm-batch"))]
pub(crate) const CAST_DOUBLE_FN: &str = "__cast_double";

/// The `__cast_*` call for the SQL type name `head` (its first word,
/// uppercase), if the column dialect casts to it (#948).
#[cfg(feature = "parser-column")]
pub(crate) fn column_cast_fn(head: &str) -> Option<&'static str> {
    Some(match head {
        "VARCHAR" | "TEXT" | "STRING" => CAST_VARCHAR_FN,
        "INTEGER" | "INT" | "INT4" | "INT32" => CAST_INTEGER_FN,
        "BIGINT" | "INT8" | "INT64" | "LONG" => CAST_BIGINT_FN,
        "DOUBLE" | "FLOAT8" => CAST_DOUBLE_FN,
        _ => return None,
    })
}

/// The scalar functions the column dialect's two allow-lists
/// (`parser::column::is_known_scalar_function` and
/// `codegen::batch::is_known_scalar_function`) accept, by name and arity,
/// on top of [`takes_any_expression`] and the map functions (#1046). One
/// table here so the two copies cannot drift; the `__`-prefixed names are
/// what the engine rewrites a user-facing call to once it knows a
/// TIMESTAMP column's units (#647, #1046) -- both spellings are listed,
/// as for `date_trunc`/`__date_trunc`.
#[cfg(feature = "parser-column")]
pub(crate) fn is_known_column_scalar(name: &str, arity: usize) -> bool {
    is_builtin_column_scalar(name, arity) || extension::exists(name, arity)
}

/// [`is_known_column_scalar`] without the registered extensions.
#[cfg(feature = "parser-column")]
fn is_builtin_column_scalar(name: &str, arity: usize) -> bool {
    match name.to_ascii_lowercase().as_str() {
        // #307/#651/#839: JSON, logfmt, regexp.
        "json_extract" | "json_extract_string" => arity == 2,
        "json_array_length" | "json_type" => arity == 1 || arity == 2,
        "json_valid" => arity == 1,
        "logfmt_extract" => arity == 2,
        "regexp_extract" => arity == 3,
        // #679: `x ILIKE p` parses as this call.
        "ilike" => arity == 2,
        // #647/#1046: date/time over a TIMESTAMP column, before and
        // after the engine's rewrite.
        "date_trunc" => arity == 2,
        "__date_trunc" => arity == 3,
        "date_part" => arity == 2,
        "__date_part" => arity == 3,
        "year" | "month" | "day" | "hour" | "minute" | "second" => arity == 1,
        "epoch" => arity == 1,
        "epoch_ms" => arity == 1,
        "__epoch" => arity == 2,
        "__epoch_ms" => arity == 2,
        "strftime" => arity == 2,
        "__strftime" => arity == 3,
        "__timestamp_text" | "__timestamp_date" => arity == 2,
        // #948: the casts the engine rewrites to, and `decode(blob)`.
        "__cast_varchar" | "__cast_integer" | "__cast_bigint" | "__cast_double" => arity == 1,
        "decode" => arity == 1,
        // #1046: the string family. `concat`/`concat_ws` take any type
        // (DuckDB's are variadic ANY); the rest take VARCHAR.
        "length" | "upper" | "lower" => arity == 1,
        "substr" | "substring" => arity == 2 || arity == 3,
        "trim" | "ltrim" | "rtrim" => arity == 1 || arity == 2,
        "replace" => arity == 3,
        "instr" => arity == 2,
        "concat" => arity >= 1,
        "concat_ws" => arity >= 2,
        // #1046: names only DuckDB has.
        "starts_with" | "contains" | "strpos" => arity == 2,
        "left" | "right" => arity == 2,
        "lpad" | "rpad" => arity == 2 || arity == 3,
        "split_part" => arity == 3,
        _ => takes_any_expression(name, arity),
    }
}

/// The column dialect's entry point for `name(args)` when it differs from
/// the shared sqlite3 one or exists only in the column dialect (ADR 0030,
/// #1046): `Some` with that answer, `None` to fall back to [`call`]. The
/// VM's `Opcode::Call` consults this before [`call`]; the row engine
/// never does, so its answers are unchanged.
#[cfg(feature = "vm-batch")]
pub(crate) fn call_column_dialect(
    name: &str,
    args: &[Value],
) -> Option<Result<Value, FunctionError>> {
    let lower = name.to_ascii_lowercase();
    let f = text::lookup_column(&lower, args.len())
        .or_else(|| datetime::lookup_column(&lower, args.len()))
        .or_else(|| (lower == date_trunc::DATE_TRUNC_FN).then_some(date_trunc::call as ScalarFn));
    f.map(|f| f(args))
}

/// What `parser::column` lowers `CASE` to (#725): `__select(cond, then,
/// else)`, one per `WHEN`, which the planner compiles to
/// `Opcode::Select`. Not a function a query can usefully name; it is
/// spelled so that no real one collides.
#[cfg(feature = "parser-column")]
pub(crate) const SELECT_FN: &str = "__select";

/// Whether `name`/`arity` is a branching scalar of the column dialect
/// (#725): the lowered `CASE`, `COALESCE` (two arguments or more) and
/// `IFNULL`. `NULLIF` is lowered to a `CASE` before anything asks.
#[cfg(feature = "parser-column")]
pub(crate) fn is_branch_scalar(name: &str, arity: usize) -> bool {
    match name.to_ascii_lowercase().as_str() {
        SELECT_FN => arity == 3,
        "coalesce" => arity >= 2,
        "ifnull" => arity == 2,
        _ => false,
    }
}

/// Whether the column dialect takes any expression, an aggregate included,
/// for each argument of `name`/`arity`: [`is_numeric_scalar`] and
/// [`is_branch_scalar`].
#[cfg(feature = "parser-column")]
pub(crate) fn takes_any_expression(name: &str, arity: usize) -> bool {
    is_numeric_scalar(name, arity) || is_branch_scalar(name, arity)
}

fn core_lookup(name: &str, arity: usize) -> Option<ScalarFn> {
    match (name, arity) {
        ("length", 1) => Some(length),
        ("upper", 1) => Some(upper),
        ("lower", 1) => Some(lower),
        ("abs", 1) => Some(abs),
        ("coalesce", n) if n >= 2 => Some(coalesce),
        ("ifnull", 2) => Some(coalesce),
        ("nullif", 2) => Some(nullif),
        ("typeof", 1) => Some(typeof_fn),
        ("sqlite_version", 0) => Some(sqlite_version),
        ("hex", 1) => Some(hex),
        ("unhex", 1) => Some(unhex),
        ("quote", 1) => Some(quote),
        ("min", n) if n >= 1 => Some(scalar_min),
        ("max", n) if n >= 1 => Some(scalar_max),
        ("round", 1 | 2) => Some(round_fn),
        ("sign", 1) => Some(sign),
        ("instr", 2) => Some(instr),
        ("zeroblob", 1) => Some(zeroblob),
        ("iif" | "if", n) if n >= 2 => Some(iif),
        ("substr", 2 | 3) => Some(substr),
        ("trim", 1 | 2) => Some(trim_fn),
        ("ltrim", 1 | 2) => Some(ltrim_fn),
        ("rtrim", 1 | 2) => Some(rtrim_fn),
        ("replace", 3) => Some(replace_fn),
        ("like", 2 | 3) => Some(like_fn),
        ("glob", 2) => Some(glob_fn),
        ("logfmt_extract", 2) => Some(logfmt_extract),
        ("regexp_extract", 3) => Some(regexp_extract),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(name: &str, args: &[Value]) -> Value {
        call(name, args).unwrap()
    }

    /// #679: the column engine's LIKE matches case exactly (DuckDB);
    /// sqlite3's `like_match` still folds ASCII case for the row engine.
    #[test]
    fn like_match_exact_is_case_sensitive() {
        assert!(like_match_exact("north", "north"));
        assert!(!like_match_exact("north", "NORTH"));
        assert!(like_match_exact("error", "err%"));
        assert!(!like_match_exact("Error", "err%"));
        assert!(
            like_match_exact("%_x", "%_x"),
            "wildcards also match themselves"
        );
        assert!(like_match_exact("abc", "a_c"));
        assert!(
            like_match("NORTH", "north", None),
            "sqlite's LIKE is unchanged"
        );
    }

    /// #679: `regexp_extract` gives '' for no match, a group that took no
    /// part, and an out-of-range group, as DuckDB does; NULL only for a
    /// NULL argument.
    #[test]
    fn regexp_extract_without_a_match_is_empty() {
        let t = |s: &str| Value::Text(s.to_string().into());
        let r = |s: &str, p: &str, g: i64| v("regexp_extract", &[t(s), t(p), Value::Integer(g)]);
        assert_eq!(r("ab", "(x)", 1), t(""));
        assert_eq!(r("ab", "a(x)?b", 1), t(""));
        assert_eq!(r("ab", "(a)", 5), t(""));
        assert_eq!(r("ab", "(a)(b)", 2), t("b"));
        assert_eq!(
            v(
                "regexp_extract",
                &[Value::Null, t("(a)"), Value::Integer(1)]
            ),
            Value::Null
        );
    }

    /// #929: `^` and `$` anchor the whole text, and `.` stops at a
    /// newline, as in RE2 (DuckDB 1.5.6's answers).
    #[test]
    fn regexp_extract_anchors_and_dot_follow_re2() {
        let t = |s: &str| Value::Text(s.to_string().into());
        let r = |s: &str, p: &str, g: i64| v("regexp_extract", &[t(s), t(p), Value::Integer(g)]);
        assert_eq!(r("north5", "^(.)", 1), t("n"));
        assert_eq!(r("north5", "(.)$", 1), t("5"));
        assert_eq!(r("north5", "^north5$", 0), t("north5"));
        assert_eq!(r("north5", "a$b", 0), t(""));
        assert_eq!(r("x\ny", "^y", 0), t(""));
        assert_eq!(r("x\ny", "x$", 0), t(""));
        assert_eq!(r("ab", "^$", 0), t(""));
        assert_eq!(r("a\nb", "a.b", 0), t(""));
        assert_eq!(r("a\nb", "a[^x]b", 0), t("a\nb"));
        assert_eq!(r("a.b", "a[.]b", 0), t("a.b"));
        assert_eq!(r("a]b", "[]]", 0), t("]"));
        assert_eq!(r("a.b", "a\\.b", 0), t("a.b"));
        assert_eq!(r("a}b", "}", 0), t("}"));
    }

    /// #929: `(...)?` is an optional group, tried first; left out, its
    /// captures extract as `''` (DuckDB 1.5.6's answers).
    #[test]
    fn regexp_extract_optional_group() {
        let t = |s: &str| Value::Text(s.to_string().into());
        let r = |s: &str, p: &str, g: i64| v("regexp_extract", &[t(s), t(p), Value::Integer(g)]);
        assert_eq!(r("axb", "a(x)?b", 1), t("x"));
        assert_eq!(r("axb", "a(x)?b", 0), t("axb"));
        assert_eq!(r("ab", "a(x(y))?b", 2), t(""));
        assert_eq!(r("axyb", "a(x(y))?b", 2), t("y"));
        assert_eq!(r("a=1 b", "a=([0-9]+)( b)?", 2), t(" b"));
        assert_eq!(r("a=1", "^a=([0-9]+)( b)?$", 1), t("1"));
        // Tried, then dropped when the rest fails: its capture is unset.
        assert_eq!(r("axc", "a(x)?xc", 1), t(""));
        assert_eq!(r("axc", "a(x)?xc", 0), t("axc"));
    }

    /// #929: syntax outside the subset, and a malformed pattern, is an
    /// error naming it -- never a literal reading, never NULL.
    #[test]
    fn regexp_extract_refuses_syntax_outside_the_subset() {
        let t = |s: &str| Value::Text(s.to_string().into());
        for (pattern, reason) in [
            ("(n|s)", "alternation `|`"),
            ("o{2}", "counted repetition"),
            ("\\d", "escape `\\d`"),
            ("\\n", "escape `\\n`"),
            ("(?:n)", "`(?` groups"),
            ("(ab)*", "on a group"),
            ("^*", "on an anchor"),
            ("*a", "nothing to repeat"),
            ("a**", "nothing to repeat"),
            ("a*?", "nothing to repeat"),
            ("[\\d]", "escape inside `[...]`"),
            ("[[:alpha:]]", "named class"),
            ("[ab", "missing `]`"),
            ("(ab", "missing `)`"),
            ("ab)", "unmatched `)`"),
            ("ab\\", "trailing backslash"),
        ] {
            let err = call(
                "regexp_extract",
                &[t("north5"), t(pattern), Value::Integer(0)],
            )
            .unwrap_err()
            .to_string();
            assert!(err.starts_with("regexp_extract: "), "{pattern}: {err}");
            assert!(err.contains(reason), "{pattern}: {err}");
        }
    }

    /// #651: `call_at` hands its instant to the date/time functions.
    #[test]
    fn call_at_fixes_now() {
        let t = |s: &str| Value::Text(s.to_string().into());
        assert_eq!(
            call_at("datetime", &[t("now")], 86_400_000_000_000).unwrap(),
            t("1970-01-02 00:00:00")
        );
        assert_eq!(call_at("upper", &[t("a")], 0).unwrap(), t("A"));
    }

    #[test]
    fn exists_matches_call_by_name_and_arity() {
        assert!(exists("UPPER", 1));
        assert!(!exists("upper", 2));
        assert!(!exists("nosuch", 0));
        assert!(exists("coalesce", 5));
    }

    #[test]
    fn prepare_error_refuses_unknown_names_and_arities_only() {
        assert_eq!(prepare_error("upper", 1), None);
        assert_eq!(prepare_error("random", 0), None);
        assert_eq!(prepare_error("PRINTF", 3), None);
        assert_eq!(
            prepare_error("nosuch", 1).as_deref(),
            Some("no such function: nosuch")
        );
        assert_eq!(
            prepare_error("GLOB", 1).as_deref(),
            Some("wrong number of arguments to function glob()")
        );
    }

    // functions_late_json_args_fa4ffcda (`late_json_args`):
    // `matches!(doc, Value::Null) || matches!(path, Value::Null)`.
    fn late_json(doc: Value, path: Value) -> Value {
        late_json_extract(&[doc, path]).unwrap()
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_late_json_args_fa4ffcda__v1_neither_argument_is_null() {
        let (doc, path) = (Value::Text(r#"{"a":1}"#.into()), Value::Text("$.a".into()));
        assert_eq!(late_json(doc, path), Value::Text("1".into()));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_late_json_args_fa4ffcda__v2_a_null_document_is_null() {
        assert_eq!(
            late_json(Value::Null, Value::Text("$.a".into())),
            Value::Null
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_late_json_args_fa4ffcda__v3_a_null_path_is_null() {
        assert_eq!(
            late_json(Value::Text(r#"{"a":1}"#.into()), Value::Null),
            Value::Null
        );
    }

    /// #839: the batch `json_extract` is DuckDB's -- JSON text, array
    /// paths, a bare key -- and `json_extract_string` is the unquoted text.
    #[test]
    fn late_json_extract_is_duckdbs() {
        let doc = r#"{"tags":["x","y"],"items":[{"v":1},{"v":2}],"n":1.5,"b":true,"z":null}"#;
        let args = |path: &str| [Value::Text(doc.into()), Value::Text(path.into())];
        let json = |path: &str| late_json_extract(&args(path)).unwrap();
        let string = |path: &str| late_json_extract_string(&args(path)).unwrap();
        let t = |s: &str| Value::Text(s.into());
        assert_eq!(json("$.tags[0]"), t(r#""x""#));
        assert_eq!(string("$.tags[0]"), t("x"));
        assert_eq!(json("$.tags[#-1]"), t(r#""y""#));
        assert_eq!(json("$.items[1].v"), t("2"));
        assert_eq!(string("$.items[1].v"), t("2"));
        assert_eq!(json("$.items[0]"), t(r#"{"v":1}"#));
        assert_eq!(string("$.items[0]"), t(r#"{"v":1}"#));
        assert_eq!(json("$.n"), t("1.5"));
        assert_eq!(string("$.b"), t("true"));
        assert_eq!(json("n"), t("1.5"));
        assert_eq!(json("$.tags[5]"), Value::Null);
        assert_eq!(json("$.missing"), Value::Null);
        assert_eq!(string("$.z"), Value::Null);
    }

    /// #656: `json_extract` over JSON nested past the parser's depth cap
    /// is NULL in the batch engine and `malformed JSON` in the row engine,
    /// as in sqlite3 -- not a stack overflow.
    #[test]
    fn json_extract_over_too_deep_nesting_is_null() {
        let deep = format!("{}1{}", "{\"a\":".repeat(100_000), "}".repeat(100_000));
        let args = [Value::Text(deep.into()), Value::Text("$.a".into())];
        assert_eq!(late_json_extract(&args), Ok(Value::Null));
        assert_eq!(
            call("json_extract", &args),
            Err(FunctionError::Sql("malformed JSON".to_string()))
        );
    }

    /// #651: one registry -- every listed name is callable at some arity,
    /// once, and an unlisted one is unknown when the statement prepares.
    #[test]
    fn every_listed_function_is_callable() {
        let mut seen = std::collections::HashSet::new();
        for name in SCALAR_FUNCTION_NAMES {
            assert!(seen.insert(*name), "{name} listed twice");
            assert!((0..=6).any(|n| exists(name, n)), "{name} is not callable");
        }
        assert_eq!(
            prepare_error("soundex", 1),
            Some("no such function: soundex".to_string())
        );
        assert_eq!(
            prepare_error("iif", 1),
            Some("wrong number of arguments to function iif()".to_string())
        );
        assert_eq!(prepare_error("IF", 3), None);
    }

    #[test]
    fn length_counts_chars_for_text_bytes_for_blob() {
        assert_eq!(
            v("length", &[Value::Text("héllo".to_string().into())]),
            Value::Integer(5)
        );
        assert_eq!(
            v("length", &[Value::Blob(vec![1, 2, 3].into())]),
            Value::Integer(3)
        );
        assert_eq!(v("length", &[Value::Null]), Value::Null);
        assert_eq!(v("length", &[Value::Integer(12345)]), Value::Integer(5));
    }

    #[test]
    fn upper_lower_are_ascii_only() {
        assert_eq!(
            v("upper", &[Value::Text("café".to_string().into())]),
            Value::Text("CAFé".to_string().into())
        );
        // ASCII-only: the non-ASCII É is untouched by lower().
        assert_eq!(
            v("lower", &[Value::Text("CAFÉ".to_string().into())]),
            Value::Text("cafÉ".to_string().into())
        );
        assert_eq!(
            v("upper", &[Value::Integer(5)]),
            Value::Text("5".to_string().into())
        );
        assert_eq!(v("upper", &[Value::Null]), Value::Null);
    }

    #[test]
    fn abs_handles_every_value_kind() {
        assert_eq!(v("abs", &[Value::Integer(-5)]), Value::Integer(5));
        assert_eq!(v("abs", &[Value::Real(-1.5)]), Value::Real(1.5));
        assert_eq!(
            v("abs", &[Value::Text("-5".to_string().into())]),
            Value::Real(5.0)
        );
        assert_eq!(v("abs", &[Value::Null]), Value::Null);
    }

    #[test]
    fn abs_overflow_errors_instead_of_wrapping() {
        assert_eq!(
            call("abs", &[Value::Integer(i64::MIN)]),
            Err(FunctionError::IntegerOverflow)
        );
    }

    #[test]
    fn coalesce_and_ifnull_are_the_null_propagation_exception() {
        assert_eq!(
            v("coalesce", &[Value::Null, Value::Null, Value::Integer(7)]),
            Value::Integer(7)
        );
        assert_eq!(v("coalesce", &[Value::Null, Value::Null]), Value::Null);
        assert_eq!(
            v("ifnull", &[Value::Null, Value::Integer(7)]),
            Value::Integer(7)
        );
        assert_eq!(
            v("ifnull", &[Value::Integer(1), Value::Integer(7)]),
            Value::Integer(1)
        );
    }

    #[test]
    fn nullif_returns_null_on_equal_else_first_arg() {
        assert_eq!(
            v("nullif", &[Value::Integer(1), Value::Integer(1)]),
            Value::Null
        );
        assert_eq!(
            v("nullif", &[Value::Integer(1), Value::Integer(2)]),
            Value::Integer(1)
        );
        assert_eq!(v("nullif", &[Value::Null, Value::Integer(2)]), Value::Null);
    }

    #[test]
    fn typeof_names_every_storage_class() {
        assert_eq!(
            v("typeof", &[Value::Null]),
            Value::Text("null".to_string().into())
        );
        assert_eq!(
            v("typeof", &[Value::Integer(1)]),
            Value::Text("integer".to_string().into())
        );
        assert_eq!(
            v("typeof", &[Value::Real(1.0)]),
            Value::Text("real".to_string().into())
        );
        assert_eq!(
            v("typeof", &[Value::Text(String::new().into())]),
            Value::Text("text".to_string().into())
        );
        assert_eq!(
            v("typeof", &[Value::Blob(Vec::new().into())]),
            Value::Text("blob".to_string().into())
        );
    }

    #[test]
    fn round_half_away_from_zero() {
        assert_eq!(v("round", &[Value::Real(2.5)]), Value::Real(3.0));
        assert_eq!(v("round", &[Value::Real(-2.5)]), Value::Real(-3.0));
    }

    #[test]
    fn round_clamps_digits_and_propagates_null_digits() {
        assert_eq!(v("round", &[Value::Real(1.5), Value::Null]), Value::Null);
        let Value::Real(r) = v("round", &[Value::Real(1.5), Value::Integer(40)]) else {
            panic!("expected real");
        };
        assert!((r - 1.5).abs() < 1e-9, "digits clamped to 30, got {r}");
    }

    #[test]
    fn min_max_scalar_null_propagates() {
        assert_eq!(
            v(
                "min",
                &[Value::Integer(3), Value::Integer(1), Value::Integer(2)]
            ),
            Value::Integer(1)
        );
        assert_eq!(v("min", &[Value::Integer(1), Value::Null]), Value::Null);
        assert_eq!(v("max", &[Value::Integer(1), Value::Null]), Value::Null);
    }

    #[test]
    fn quote_escapes_single_quotes_and_renders_blob_hex() {
        assert_eq!(
            v("quote", &[Value::Text("it's".to_string().into())]),
            Value::Text("'it''s'".to_string().into())
        );
        assert_eq!(
            v("quote", &[Value::Blob(vec![0x00, 0x11].into())]),
            Value::Text("X'0011'".to_string().into())
        );
        assert_eq!(
            v("quote", &[Value::Null]),
            Value::Text("NULL".to_string().into())
        );
    }

    #[test]
    fn hex_and_unhex_roundtrip() {
        assert_eq!(
            v("hex", &[Value::Text("AB".to_string().into())]),
            Value::Text("4142".to_string().into())
        );
        assert_eq!(
            v("hex", &[Value::Integer(5)]),
            Value::Text("35".to_string().into())
        );
        assert_eq!(
            v("unhex", &[Value::Text("4142".to_string().into())]),
            Value::Blob(vec![0x41, 0x42].into())
        );
        assert_eq!(
            v("unhex", &[Value::Text("xyz".to_string().into())]),
            Value::Null
        );
    }

    #[test]
    fn iif_and_typeof() {
        assert_eq!(
            v(
                "iif",
                &[
                    Value::Integer(1),
                    Value::Text("a".to_string().into()),
                    Value::Text("b".to_string().into())
                ]
            ),
            Value::Text("a".to_string().into())
        );
        assert_eq!(
            v("typeof", &[Value::Null]),
            Value::Text("null".to_string().into())
        );
    }

    #[test]
    fn iif_treats_real_zero_coerced_text_as_falsy() {
        assert_eq!(
            v(
                "iif",
                &[
                    Value::Text("0.0".to_string().into()),
                    Value::Text("a".to_string().into()),
                    Value::Text("b".to_string().into())
                ]
            ),
            Value::Text("b".to_string().into())
        );
    }

    #[test]
    fn zeroblob_past_max_length_is_too_big() {
        // #659: past `MAX_LENGTH` is an error, as in sqlite3, not a
        // clamped 1 GB allocation.
        for n in [i64::MAX, 1_000_000_001] {
            assert_eq!(
                call("zeroblob", &[Value::Integer(n)]),
                Err(FunctionError::TooBig)
            );
        }
        assert_eq!(FunctionError::TooBig.to_string(), "string or blob too big");
        assert_eq!(
            v("zeroblob", &[Value::Integer(3)]),
            Value::Blob(vec![0, 0, 0].into())
        );
        assert_eq!(
            v("zeroblob", &[Value::Integer(-1)]),
            Value::Blob(vec![].into())
        );
    }

    #[test]
    fn sign_reports_negative_zero_positive_and_propagates_null() {
        assert_eq!(v("sign", &[Value::Integer(-5)]), Value::Integer(-1));
        assert_eq!(v("sign", &[Value::Integer(0)]), Value::Integer(0));
        assert_eq!(v("sign", &[Value::Real(2.5)]), Value::Integer(1));
        assert_eq!(v("sign", &[Value::Null]), Value::Null);
    }

    #[test]
    fn instr_finds_substring_position_or_zero() {
        assert_eq!(
            v(
                "instr",
                &[
                    Value::Text("hello world".to_string().into()),
                    Value::Text("world".to_string().into())
                ]
            ),
            Value::Integer(7)
        );
        assert_eq!(
            v(
                "instr",
                &[
                    Value::Text("hello".to_string().into()),
                    Value::Text("xyz".to_string().into())
                ]
            ),
            Value::Integer(0)
        );
        assert_eq!(
            v(
                "instr",
                &[
                    Value::Blob(vec![1, 2, 3, 4].into()),
                    Value::Blob(vec![3, 4].into())
                ]
            ),
            Value::Integer(3)
        );
    }

    #[test]
    fn sqlite_version_returns_pinned_string() {
        assert_eq!(
            v("sqlite_version", &[]),
            Value::Text("3.54.1".to_string().into())
        );
    }

    /// MC/DC vector (obligation `functions_117`, `nullif`'s decision
    /// `matches!(a, Value::Null) || matches!(b, Value::Null)`): leaf A
    /// (`a` is NULL) true -- returns `a` (NULL) regardless of `b`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_nullif_collated_0e991c46__v1_lhs_null_returns_lhs() {
        assert_eq!(v("nullif", &[Value::Null, Value::Integer(1)]), Value::Null);
    }

    /// MC/DC vector (obligation `functions_117`): both leaves false --
    /// the equal-value comparison actually runs. Independence pair for A
    /// against `mcdc__functions_nullif_collated_0e991c46__v1_lhs_null_returns_lhs`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_nullif_collated_0e991c46__v2_neither_null_compares() {
        assert_eq!(
            v("nullif", &[Value::Integer(1), Value::Integer(1)]),
            Value::Null
        );
    }

    /// MC/DC vector (obligation `functions_117`): leaf B (`b` is NULL)
    /// true, leaf A false -- returns `a` unchanged. Independence pair for
    /// B against `mcdc__functions_nullif_collated_0e991c46__v2_neither_null_compares`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_nullif_collated_0e991c46__v3_rhs_null_returns_lhs() {
        assert_eq!(
            v("nullif", &[Value::Integer(1), Value::Null]),
            Value::Integer(1)
        );
    }

    /// MC/DC vector (obligation `functions_243`, `round_fn`'s decision
    /// `matches!(args[0], Value::Null) || matches!(args.get(1),
    /// Some(Value::Null))`): leaf A (`args[0]` is NULL) true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_round_fn_a3154251__v1_first_arg_null() {
        assert_eq!(v("round", &[Value::Null, Value::Integer(1)]), Value::Null);
    }

    /// MC/DC vector (obligation `functions_243`): both leaves false --
    /// rounding actually runs. Independence pair for A against
    /// `mcdc__functions_round_fn_a3154251__v1_first_arg_null`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_round_fn_a3154251__v2_neither_null_rounds() {
        assert_eq!(
            v("round", &[Value::Real(2.5), Value::Integer(0)]),
            Value::Real(3.0)
        );
    }

    /// MC/DC vector (obligation `functions_243`): leaf B (the optional
    /// second arg is present and NULL) true, leaf A false. Independence
    /// pair for B against `mcdc__functions_round_fn_a3154251__v2_neither_null_rounds`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_round_fn_a3154251__v3_second_arg_null() {
        assert_eq!(v("round", &[Value::Real(2.5), Value::Null]), Value::Null);
    }

    /// MC/DC vector (obligation `functions_286`, `instr`'s decision
    /// `matches!(args[0], Value::Null) || matches!(args[1],
    /// Value::Null)`): leaf A (`args[0]` is NULL) true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_instr_0d4e3e9a__v1_haystack_null() {
        assert_eq!(
            v("instr", &[Value::Null, Value::Text("a".to_string().into())]),
            Value::Null
        );
    }

    /// MC/DC vector (obligation `functions_286`): both leaves false --
    /// the search actually runs. Independence pair for A against
    /// `mcdc__functions_instr_0d4e3e9a__v1_haystack_null`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_instr_0d4e3e9a__v2_neither_null_searches() {
        assert_eq!(
            v(
                "instr",
                &[
                    Value::Text("hello".to_string().into()),
                    Value::Text("ell".to_string().into())
                ]
            ),
            Value::Integer(2)
        );
    }

    /// MC/DC vector (obligation `functions_286`): leaf B (`args[1]` is
    /// NULL) true, leaf A false. Independence pair for B against
    /// `mcdc__functions_instr_0d4e3e9a__v2_neither_null_searches`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_instr_0d4e3e9a__v3_needle_null() {
        assert_eq!(
            v(
                "instr",
                &[Value::Text("hello".to_string().into()), Value::Null]
            ),
            Value::Null
        );
    }

    #[test]
    fn unknown_function_or_arity_errors() {
        assert_eq!(
            call("median", &[Value::Integer(1)]),
            Err(FunctionError::Unknown {
                name: "median".to_string(),
                arity: 1
            })
        );
        assert_eq!(
            call("length", &[]),
            Err(FunctionError::Unknown {
                name: "length".to_string(),
                arity: 0
            })
        );
    }

    #[test]
    fn substr_negative_and_zero_index_rules() {
        assert_eq!(
            v(
                "substr",
                &[Value::Text("hello".to_string().into()), Value::Integer(-3)]
            ),
            Value::Text("llo".to_string().into())
        );
        assert_eq!(
            v(
                "substr",
                &[Value::Text("hello".to_string().into()), Value::Integer(0)]
            ),
            Value::Text("hello".to_string().into())
        );
        assert_eq!(
            v(
                "substr",
                &[
                    Value::Text("hello".to_string().into()),
                    Value::Integer(2),
                    Value::Integer(-1)
                ]
            ),
            Value::Text("h".to_string().into())
        );
        assert_eq!(
            v(
                "substr",
                &[
                    Value::Text("hello".to_string().into()),
                    Value::Integer(-100),
                    Value::Integer(2)
                ]
            ),
            Value::Text(String::new().into())
        );
        assert_eq!(v("substr", &[Value::Null, Value::Integer(1)]), Value::Null);
    }

    #[test]
    fn substr_operates_on_bytes_for_a_blob() {
        assert_eq!(
            v(
                "substr",
                &[
                    Value::Blob(vec![1, 2, 3, 4, 5].into()),
                    Value::Integer(2),
                    Value::Integer(2)
                ]
            ),
            Value::Blob(vec![2, 3].into())
        );
    }

    #[test]
    fn trim_ltrim_rtrim_default_to_whitespace_or_use_given_charset() {
        assert_eq!(
            v("trim", &[Value::Text("  hi  ".to_string().into())]),
            Value::Text("hi".to_string().into())
        );
        assert_eq!(
            v("ltrim", &[Value::Text("  hi  ".to_string().into())]),
            Value::Text("hi  ".to_string().into())
        );
        assert_eq!(
            v("rtrim", &[Value::Text("  hi  ".to_string().into())]),
            Value::Text("  hi".to_string().into())
        );
        assert_eq!(
            v(
                "trim",
                &[
                    Value::Text("xxhixx".to_string().into()),
                    Value::Text("x".to_string().into())
                ]
            ),
            Value::Text("hi".to_string().into())
        );
        assert_eq!(v("trim", &[Value::Null]), Value::Null);
    }

    #[test]
    fn replace_substitutes_all_occurrences_and_handles_empty_from() {
        assert_eq!(
            v(
                "replace",
                &[
                    Value::Text("banana".to_string().into()),
                    Value::Text("a".to_string().into()),
                    Value::Text("o".to_string().into())
                ]
            ),
            Value::Text("bonono".to_string().into())
        );
        assert_eq!(
            v(
                "replace",
                &[
                    Value::Text("hi".to_string().into()),
                    Value::Text(String::new().into()),
                    Value::Text("x".to_string().into())
                ]
            ),
            Value::Text("hi".to_string().into())
        );
        assert_eq!(
            v(
                "replace",
                &[
                    Value::Null,
                    Value::Text("a".to_string().into()),
                    Value::Null
                ]
            ),
            Value::Null
        );
    }

    #[test]
    fn like_and_glob_match_oracle_semantics() {
        let t = |s: &str| Value::Text(s.to_string().into());
        // LIKE is ASCII case-insensitive; GLOB is case-sensitive.
        assert_eq!(v("like", &[t("abc"), t("ABC")]), Value::Integer(1));
        assert_eq!(v("glob", &[t("abc"), t("ABC")]), Value::Integer(0));
        assert_eq!(v("like", &[t("a%b"), t("axxb")]), Value::Integer(1));
        // ESCAPE makes the following wildcard literal.
        assert_eq!(
            v("like", &[t("a\\%b"), t("a%b"), t("\\")]),
            Value::Integer(1)
        );
        // A trailing escape matches nothing, as in sqlite3 (#871).
        assert_eq!(v("like", &[t("a\\"), t("a\\"), t("\\")]), Value::Integer(0));
        // GLOB character classes, including negation.
        assert_eq!(v("glob", &[t("a[^b]c"), t("abc")]), Value::Integer(0));
        assert_eq!(v("glob", &[t("a[^b]c"), t("axc")]), Value::Integer(1));
        assert_eq!(v("glob", &[t("a?c"), t("abc")]), Value::Integer(1));
        assert_eq!(v("like", &[t("x"), Value::Null]), Value::Null);
    }

    #[test]
    fn like_match_and_glob_match_are_directly_callable() {
        assert!(like_match("abc", "a%c", None));
        assert!(like_match("abc", "a_c", None));
        assert!(!like_match("abcd", "a_c", None));
        assert!(glob_match("abc", "a*c"));
        assert!(!glob_match("ABC", "abc"));
    }

    /// #871: sqlite3's limits on `like()`/`glob()` (the row engine's
    /// `LIKE`/`GLOB` operators compile to them).
    #[test]
    fn like_and_glob_reject_what_sqlite3_rejects() {
        let t = |s: &str| Value::Text(s.into());
        let too_complex = Err(FunctionError::Sql(PATTERN_TOO_COMPLEX.into()));
        let long = "%".repeat(MAX_LIKE_PATTERN_LENGTH + 1);
        assert_eq!(call("like", &[t(&long), t("a")]), too_complex);
        assert_eq!(call("glob", &[t(&long), t("a")]), too_complex);
        // The limit counts bytes, as sqlite3 does: 25,001 two-byte chars.
        assert_eq!(call("like", &[t(&"é".repeat(25_001)), t("a")]), too_complex);
        let at_limit = "%".repeat(MAX_LIKE_PATTERN_LENGTH);
        assert_eq!(call("like", &[t(&at_limit), t("a")]), Ok(Value::Integer(1)));

        let bad_escape = Err(FunctionError::Sql(
            "ESCAPE expression must be a single character".into(),
        ));
        assert_eq!(call("like", &[t("a"), t("a"), t("xy")]), bad_escape);
        assert_eq!(call("like", &[t("a"), t("a"), t("")]), bad_escape);
        assert_eq!(
            call("like", &[t("a"), t("a"), t("é")]),
            Ok(Value::Integer(1)),
            "one multi-byte character is a valid escape"
        );
    }

    #[test]
    fn glob_range_class_matches_inclusive_bounds() {
        assert!(glob_match("m", "[a-z]"));
        assert!(!glob_match("M", "[a-z]"));
        assert!(glob_match("5", "[0-9]"));
    }

    /// MC/DC vector (obligation `functions_substr_3985c4c8`, `substr`'s decision
    /// `matches!(args[1], Value::Null) || args.get(2).is_some_and(|v|
    /// matches!(v, Value::Null))`): leaf A (`y` is NULL) true -- returns
    /// NULL regardless of `z`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_substr_3985c4c8__v1_y_null_returns_null() {
        assert_eq!(
            v(
                "substr",
                &[Value::Text("abc".to_string().into()), Value::Null]
            ),
            Value::Null
        );
    }

    /// MC/DC vector (obligation `functions_substr_3985c4c8`): leaf A false, leaf B
    /// (`z` is NULL) true -- also returns NULL. Independence pair for B
    /// against `mcdc__functions_substr_3985c4c8__v3_neither_null_extracts`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_substr_3985c4c8__v2_z_null_returns_null() {
        assert_eq!(
            v(
                "substr",
                &[
                    Value::Text("abc".to_string().into()),
                    Value::Integer(1),
                    Value::Null
                ]
            ),
            Value::Null
        );
    }

    /// MC/DC vector (obligation `functions_substr_3985c4c8`): both leaves false --
    /// substr actually runs. Independence pair for A against
    /// `mcdc__functions_substr_3985c4c8__v1_y_null_returns_null`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_substr_3985c4c8__v3_neither_null_extracts() {
        assert_eq!(
            v(
                "substr",
                &[Value::Text("abc".to_string().into()), Value::Integer(1)]
            ),
            Value::Text("abc".to_string().into())
        );
    }

    /// MC/DC vector (obligation `functions_glob_class_ef4a98fa`, `glob_class`'s
    /// terminator decision `p[i] == ']' && i > class_start`): leaf A
    /// (`p[i]` is `']'`) false -- an ordinary class char, loop keeps
    /// going.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_glob_class_ef4a98fa__v1_non_bracket_continues() {
        assert!(glob_match("a", "[ab]"));
    }

    /// MC/DC vector (obligation `functions_glob_class_ef4a98fa`): leaf A true, leaf B
    /// (past the class start) false -- a `]` as the very first class
    /// char is a literal member, not the terminator. Independence pair
    /// for B against `mcdc__functions_glob_class_ef4a98fa__v3_bracket_past_start_terminates`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_glob_class_ef4a98fa__v2_leading_bracket_is_literal_member() {
        assert!(glob_match("]", "[]a]"));
    }

    /// MC/DC vector (obligation `functions_glob_class_ef4a98fa`): both leaves true -- a
    /// `]` past the class start terminates the class. Independence pair
    /// for A against `mcdc__functions_glob_class_ef4a98fa__v1_non_bracket_continues`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__functions_glob_class_ef4a98fa__v3_bracket_past_start_terminates() {
        assert!(!glob_match("a", "[a]b"));
        assert!(glob_match("ab", "[a]b"));
    }

    #[test]
    fn trigrams_yields_every_overlapping_three_byte_window() {
        let got: Vec<[u8; 3]> = trigrams("abcd").collect();
        assert_eq!(got, vec![*b"abc", *b"bcd"]);
    }

    #[test]
    fn trigrams_windows_raw_utf8_bytes_not_chars() {
        // "é" is 2 UTF-8 bytes (0xC3 0xA9); trigrams windows the raw
        // bytes, so a multi-byte character contributes to more than
        // one trigram, same as ripgrep/tgrep's own byte-level trigrams.
        let text = "aébc";
        let bytes = text.as_bytes();
        assert_eq!(bytes.len(), 5);
        let got: Vec<[u8; 3]> = trigrams(text).collect();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], [bytes[0], bytes[1], bytes[2]]);
        assert_eq!(got[1], [bytes[1], bytes[2], bytes[3]]);
        assert_eq!(got[2], [bytes[2], bytes[3], bytes[4]]);
    }

    #[test]
    fn trigrams_of_under_three_bytes_is_empty() {
        assert_eq!(trigrams("").count(), 0);
        assert_eq!(trigrams("a").count(), 0);
        assert_eq!(trigrams("ab").count(), 0);
    }

    #[test]
    fn trigrams_of_exactly_three_bytes_yields_one() {
        let got: Vec<[u8; 3]> = trigrams("xyz").collect();
        assert_eq!(got, vec![*b"xyz"]);
    }

    #[test]
    fn trigram_key_packs_bytes_big_endian_and_stays_distinct() {
        assert_eq!(trigram_key(*b"abc"), trigram_key(*b"abc"));
        assert_ne!(trigram_key(*b"abc"), trigram_key(*b"abd"));
        assert_eq!(trigram_key([0, 0, 0]), 0);
        assert_eq!(trigram_key([0, 0, 1]), 1);
        assert_eq!(trigram_key([0, 1, 0]), 0x100);
        assert_eq!(trigram_key([1, 0, 0]), 0x1_0000);
    }
}
