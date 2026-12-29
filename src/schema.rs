// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! The row schema catalog types -- `TableSchema`, `IndexSchema`,
//! `IndexedColumn`, `ViewSchema` -- defined once here and consumed by both
//! `codegen::row` (which re-exports them) and db-storage's DDL reader
//! (which re-exports them the way it re-exports [`crate::value::Value`],
//! ADR 0010). One type means a schema read from a database file by
//! db-storage is handed to the planner without conversion (ADR 0014,
//! t-rust-db/sqlite-rs#19).
//!
//! A leaf module like [`crate::value`]: no feature gate, no dependency on
//! the parser or the VM. Only [`TableSchema::with_computed_rowid_alias`]
//! needs the SQL parser (it re-parses the `CREATE TABLE` text to find an
//! `INTEGER PRIMARY KEY`), so that impl is gated on `parser-row`.

/// A table's schema as codegen sees it -- the same shape as
/// `db_storage::row::schema::TableSchema` (ADR 0012 keeps the two in
/// lock-step, field for field, because db-core may not depend on
/// db-storage -- ADR 0008). Callers build it by literal construction or
/// convert from db-storage's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableSchema {
    /// The table's name.
    pub name: String,
    /// The database the table lives in (#924, ADR 0043): sqlite3's index,
    /// `0` for `main`, `1` for `temp`, `2..` for attached files -- the P3
    /// every cursor open on this table or its indexes carries.
    pub database: u32,
    /// The table's b-tree root page (`sqlite_master.rootpage`).
    pub root_page: u32,
    /// Column names, in declared order.
    pub columns: Vec<String>,
    /// Whether the table was declared `WITHOUT ROWID`.
    pub without_rowid: bool,
    /// Whether the table was declared `STRICT`.
    pub strict: bool,
    /// Each column's declared type text, position-for-position with
    /// `columns` (empty string when a column has none) -- what
    /// [`crate::vm::row::affinity_of`] derives column affinity from.
    pub column_types: Vec<String>,
    /// Each column's declared `COLLATE` (default `Collation::Binary`
    /// when absent), position-for-position with `columns`.
    pub column_collations: Vec<crate::value::Collation>,
    /// `CREATE VIRTUAL TABLE ...`: `columns` is empty and `root_page`
    /// is `0`.
    pub is_virtual: bool,
    /// The verbatim `CREATE TABLE` statement text.
    pub sql: String,
    /// Every `CREATE INDEX`/`CREATE UNIQUE INDEX` on this table.
    pub indexes: Vec<IndexSchema>,
    /// The table's partial indexes (`CREATE INDEX ... WHERE`), kept out
    /// of [`indexes`](Self::indexes) because this engine cannot evaluate
    /// their predicate: they are never read or used as a parent key, a
    /// write to the table is refused, and `DROP TABLE` frees them (#958).
    pub partial_indexes: Vec<IndexSchema>,
    /// The rowid-alias column index (0-based into `columns`) -- SQLite's
    /// single-`INTEGER PRIMARY KEY` special case. Codegen reads this
    /// field per column reference, so it is a field, not a re-parse of
    /// `sql` on every call.
    pub rowid_alias: Option<usize>,
}

#[cfg(feature = "parser-row")]
impl TableSchema {
    /// Recomputes [`TableSchema::rowid_alias`] from `sql`/`without_rowid`
    /// -- for callers (tests, synthetic schemas) that build a
    /// `TableSchema` literal by hand instead of decoding one from
    /// `sqlite_master`. Unlike db-storage's string-scanning original,
    /// this one asks the crate's own parser: a column-level `INTEGER
    /// PRIMARY KEY`, or a table-level `PRIMARY KEY(c)` naming the one and
    /// only column when that column is `INTEGER`-typed. Unparseable SQL
    /// yields `None`.
    #[must_use]
    pub fn with_computed_rowid_alias(mut self) -> Self {
        self.rowid_alias = if self.is_virtual || self.without_rowid {
            None
        } else {
            rowid_alias_from_sql(&self.sql)
        };
        self
    }

