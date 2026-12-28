//! Scalar functions registered by extension crates (#1091).
//!
//! The registry is process-wide, like sqlite3's `sqlite3_auto_extension`:
//! a function registered once is known to every engine opened in the
//! process. Built-ins are looked up first and cannot be replaced.

use std::sync::{PoisonError, RwLock};

use super::{FunctionError, ScalarFn, SCALAR_FUNCTION_NAMES};
use crate::value::Value;

/// Names the planners treat as aggregates, which a scalar must not take.
const AGGREGATES: [&str; 7] = ["count", "sum", "avg", "min", "max", "total", "group_concat"];

#[derive(Clone, Copy)]
struct Extension {
    name: &'static str,
    arity: usize,
    // Read only by the row planner's index check.
    #[cfg_attr(not(feature = "codegen-row"), expect(dead_code))]
    deterministic: bool,
    function: fn(&[Value]) -> Result<Value, FunctionError>,
}

static REGISTRY: RwLock<Vec<Extension>> = RwLock::new(Vec::new());

/// Makes `function` callable from SQL as `name` with `arity` arguments.
/// Registering the same name and arity again replaces the earlier entry.
/// Pass `deterministic: false` if equal arguments may give different
/// results: such a call is refused in an index expression.
///
/// # Errors
///
/// [`FunctionError::Sql`] if `name` belongs to a built-in function.
pub fn register(
    name: &'static str,
    arity: usize,
    deterministic: bool,
    function: fn(&[Value]) -> Result<Value, FunctionError>,
) -> Result<(), FunctionError> {
    if is_reserved(name) {
        return Err(FunctionError::Sql(format!(
            "cannot replace built-in function {name}"
        )));
    }
    let mut registry = REGISTRY.write().unwrap_or_else(PoisonError::into_inner);
    registry.retain(|e| !(e.arity == arity && e.name.eq_ignore_ascii_case(name)));
    registry.push(Extension {
        name,
        arity,
        deterministic,
        function,
    });
    Ok(())
}

/// Built-in names are taken at every arity.
fn is_reserved(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("__")
        || SCALAR_FUNCTION_NAMES.contains(&lower.as_str())
        || AGGREGATES.contains(&lower.as_str())
    {
        return true;
    }
    // The column dialect's own names; none takes more than a few arguments.
    #[cfg(feature = "parser-column")]
    if (0..=8).any(|arity| super::is_builtin_column_scalar(&lower, arity)) {
        return true;
    }
    false
}

fn find(name: &str, arity: usize) -> Option<Extension> {
    REGISTRY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|e| e.arity == arity && e.name.eq_ignore_ascii_case(name))
        .copied()
}

pub(super) fn lookup(name: &str, arity: usize) -> Option<ScalarFn> {
    find(name, arity).map(|e| e.function)
}

/// Whether an extension registered `name` at any arity.
pub(super) fn has_name(name: &str) -> bool {
    REGISTRY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|e| e.name.eq_ignore_ascii_case(name))
}

/// Whether `name`/`arity` is a registered function.
#[cfg(feature = "parser-column")]
pub(super) fn exists(name: &str, arity: usize) -> bool {
    find(name, arity).is_some()
}

/// Whether `name`/`arity` is registered as non-deterministic.
#[cfg(feature = "codegen-row")]
pub(crate) fn is_non_deterministic(name: &str, arity: usize) -> bool {
    find(name, arity).is_some_and(|e| !e.deterministic)
}