    /// Why this table must not be read or written (#1067): the message
    /// for a stored `CREATE TABLE` text the parser cannot read. The rowid
    /// alias, implicit indexes and `WITHOUT ROWID` layout all come from
    /// that text. `None` for a readable table, a virtual table, or a
    /// hand-built schema that carries no text.
    #[cfg(any(feature = "codegen-row", feature = "engine-row"))]
    pub(crate) fn unreadable_definition(&self) -> Option<String> {
        use crate::parser::row::error::ParseOutcome;
        if self.is_virtual || self.sql.is_empty() {
            return None;
        }
        let why = match crate::parser::row::parse_create_table(&self.sql) {
            ParseOutcome::Accepted(_) => return None,
            ParseOutcome::Unsupported { message, .. } | ParseOutcome::Invalid { message, .. } => {
                message
            }
        };
        Some(format!(
            "cannot use table {}: unsupported syntax in its definition: {why}",
            self.name
        ))
    }

    /// [`TableSchema::database`] as the P3 operand of a cursor open on
    /// this table or one of its indexes. An index past `i32::MAX` names
    /// no database, so it saturates (and the VM rejects it) rather than
    /// wrapping onto a real one.
    #[cfg(feature = "codegen-row")]
    pub(crate) fn database_p3(&self) -> i32 {
        i32::try_from(self.database).unwrap_or(i32::MAX)
    }
}

#[cfg(feature = "parser-row")]
fn is_ascending_primary_key(constraint: &crate::parser::ast::ColumnConstraint) -> bool {
    match constraint {
        crate::parser::ast::ColumnConstraint::PrimaryKey { desc, .. } => *desc != Some(true),
        _ => false,
    }
}

/// The column a single-term table-level `PRIMARY KEY (c [DESC])` names,
/// when it is a rowid alias: `c` is `INTEGER`-typed (sqlite3's
/// `sqlite3AddPrimaryKey`). Unlike the column-constraint form, `DESC`
/// does not matter here: `PRIMARY KEY (c DESC)` is still the rowid in
/// sqlite3 3.53. `None` for a composite key or a non-`INTEGER` column.
#[cfg(feature = "parser-row")]
fn table_key_alias(
    create: &crate::parser::ast::CreateTable,
    terms: &[crate::parser::ast::IndexedColumn],
) -> Option<usize> {
    let [term] = terms else {
        return None;
    };
    let name = key_term_column(&term.expr)?.0;
    create.columns.iter().position(|def| {
        def.name.eq_ignore_ascii_case(&name)
            && def
                .type_name
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("INTEGER"))
    })
}

/// A `PRIMARY KEY`/`UNIQUE` term's column name and its explicit
/// `COLLATE`, looking through parentheses. `None` for anything that is
/// not a bare column (the DDL validator already refuses those).
#[cfg(feature = "parser-row")]
fn key_term_column(expr: &crate::parser::ast::Expr) -> Option<(String, Option<String>)> {
    use crate::parser::ast::ExprKind;
    let mut collation = None;
    let mut expr = expr;
    loop {
        match &expr.kind {
            ExprKind::Paren(inner) => expr = inner,
            ExprKind::Collate {
                expr: inner,
                collation: name,
            } => {
                collation.get_or_insert_with(|| name.clone());
                expr = inner;
            }
            ExprKind::Column { name, .. } => return Some((name.clone(), collation)),
            _ => return None,
        }
    }
}

#[cfg(feature = "parser-row")]
fn rowid_alias_from_sql(sql: &str) -> Option<usize> {
    use crate::parser::ast::TableConstraint;
    use crate::parser::row::error::ParseOutcome;

    let create = match crate::parser::row::parse_create_table(sql) {
        ParseOutcome::Accepted(create) => *create,
        _ => return None,
    };
    if create.without_rowid {
        return None;
    }
    let is_integer = |def: &crate::parser::ast::ColumnDef| {
        def.type_name
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("INTEGER"))
    };
    for (idx, def) in create.columns.iter().enumerate() {
        // `INTEGER PRIMARY KEY DESC` is *not* a rowid alias: SQLite gives it
        // its own index and stores the column normally ("ROWIDs and the
        // INTEGER PRIMARY KEY"), so only an ASC/unspecified key qualifies.
        let inline_pk = def.constraints.iter().any(is_ascending_primary_key);
        if inline_pk && is_integer(def) {
            return Some(idx);
        }
    }
    create.constraints.iter().find_map(|c| match c {
        TableConstraint::PrimaryKey(terms) => table_key_alias(&create, terms),
        _ => None,
    })
}

/// One implicit index a `CREATE TABLE`'s `PRIMARY KEY`/`UNIQUE`
/// constraints define (#694), named `sqlite_autoindex_<table>_<number>`.
#[cfg(all(
    feature = "parser-row",
    any(feature = "codegen-row", feature = "storage-row")
))]
pub(crate) struct AutoIndex {
    /// The `<number>` of its name: its 1-based position among the
    /// table's implicit indexes.
    pub(crate) number: usize,
    /// The key columns, with the collation each compares by.
    pub(crate) columns: Vec<IndexedColumn>,
    /// The `PRIMARY KEY` of a `WITHOUT ROWID` table: the table's own
    /// b-tree is that index, so it takes a number but has no schema row
    /// and no b-tree of its own.
    pub(crate) is_table: bool,
}

/// The implicit indexes of `create`, as sqlite3's `sqlite3CreateIndex`
/// makes them: one per `PRIMARY KEY` or `UNIQUE` constraint in
/// declaration order (column constraints, then table constraints),
/// except a rowid alias (an ascending `INTEGER PRIMARY KEY`), which
/// needs none, and a constraint over the same columns and collations as
/// an earlier one, which adds none.
#[cfg(all(
    feature = "parser-row",
    any(feature = "codegen-row", feature = "storage-row")
))]
pub(crate) fn autoindexes(create: &crate::parser::ast::CreateTable) -> Vec<AutoIndex> {
    use crate::parser::ast::{ColumnConstraint, TableConstraint};
    use crate::value::Collation;

    let collation_named = |name: &str| {
        if name.eq_ignore_ascii_case("NOCASE") {
            Collation::NoCase
        } else if name.eq_ignore_ascii_case("RTRIM") {
            Collation::RTrim
        } else {
            Collation::Binary
        }
    };
    // `(is_primary_key, columns)` in declaration order.
    let mut constraints: Vec<(bool, Vec<IndexedColumn>)> = Vec::new();
    let column_key = |def: &crate::parser::ast::ColumnDef, desc: bool| {
        let collation = def
            .constraints
            .iter()
            .find_map(|c| match c {
                ColumnConstraint::Collate(name) => Some(collation_named(name)),
                _ => None,
            })
            .unwrap_or_default();
        vec![IndexedColumn {
            name: def.name.clone(),
            desc,
            collation,
        }]
    };
    let table_key = |terms: &[crate::parser::ast::IndexedColumn]| -> Vec<IndexedColumn> {
        terms
            .iter()
            .filter_map(|term| {
                let (name, collate) = key_term_column(&term.expr)?;
                let def = create
                    .columns
                    .iter()
                    .find(|def| def.name.eq_ignore_ascii_case(&name))?;
                let declared = column_key(def, false).pop()?;
                Some(IndexedColumn {
                    name: def.name.clone(),
                    desc: term.desc == Some(true),
                    collation: collate.map_or(declared.collation, |c| collation_named(&c)),
                })
            })
            .collect()
    };
    for def in &create.columns {
        for constraint in &def.constraints {
            match constraint {
                ColumnConstraint::PrimaryKey { desc, .. } => {
                    let integer = def
                        .type_name
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case("INTEGER"));
                    // A rowid alias: the table's own b-tree is its key.
                    if matches!(
                        (integer, *desc, create.without_rowid),
                        (true, None | Some(false), false)
                    ) {
                        continue;
                    }
                    constraints.push((true, column_key(def, *desc == Some(true))));
                }
                ColumnConstraint::Unique => constraints.push((false, column_key(def, false))),
                _ => {}
            }
        }
    }
    for constraint in &create.constraints {
        match constraint {
            TableConstraint::PrimaryKey(terms) => {
                if let (false, Some(_)) = (create.without_rowid, table_key_alias(create, terms)) {
                    continue;
                }
                constraints.push((true, table_key(terms)));
            }
            TableConstraint::Unique(terms) => constraints.push((false, table_key(terms))),
            TableConstraint::Check { .. } | TableConstraint::ForeignKey { .. } => {}
        }
    }

    let mut indexes: Vec<AutoIndex> = Vec::new();
    for (is_primary_key, columns) in constraints {
        let same = |other: &AutoIndex| {
            other.columns.len() == columns.len()
                && other.columns.iter().zip(&columns).all(|(a, b)| {
                    a.name.eq_ignore_ascii_case(&b.name) && a.collation == b.collation
                })
        };
        if let Some(existing) = indexes.iter_mut().find(|other| same(other)) {
            existing.is_table |= is_primary_key && create.without_rowid;
            continue;
        }
        indexes.push(AutoIndex {
            number: indexes.len().saturating_add(1),
            columns,
            is_table: is_primary_key && create.without_rowid,
        });
    }
    indexes
}

/// [`autoindexes`] of the `CREATE TABLE` text `sql`; none when it does
/// not parse.
#[cfg(all(feature = "parser-row", feature = "storage-row"))]
pub(crate) fn autoindexes_from_sql(sql: &str) -> Vec<AutoIndex> {
    use crate::parser::row::error::ParseOutcome;
    match crate::parser::row::parse_create_table(sql) {
        ParseOutcome::Accepted(create) => autoindexes(&create),
        _ => Vec::new(),
    }
}

/// What each column of a table reads in a row written before the column
/// existed (#1086): the literal `DEFAULT` it was added with, under the
/// column's affinity, else `NULL`. `ALTER TABLE ... ADD COLUMN` leaves
/// older rows short and allows only constant defaults. Empty when the text
/// does not parse.
#[cfg(feature = "engine-row")]
pub(crate) fn short_row_defaults(sql: &str) -> Vec<crate::storage::row::record::Value> {
    use crate::parser::ast::{ColumnConstraint, DefaultValue};
    use crate::parser::row::error::ParseOutcome;
    use crate::storage::row::record::Value;
    use crate::vm::row::{affinity_of, apply_affinity};

    let ParseOutcome::Accepted(create) = crate::parser::row::parse_create_table(sql) else {
        return Vec::new();
    };
    create
        .columns
        .iter()
        .map(|column| {
            let mut value = column
                .constraints
                .iter()
                .find_map(|c| match c {
                    ColumnConstraint::Default(
                        DefaultValue::Literal(e) | DefaultValue::Paren(e),
                    ) => constant(e),
                    _ => None,
                })
                .unwrap_or(Value::Null);
            let declared = column.type_name.as_deref().unwrap_or("");
            apply_affinity(&mut value, affinity_of(declared));
            value
        })
        .collect()
}

/// A literal, possibly signed, as a value.
#[cfg(feature = "engine-row")]
fn constant(expr: &crate::parser::ast::Expr) -> Option<crate::storage::row::record::Value> {
    use crate::parser::ast::{ExprKind, Literal, UnaryOp};
    use crate::storage::row::record::Value;

    match &expr.kind {
        ExprKind::Literal(literal) => Some(match literal {
            Literal::Integer(i) => Value::Integer(*i),
            Literal::Float(x, _) => Value::Real(*x),
            Literal::Str(s) => Value::Text(s.as_str().into()),
            Literal::Blob(b) => Value::Blob(b.as_slice().into()),
            Literal::True => Value::Integer(1),
            Literal::False => Value::Integer(0),
            _ => return None,
        }),
        ExprKind::Unary { op, expr } => match (op, constant(expr)?) {
            (UnaryOp::Plus, value) => Some(value),
            (UnaryOp::Minus, Value::Integer(i)) => i.checked_neg().map(Value::Integer),
            (UnaryOp::Minus, Value::Real(x)) => Some(Value::Real(-x)),
            _ => None,
        },
        _ => None,
    }
}

/// How a `WITHOUT ROWID` table lays its columns out in a b-tree entry
/// (#722): the `PRIMARY KEY` columns first, in key order, then the other
/// columns in declared order. Returns, for each declared column, its
/// position in that stored record. `None` for a table that is not
/// `WITHOUT ROWID`, or whose text does not parse.
#[cfg(all(feature = "parser-row", feature = "engine-row"))]
pub(crate) fn without_rowid_layout(sql: &str) -> Option<Vec<usize>> {
    use crate::parser::row::error::ParseOutcome;
    let ParseOutcome::Accepted(create) = crate::parser::row::parse_create_table(sql) else {
        return None;
    };
    if !create.without_rowid {
        return None;
    }
    let key = autoindexes(&create)
        .into_iter()
        .find(|index| index.is_table)?;
    let mut stored: Vec<usize> = Vec::with_capacity(create.columns.len());
    for column in &key.columns {
        let declared = create
            .columns
            .iter()
            .position(|def| def.name.eq_ignore_ascii_case(&column.name))?;
        if !stored.contains(&declared) {
            stored.push(declared);
        }
    }
    let rest: Vec<usize> = (0..create.columns.len())
        .filter(|declared| !stored.contains(declared))
        .collect();
    stored.extend(rest);
    let mut position = vec![0; create.columns.len()];
    for (at, declared) in stored.iter().enumerate() {
        *position.get_mut(*declared)? = at;
    }
    Some(position)
}

/// A `CREATE INDEX` entry, same shape as
/// `db_storage::row::schema::IndexSchema` (ADR 0012).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexSchema {
    /// The index's name.
    pub name: String,
    /// Whether the index was declared `UNIQUE`.
    pub unique: bool,
    /// The indexed columns, in declared key order.
    pub columns: Vec<IndexedColumn>,
    /// The index b-tree's root page (`sqlite_master.rootpage`).
    pub root_page: u32,
}

impl TableSchema {
    /// Every `CREATE INDEX` and implicit index of the table, partial ones
    /// included: for name lookups and storage bookkeeping, never for
    /// reads.
    pub fn all_indexes(&self) -> impl Iterator<Item = &IndexSchema> {
        self.indexes.iter().chain(&self.partial_indexes)
    }
}

impl IndexSchema {
    /// Whether any key column sorts `DESC` or by a collation other than
    /// `BINARY`: such an index is stored in an order the planner's
    /// ascending byte-order walks do not follow (#945, #298).
    #[must_use]
    pub fn is_reordered(&self) -> bool {
        self.columns
            .iter()
            .any(|c| c.desc || c.collation != crate::value::Collation::Binary)
    }
}

/// The `column_indices` entry (`P4::CreateIndex`, `populate_index`) that
/// stands for the table's rowid: an `INTEGER PRIMARY KEY` column is stored
/// as NULL in the row record, so an index over it keys on the rowid (#945).
pub const INDEX_KEY_ROWID: usize = usize::MAX;

/// One column (or expression, kept as raw text) in an index's key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexedColumn {
    /// The column's (unquoted) name, or raw expression text for an
    /// expression index.
    pub name: String,
    /// Whether this key part is sorted `DESC`.
    pub desc: bool,
    /// The key part's declared `COLLATE` (default `Collation::Binary`).
    pub collation: crate::value::Collation,
}

/// A `CREATE VIEW` entry, same shape as
/// `db_storage::row::schema::ViewSchema` (ADR 0012): kept as verbatim
/// SQL and re-parsed by [`subquery::resolve_views`] on demand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewSchema {
    /// The view's name.
    pub name: String,
    /// The verbatim `CREATE VIEW ...` source text.
    pub sql: String,
}

#[cfg(all(test, feature = "parser-row"))]
mod tests {
    use super::TableSchema;

    fn alias(sql: &str) -> Option<usize> {
        TableSchema {
            sql: sql.to_string(),
            ..TableSchema::default()
        }
        .with_computed_rowid_alias()
        .rowid_alias
    }

    #[test]
    fn integer_primary_key_is_the_alias() {
        assert_eq!(
            alias("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)"),
            Some(0)
        );
    }

    #[test]
    fn integer_primary_key_desc_is_not_an_alias() {
        // Found by sqlite-rs's dump tests after the type moved here (ADR 0014).
        assert_eq!(
            alias("CREATE TABLE t (id INTEGER PRIMARY KEY DESC, name TEXT)"),
            None
        );
    }

    #[test]
    fn table_level_integer_primary_key_is_the_alias_in_any_table() {
        // sqlite3: `PRIMARY KEY(a)` over an `INTEGER` column is the rowid
        // whatever the other columns are, `DESC` or not; a composite or
        // non-`INTEGER` key is not (#694).
        assert_eq!(
            alias("CREATE TABLE t (a INTEGER, b, PRIMARY KEY(a))"),
            Some(0)
        );
        assert_eq!(
            alias("CREATE TABLE t (b, a INTEGER, PRIMARY KEY(a))"),
            Some(1)
        );
        assert_eq!(
            alias("CREATE TABLE t (a INTEGER, b, PRIMARY KEY(a DESC))"),
            Some(0)
        );
        assert_eq!(
            alias("CREATE TABLE t (a INTEGER, b, PRIMARY KEY(a, b))"),
            None
        );
        assert_eq!(alias("CREATE TABLE t (a TEXT, b, PRIMARY KEY(a))"), None);
    }

    #[cfg(feature = "engine-row")]
    #[test]
    fn without_rowid_layout_puts_the_key_columns_first() {
        use super::without_rowid_layout;
        // Declared a, b, c; key (c, a): stored c, a, b.
        assert_eq!(
            without_rowid_layout(
                "CREATE TABLE w (a TEXT, b INT, c TEXT, PRIMARY KEY (c, a)) WITHOUT ROWID"
            ),
            Some(vec![1, 2, 0])
        );
        // A column-level key, not first in the declaration.
        assert_eq!(
            without_rowid_layout("CREATE TABLE w (a, b PRIMARY KEY, c) WITHOUT ROWID"),
            Some(vec![1, 0, 2])
        );
        // Every column in the key: stored as the key order says.
        assert_eq!(
            without_rowid_layout("CREATE TABLE w (a, b, PRIMARY KEY (b, a)) WITHOUT ROWID"),
            Some(vec![1, 0])
        );
        // An INTEGER PRIMARY KEY is no rowid alias here, just a key column.
        assert_eq!(
            without_rowid_layout("CREATE TABLE w (v, k INTEGER PRIMARY KEY) WITHOUT ROWID"),
            Some(vec![1, 0])
        );
        // A rowid table has no such layout.
        assert_eq!(
            without_rowid_layout("CREATE TABLE t (a, b PRIMARY KEY)"),
            None
        );
        assert_eq!(without_rowid_layout("not sql"), None);
    }

    #[test]
    fn string_literal_table_name_still_yields_the_alias() {
        // FTS5 shadow tables are created as `CREATE TABLE 't_data'(...)`.
        assert_eq!(
            alias("CREATE TABLE 't_data'(id INTEGER PRIMARY KEY, block BLOB)"),
            Some(0)
        );
    }
}

/// `name` without the `schema.` an attached table is listed under (#924,
/// ADR 0043): what a column reference qualifies the table with.
#[cfg(feature = "codegen-row")]
pub(crate) fn unqualified(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(_, table)| table)
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_vectors {
    //! Tagged MC/DC vectors for this file's multi-leaf decisions
    //! (`mcdc__<id>__vN`, joined to `tests/mcdc/obligations.json`
    //! by `make test-mcdc`; db-core#219/#235).

    use crate::codegen::row::TableSchema;

    // row_688: `self.is_virtual || self.without_rowid`
    fn ipk_table() -> TableSchema {
        TableSchema {
            name: "t".to_string(),
            columns: vec!["id".to_string(), "x".to_string()],
            sql: "CREATE TABLE t (id INTEGER PRIMARY KEY, x)".to_string(),
            ..Default::default()
        }
    }

    // row_718: `inline_pk && is_integer(def)`
    fn alias_of(sql: &str) -> Option<usize> {
        TableSchema {
            name: "t".to_string(),
            sql: sql.to_string(),
            ..Default::default()
        }
        .with_computed_rowid_alias()
        .rowid_alias
    }

    #[test]
    fn mcdc__schema_with_computed_rowid_alias_26e54a78__v1_virtual_table_has_no_rowid_alias() {
        let schema = TableSchema {
            is_virtual: true,
            ..ipk_table()
        };
        assert_eq!(schema.with_computed_rowid_alias().rowid_alias, None);
    }

    #[test]
    fn mcdc__schema_with_computed_rowid_alias_26e54a78__v2_without_rowid_table_has_no_rowid_alias()
    {
        let schema = TableSchema {
            without_rowid: true,
            ..ipk_table()
        };
        assert_eq!(schema.with_computed_rowid_alias().rowid_alias, None);
    }

    #[test]
    fn mcdc__schema_with_computed_rowid_alias_26e54a78__v3_ordinary_table_computes_the_alias_from_sql(
    ) {
        assert_eq!(ipk_table().with_computed_rowid_alias().rowid_alias, Some(0));
    }

    #[test]
    fn mcdc__schema_rowid_alias_from_sql_ebcc18a8__v1_integer_primary_key_column_is_the_alias() {
        assert_eq!(
            alias_of("CREATE TABLE t (x, id INTEGER PRIMARY KEY)"),
            Some(1)
        );
    }

    #[test]
    fn mcdc__schema_rowid_alias_from_sql_ebcc18a8__v2_non_integer_primary_key_is_not_an_alias() {
        assert_eq!(alias_of("CREATE TABLE t (x, id TEXT PRIMARY KEY)"), None);
    }

    #[test]
    fn mcdc__schema_rowid_alias_from_sql_ebcc18a8__v3_integer_column_without_primary_key_is_not_an_alias(
    ) {
        assert_eq!(alias_of("CREATE TABLE t (x, id INTEGER)"), None);
    }
}
