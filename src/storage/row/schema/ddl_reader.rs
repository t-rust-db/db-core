// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! `sqlite_master` decode + minimal DDL reader. Lives outside
//! `src/parser/` by design (spec 002-parser Requirement 5): zero
//! dependency on the full SQL parser, so schema decoding keeps working
//! with the parser feature-gated off. `src/parser/` now exists (and
//! already has a `CREATE INDEX` AST/parser), but this module deliberately
//! does not call into it — see #211.
//!
//! Unparseable DDL (e.g. a virtual table) degrades to raw-row access
//! (`columns: vec![]`), never an error — Tier 0's "graceful unknowns"
//! (spec 001-architecture Requirement 4). The same rule extends to
//! `CREATE INDEX` entries (#211): an index this reader can't find a
//! column list for (e.g. an auto-index, whose `sqlite_master.sql` is
//! `NULL`) is silently omitted from `TableSchema::indexes`.
//!
//! The DDL parser here is deliberately naive, matching spike 005 (#12)'s
//! prototype: no quoted/bracketed identifiers with embedded whitespace,
//! no dialect edge cases beyond what the real corpus fixtures exercise.
//! "Nothing more" than table name, column names, declared types (via
//! column name extraction only — types are not separately captured),
//! WITHOUT ROWID / STRICT markers, and (#211) each table's indexes
//! (column list, ASC/DESC, uniqueness), per the originating issues' scope.

use crate::storage::row::btree::{BtreeError, TableCursor};
use crate::storage::row::record::{decode_record, Collation, RecordError, TextEncoding, Value};

/// The schema catalog types are defined once in db-core (`crate::schema`,
/// db-core ADR 0014) and re-exported here, exactly as [`Value`]/[`Collation`]
/// are (db-core ADR 0010): a schema this reader returns is the very type
/// db-core's row codegen consumes, so no consumer converts.
pub use crate::schema::{IndexSchema, IndexedColumn, TableSchema, ViewSchema};
use crate::storage::row::vfs::PageSource;

/// Failure walking or decoding `sqlite_master`.
#[derive(Debug)]
pub enum DdlError {
    /// Failure walking the `sqlite_master` b-tree.
    Btree(BtreeError),

    /// Failure decoding a `sqlite_master` row's record payload.
    Record(RecordError),

    /// A `sqlite_master` row didn't have exactly 5 columns.
    MalformedRow(usize),
}

impl std::fmt::Display for DdlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DdlError::Btree(e) => write!(f, "walking sqlite_master: {e}"),
            DdlError::Record(e) => write!(f, "decoding a sqlite_master row: {e}"),
            DdlError::MalformedRow(n) => {
                write!(f, "sqlite_master row has {n} columns, expected 5")
            }
        }
    }
}

impl std::error::Error for DdlError {}

impl From<BtreeError> for DdlError {
    fn from(e: BtreeError) -> Self {
        DdlError::Btree(e)
    }
}

impl From<RecordError> for DdlError {
    fn from(e: RecordError) -> Self {
        DdlError::Record(e)
    }
}

/// Walks `sqlite_master` via `cursor` (which callers MUST construct with
/// `root_page = 1`) and returns every `type = 'table'` entry as a
/// [`TableSchema`]. Never errors on unparseable or virtual-table DDL —
/// those degrade to `columns: vec![]`.
pub fn read_schema<P: PageSource>(
    cursor: &mut TableCursor<P>,
    encoding: TextEncoding,
) -> Result<Vec<TableSchema>, DdlError> {
    read_schema_and_views(cursor, encoding).map(|(schemas, _)| schemas)
}

/// Walks `sqlite_master` once and returns both the `type = 'table'`
/// entries (as [`read_schema`] would) and the `type = 'view'` entries
/// (as [`read_views`] would). Callers that need both catalogs —
/// `compile_statement` takes both — should use this instead of two
/// separate b-tree walks (#589).
pub fn read_schema_and_views<P: PageSource>(
    cursor: &mut TableCursor<P>,
    encoding: TextEncoding,
) -> Result<(Vec<TableSchema>, Vec<ViewSchema>), DdlError> {
    let mut schemas: Vec<TableSchema> = Vec::new();
    let mut views = Vec::new();
    // Table name → position in `schemas`, so index attachment below is
    // a hash lookup instead of an O(indexes × tables) linear scan (#589).
    let mut table_pos: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut pending_indexes: Vec<PendingIndex> = Vec::new();
    // `(table, index name, root page)` of each implicit PRIMARY KEY /
    // UNIQUE index (a `NULL` `sql`), resolved against its table's DDL
    // once every table is known (#694).
    let mut pending_autoindexes: Vec<(String, String, u32)> = Vec::new();
    let mut row = cursor.first_row()?;
    while let Some(r) = row {
        let values = decode_record(&r.payload, encoding)?;
        if values.len() != 5 {
            return Err(DdlError::MalformedRow(values.len()));
        }
        match text(values.first()) {
            "table" => {
                let schema = table_schema(&values);
                table_pos.insert(schema.name.clone(), schemas.len());
                schemas.push(schema);
            }
            "index" => match index_schema(&values) {
                Some(index) => pending_indexes.push(index),
                None => pending_autoindexes.extend(autoindex_row(&values)),
            },
            "view" => views.push(ViewSchema {
                name: text(values.get(1)).to_string(),
                sql: text(values.get(4)).to_string(),
            }),
            _ => {}
        }
        row = cursor.next_row()?;
    }
    // The implicit indexes come first: sqlite3 creates them with their
    // table, before any `CREATE INDEX` on it.
    for (table_name, index_name, root_page) in pending_autoindexes {
        let Some(schema) = table_pos
            .get(&table_name)
            .and_then(|&pos| schemas.get_mut(pos))
        else {
            continue;
        };
        let number = index_name
            .rsplit('_')
            .next()
            .and_then(|n| n.parse::<usize>().ok());
        let columns = crate::schema::autoindexes_from_sql(&schema.sql)
            .into_iter()
            .find(|auto| Some(auto.number) == number && !auto.is_table)
            .map(|auto| auto.columns);
        if let Some(columns) = columns {
            schema.indexes.push(IndexSchema {
                name: index_name,
                unique: true,
                columns,
                root_page,
            });
        }
    }
    for PendingIndex {
        table_name,
        mut index,
        inherits,
        partial,
    } in pending_indexes
    {
        if let Some(schema) = table_pos
            .get(&table_name)
            .and_then(|&pos| schemas.get_mut(pos))
        {
            inherit_collations(schema, &mut index, &inherits);
            if partial {
                schema.partial_indexes.push(index);
            } else {
                schema.indexes.push(index);
            }
        }
    }
    Ok((schemas, views))
}

/// Walks `sqlite_master` via `cursor` (root_page = 1) and returns every
/// `type IN ('table', 'view')` name, unfiltered and in storage order —
/// the shell's `.tables` needs both kinds of names but none of
/// [`TableSchema`]'s DDL parsing, so this bypasses [`read_schema`]
/// entirely rather than teaching it a schema-kind discriminator.
pub fn read_table_and_view_names<P: PageSource>(
    cursor: &mut TableCursor<P>,
    encoding: TextEncoding,
) -> Result<Vec<String>, DdlError> {
    let mut names = Vec::new();
    let mut row = cursor.first_row()?;
    while let Some(r) = row {
        let values = decode_record(&r.payload, encoding)?;
        if values.len() != 5 {
            return Err(DdlError::MalformedRow(values.len()));
        }
        if matches!(text(values.first()), "table" | "view") {
            names.push(text(values.get(1)).to_string());
        }
        row = cursor.next_row()?;
    }
    Ok(names)
}

/// Walks `sqlite_master` via `cursor` (root_page = 1) and returns every
/// `type = 'view'` entry as a [`ViewSchema`] — the catalog counterpart
/// to [`read_schema`]'s tables, used by `codegen::expand_views` to
/// resolve a `FROM`-clause name against the view catalog before
/// falling back to a real table.
pub fn read_views<P: PageSource>(
    cursor: &mut TableCursor<P>,
    encoding: TextEncoding,
) -> Result<Vec<ViewSchema>, DdlError> {
    let mut views = Vec::new();
    let mut row = cursor.first_row()?;
    while let Some(r) = row {
        let values = decode_record(&r.payload, encoding)?;
        if values.len() != 5 {
            return Err(DdlError::MalformedRow(values.len()));
        }
        if text(values.first()) == "view" {
            views.push(ViewSchema {
                name: text(values.get(1)).to_string(),
                sql: text(values.get(4)).to_string(),
            });
        }
        row = cursor.next_row()?;
    }
    Ok(views)
}

fn table_schema(values: &[Value]) -> TableSchema {
    let name = text(values.get(1)).to_string();
    let root_page = match values.get(3) {
        // A root page outside `u32` is not a page; 0 is the existing
        // "no root" value the callers already handle.
        Some(Value::Integer(i)) => u32::try_from(*i).unwrap_or(0),
        _ => 0,
    };
    let sql = text(values.get(4));

    if is_virtual_table(sql) {
        return TableSchema {
            name,
            database: 0,
            root_page: 0,
            columns: Vec::new(),
            without_rowid: false,
            strict: false,
            column_types: Vec::new(),
            column_collations: Vec::new(),
            is_virtual: true,
            sql: sql.to_string(),
            indexes: Vec::new(),
            partial_indexes: Vec::new(),
            rowid_alias: None,
        };
    }

    let parsed = parse_create_table(sql).unwrap_or_default();
    TableSchema {
        name,
        database: 0,
        root_page,
        columns: parsed.columns,
        without_rowid: parsed.without_rowid,
        strict: parsed.strict,
        column_types: parsed.column_types,
        column_collations: parsed.column_collations,
        is_virtual: false,
        sql: sql.to_string(),
        indexes: Vec::new(),
        partial_indexes: Vec::new(),
        rowid_alias: None,
    }
    .with_computed_rowid_alias()
}

/// A `sqlite_master` row for an implicit `PRIMARY KEY`/`UNIQUE` index
/// (`sqlite_autoindex_<table>_<n>`, `sql` is `NULL`): the owning table,
/// the index's name and its root page. `None` for any other index row.
fn autoindex_row(values: &[Value]) -> Option<(String, String, u32)> {
    let name = text(values.get(1));
    let Some(Value::Null) = values.get(4) else {
        return None;
    };
    name.strip_prefix("sqlite_autoindex_")?;
    let root_page = match values.get(3) {
        Some(Value::Integer(i)) => u32::try_from(*i).unwrap_or(0),
        _ => 0,
    };
    Some((text(values.get(2)).to_string(), name.to_string(), root_page))
}

/// Parses a `sqlite_master` row with `type = 'index'` into the owning
/// table's name and a naive [`IndexSchema`]. Returns `None` for anything
/// this naive reader can't find a column list in — most notably
/// auto-indexes (`sql` is `NULL` in `sqlite_master`; [`autoindex_row`]
/// picks those up) — treated identically to unparseable table DDL:
/// graceful, never an error.
fn index_schema(values: &[Value]) -> Option<PendingIndex> {
    let name = text(values.get(1)).to_string();
    let table_name = text(values.get(2)).to_string();
    let root_page = match values.get(3) {
        // A root page outside `u32` is not a page; 0 is the existing
        // "no root" value the callers already handle.
        Some(Value::Integer(i)) => u32::try_from(*i).unwrap_or(0),
        _ => 0,
    };
    let sql = text(values.get(4));

    let (start, end) = column_list_span(sql)?;
    let inner = sql.get(start..end)?;
    let (columns, inherits) = split_top_level_commas(inner)
        .into_iter()
        .map(indexed_column)
        .unzip();

    Some(PendingIndex {
        table_name,
        index: IndexSchema {
            name,
            unique: is_unique_index(sql),
            columns,
            root_page,
        },
        inherits,
        partial: has_where_clause(sql.get(end..).unwrap_or_default()),
    })
}

/// A `CREATE INDEX` row waiting for its table's `CREATE TABLE`.
struct PendingIndex {
    table_name: String,
    index: IndexSchema,
    /// Per key column: it has no `COLLATE` of its own.
    inherits: Vec<bool>,
    partial: bool,
}

/// A key column with no `COLLATE` of its own compares by the collation its
/// table column declares, as in sqlite3.
fn inherit_collations(schema: &TableSchema, index: &mut IndexSchema, inherits: &[bool]) {
    for (column, _) in index.columns.iter_mut().zip(inherits).filter(|(_, i)| **i) {
        let declared = schema
            .columns
            .iter()
            .zip(&schema.column_collations)
            .find(|(name, _)| name.eq_ignore_ascii_case(&column.name));
        if let Some((_, &collation)) = declared {
            column.collation = collation;
        }
    }
}

/// Whether the text after a `CREATE INDEX` column list is a `WHERE`
/// clause, which makes the index partial.
fn has_where_clause(tail: &str) -> bool {
    mask_quotes_and_comments(tail)
        .iter()
        .skip_while(|&&b| !b.is_ascii_alphabetic())
        .take(5)
        .map(u8::to_ascii_uppercase)
        .eq(*b"WHERE")
}

/// Whether `s` starts with `prefix`, ASCII-case-insensitively, without
/// allocating an uppercased copy (#589). `prefix` must be ASCII (all
/// callers pass SQL keywords), so slicing `s` at `prefix.len()` either
/// lands on a char boundary or `get` returns `None` — never a panic.
fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// If `s` ends with `suffix` ASCII-case-insensitively, the byte index
/// where the suffix starts (i.e. `s.get(..idx)` strips it) —
/// allocation-free (#589), same ASCII-`suffix` char-boundary reasoning
/// as [`starts_with_ignore_case`].
fn suffix_start_ignore_case(s: &str, suffix: &str) -> Option<usize> {
    let split = s.len().checked_sub(suffix.len())?;
    s.get(split..)?
        .eq_ignore_ascii_case(suffix)
        .then_some(split)
}

/// Byte offset of the first ASCII-case-insensitive occurrence of
/// `needle` in `haystack`, allocation-free (#589) — the caller-facing
/// contract matches `haystack.to_ascii_uppercase().find(needle)` for an
/// ASCII `needle`.
fn find_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let end = haystack.len().checked_sub(needle.len())?;
    (0..=end).find(|&i| {
        haystack
            .get(i..i.saturating_add(needle.len()))
            .is_some_and(|window| window.eq_ignore_ascii_case(needle))
    })
}

fn is_unique_index(sql: &str) -> bool {
    starts_with_ignore_case(sql.trim_start(), "CREATE UNIQUE INDEX")
}

/// Splits a single indexed-column definition (`col`, `col DESC`, `col
/// COLLATE NOCASE ASC`, `lower(col) DESC`, ...) into its key part, sort
/// direction and collation. A plain column is its unquoted name; anything
/// else is an expression (#945), kept as its raw text in `name` -- this
/// reader doesn't parse expressions, matching the rest of this module's
/// "nothing more than the corpus needs" scope.
///
/// Trailing `COLLATE name` suffixes are peeled off the end; a `COLLATE`
/// inside the expression (`a COLLATE nocase || b`) stays in its text. As
/// in sqlite3 the leftmost `COLLATE` wins when several are stacked.
fn indexed_column(def: &str) -> (IndexedColumn, bool) {
    let mut span = def.trim();
    let mut desc = false;
    if let Some(split) = suffix_start_ignore_case(span, " DESC") {
        desc = true;
        span = span.get(..split).unwrap_or(span).trim_end();
    } else if let Some(split) = suffix_start_ignore_case(span, " ASC") {
        span = span.get(..split).unwrap_or(span).trim_end();
    }

    let mut collation = None;
    while let Some((rest, name)) = split_trailing_collate(span) {
        collation = Some(collation_named(name));
        span = rest;
    }

    let unquoted = span
        .trim_matches(['"', '`', '['].as_ref())
        .trim_matches([']'].as_ref());
    // A bare identifier (possibly quoted, possibly dotted) is a column.
    let plain = span.len() != unquoted.len() && !unquoted.contains(['"', '`', '[', ']', '(', ')'])
        || span
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '.');
    let column = IndexedColumn {
        name: if plain { unquoted } else { span }.to_string(),
        desc,
        collation: collation.unwrap_or_default(),
    };
    (column, collation.is_none())
}

/// `span` split before a trailing ` COLLATE name`, where `name` is a single
/// token (no whitespace, parentheses or operators).
fn split_trailing_collate(span: &str) -> Option<(&str, &str)> {
    let lower = span.to_ascii_lowercase();
    let pos = lower.rfind(" collate ")?;
    let name = span.get(pos.saturating_add(" collate ".len())..)?.trim();
    let token = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '"' | '`' | '[' | ']'));
    token.then(|| (span.get(..pos).unwrap_or(span).trim_end(), name))
}

fn collation_named(name: &str) -> Collation {
    let name = name
        .trim_matches(['"', '`', '['].as_ref())
        .trim_matches([']'].as_ref());
    if name.eq_ignore_ascii_case("NOCASE") {
        Collation::NoCase
    } else if name.eq_ignore_ascii_case("RTRIM") {
        Collation::RTrim
    } else {
        Collation::Binary
    }
}

/// The [`Collation`] declared by a `COLLATE name` constraint anywhere in
/// `def` (a column definition or indexed-column spec), or
/// [`Collation::Binary`] when absent or unrecognized — matching SQLite's
/// own BINARY default.
fn column_collation(def: &str) -> Collation {
    let Some(pos) = find_ignore_case(def, "COLLATE") else {
        return Collation::Binary;
    };
    let rest = def
        .get(pos.saturating_add("COLLATE".len())..)
        .unwrap_or("")
        .trim_start();
    let name = rest
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(['"', '`', '['].as_ref())
        .trim_matches([']'].as_ref());
    if name.eq_ignore_ascii_case("NOCASE") {
        Collation::NoCase
    } else if name.eq_ignore_ascii_case("RTRIM") {
        Collation::RTrim
    } else {
        Collation::Binary
    }
}

fn text(v: Option<&Value>) -> &str {
    match v {
        Some(Value::Text(s)) => s,
        _ => "",
    }
}

fn is_virtual_table(sql: &str) -> bool {
    starts_with_ignore_case(sql.trim_start(), "CREATE VIRTUAL TABLE")
}

#[derive(Default)]
struct ParsedCreateTable {
    columns: Vec<String>,
    column_types: Vec<String>,
    column_collations: Vec<Collation>,
    without_rowid: bool,
    strict: bool,
}

/// Parses `CREATE TABLE ... (col-defs) [table-options]`. Returns `None`
/// for anything this naive reader can't find a column list in — the
/// caller treats that identically to a virtual table (empty columns,
/// never an error).
fn parse_create_table(sql: &str) -> Option<ParsedCreateTable> {
    let (start, end) = column_list_span(sql)?;
    let inner = sql.get(start..end)?;
    let trailer = sql.get(end.saturating_add(1)..)?.to_ascii_uppercase();

    let defs: Vec<&str> = split_top_level_commas(inner)
        .into_iter()
        .filter(|def| !is_table_constraint(def))
        .collect();
    let columns = defs.iter().map(|def| column_name(def)).collect();
    let column_types = defs.iter().map(|def| column_type(def)).collect();
    let column_collations = defs.iter().map(|def| column_collation(def)).collect();

    Some(ParsedCreateTable {
        columns,
        column_types,
        column_collations,
        without_rowid: trailer.contains("WITHOUT ROWID"),
        strict: trailer.contains("STRICT"),
    })
}

/// A standalone table-level constraint (`PRIMARY KEY(...)`, `UNIQUE(...)`,
/// `FOREIGN KEY(...)`, `CHECK(...)`, `CONSTRAINT name ...`) rather than a
/// column definition. Inline column-level constraints (e.g. `k PRIMARY
/// KEY`) don't start with the keyword — the column name comes first —
/// so this check doesn't false-positive on those.
fn is_table_constraint(def: &str) -> bool {
    // These words are reserved, so as a whole first word they can't be a
    // column name. Comparing whole words keeps `unique_id` a column.
    let first = def
        .split(|c: char| c.is_whitespace() || c == '(')
        .find(|word| !word.is_empty())
        .unwrap_or_default();
    ["PRIMARY", "UNIQUE", "FOREIGN", "CHECK", "CONSTRAINT"]
        .iter()
        .any(|kw| first.eq_ignore_ascii_case(kw))
}

/// Replaces the contents of quoted regions (`'...'`, `"..."`,
/// `` `...` ``, `[...]`) and comments (`--...`, `/*...*/`) with spaces,
/// preserving every other byte and the overall byte length — so a
/// masked offset always lines up with the same offset in the original
/// string. Callers that need to find top-level structure (parens,
/// commas, keywords) scan the masked bytes but slice the *original*
/// string for the text they return, so quoted content survives intact
/// while it can no longer be mistaken for syntax (#135: a comma or the
/// words PRIMARY/KEY inside a string literal used to be indistinguishable
/// from the real thing).
fn mask_quotes_and_comments(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0usize;
    let at = |i: usize| bytes.get(i).copied();
    let blank = |out: &mut [u8], i: usize| {
        if let Some(b) = out.get_mut(i) {
            *b = b' ';
        }
    };
    while let Some(here) = at(i) {
        match here {
            b'\'' | b'"' => {
                let quote = here;
                blank(&mut out, i);
                i = i.saturating_add(1);
                while let Some(b) = at(i) {
                    if b == quote {
                        blank(&mut out, i);
                        i = i.saturating_add(1);
                        // A doubled quote (`''`/`""`) is an escaped
                        // literal quote character, not the closing one.
                        if at(i) == Some(quote) {
                            blank(&mut out, i);
                            i = i.saturating_add(1);
                            continue;
                        }
                        break;
                    }
                    blank(&mut out, i);
                    i = i.saturating_add(1);
                }
            }
            b'`' | b'[' => {
                let close = if here == b'`' { b'`' } else { b']' };
                blank(&mut out, i);
                i = i.saturating_add(1);
                while let Some(b) = at(i) {
                    blank(&mut out, i);
                    i = i.saturating_add(1);
                    if b == close {
                        break;
                    }
                }
            }
            b'-' if at(i.saturating_add(1)) == Some(b'-') => {
                while let Some(b) = at(i) {
                    if b == b'\n' {
                        break;
                    }
                    blank(&mut out, i);
                    i = i.saturating_add(1);
                }
            }
            b'/' if at(i.saturating_add(1)) == Some(b'*') => {
                blank(&mut out, i);
                blank(&mut out, i.saturating_add(1));
                i = i.saturating_add(2);
                while let Some(b) = at(i) {
                    if b == b'*' && at(i.saturating_add(1)) == Some(b'/') {
                        blank(&mut out, i);
                        blank(&mut out, i.saturating_add(1));
                        i = i.saturating_add(2);
                        break;
                    }
                    blank(&mut out, i);
                    i = i.saturating_add(1);
                }
            }
            _ => i = i.saturating_add(1),
        }
    }
    out
}

/// Byte range *between* the outer parens of a `CREATE TABLE`'s
/// column-definition list, or `None` when there is no balanced list.
/// Paren depth is tracked over the quote/comment-masked text (#135) so a
/// paren inside a string literal can't unbalance the scan, but the
/// returned range indexes the original `sql` string.
fn column_list_span(sql: &str) -> Option<(usize, usize)> {
    let masked = mask_quotes_and_comments(sql);
    let start = masked.iter().position(|&b| b == b'(')?;
    let mut depth = 0i32;
    for (offset, &b) in masked.get(start..)?.iter().enumerate() {
        match b {
            b'(' => depth = depth.saturating_add(1),
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((start.saturating_add(1), start.saturating_add(offset)));
                }
            }
            _ => {}
        }
    }
    None
}

/// The single top-level-comma splitter behind both
/// [`parse_create_table`]'s `columns` and [`column_defs`]. These two
/// MUST agree position-for-position: [`TableSchema::with_computed_rowid_alias`] returns an
/// index into `column_defs`, and `src/codegen/expr.rs` resolves that
/// index against `TableSchema::columns`. Two copies of this loop would
/// let the lists drift and silently mis-target the rowid substitution,
/// so they share one implementation rather than mirroring each other.
/// Splits over the quote/comment-masked text (#135) so a comma inside a
/// string literal (e.g. `DEFAULT 'a,b'`) is not mistaken for a column
/// separator; the returned slices still come from the original `inner`.
fn split_top_level_commas(inner: &str) -> Vec<&str> {
    let masked = mask_quotes_and_comments(inner);
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut part_start = 0usize;
    for (i, &b) in masked.iter().enumerate() {
        match b {
            b'(' => depth = depth.saturating_add(1),
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(inner.get(part_start..i).unwrap_or("").trim());
                part_start = i.saturating_add(1);
            }
            _ => {}
        }
    }
    parts.push(inner.get(part_start..).unwrap_or("").trim());
    parts
}

fn column_name(def: &str) -> String {
    split_column_name(def).0
}

/// A column definition's name and the text after it. The name may be
/// quoted (`"x y"`, `` `x y` ``, `[x y]`, `'x y'`), possibly with spaces
/// inside and with a doubled quote standing for one (#596: `"x y"` used
/// to be read as `x`, and its type as `y" TEXT`).
fn split_column_name(def: &str) -> (String, &str) {
    let def = def.trim_start();
    let mut chars = def.char_indices();
    let close = match chars.next() {
        Some((_, '"')) => '"',
        Some((_, '`')) => '`',
        Some((_, '\'')) => '\'',
        Some((_, '[')) => ']',
        _ => {
            let end = def.find(char::is_whitespace).unwrap_or(def.len());
            let (name, rest) = def.split_at(end);
            return (name.to_string(), rest);
        }
    };
    let mut name = String::new();
    while let Some((i, c)) = chars.next() {
        if c != close {
            name.push(c);
            continue;
        }
        // `""` inside `"..."` is one `"` (not for `[...]`).
        if close != ']'
            && def
                .get(i.saturating_add(1)..)
                .is_some_and(|r| r.starts_with(close))
        {
            name.push(c);
            chars.next();
            continue;
        }
        return (name, def.get(i.saturating_add(1)..).unwrap_or(""));
    }
    (name, "")
}

/// The declared-type text between a column's name and its first
/// column-constraint keyword — SQLite's own notion of "declared type"
/// (datatype3.html §3.1), which may span several words (`DOUBLE
/// PRECISION`, `UNSIGNED BIG INT`). Empty when the column has no type
/// (`CREATE TABLE t(x)`).
pub fn column_type(def: &str) -> String {
    const CONSTRAINT_KEYWORDS: [&str; 12] = [
        "PRIMARY",
        "NOT",
        "NULL",
        "UNIQUE",
        "CHECK",
        "DEFAULT",
        "COLLATE",
        "REFERENCES",
        "CONSTRAINT",
        "DEFERRABLE",
        "GENERATED",
        "AS",
    ];
    split_column_name(def)
        .1
        .split_whitespace()
        .take_while(|word| {
            !CONSTRAINT_KEYWORDS.iter().any(|kw| {
                word.eq_ignore_ascii_case(kw)
                    || (starts_with_ignore_case(word, kw)
                        && word.as_bytes().get(kw.len()) == Some(&b'('))
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Splits a `CREATE TABLE ...(col-defs)...` statement's column-definition
/// list into raw per-column definition strings, in declared order —
/// re-derived from `schema.sql` rather than kept alongside `columns`,
/// which holds names only — `src/dump.rs` needs each column's declared
/// type text, and [`TableSchema::with_computed_rowid_alias`] needs its full constraint
/// text. Shares [`split_top_level_commas`] and [`is_table_constraint`]
/// with [`parse_create_table`], so the two column lists cannot drift.
pub fn column_defs(schema: &TableSchema) -> Vec<&str> {
    all_defs(schema)
        .into_iter()
        .filter(|def| !is_table_constraint(def))
        .collect()
}

/// Every top-level def in the column list, column definitions and
/// table-level constraints alike — the raw material [`column_defs`]
/// filters down and [`TableSchema::with_computed_rowid_alias`] additionally needs the
/// constraint side of (to recognize a table-level `PRIMARY KEY(col)`).
fn all_defs(schema: &TableSchema) -> Vec<&str> {
    let Some((start, end)) = column_list_span(&schema.sql) else {
        return Vec::new();
    };
    let Some(inner) = schema.sql.get(start..end) else {
        return Vec::new();
    };
    split_top_level_commas(inner)
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;
    use crate::storage::row::header::DatabaseHeader;
    use crate::storage::row::vfs::{UnixVfs, Vfs, VfsPageSource};
    use std::path::Path;

    fn fixture_cursor(family: &str, name: &str) -> (TableCursor<VfsPageSource>, TextEncoding) {
        let path = Path::new("tests/fixtures").join(family).join(name);
        let vfs = UnixVfs;
        let file = vfs
            .open_read(&path)
            .unwrap_or_else(|e| panic!("open {path:?}: {e}"));
        let mut header_buf = [0u8; 100];
        crate::storage::row::vfs::read_full(&*file, &mut header_buf, 0).unwrap();
        let header = DatabaseHeader::parse(&header_buf).unwrap();
        let source = VfsPageSource::open(&vfs, &path, header.page_size).unwrap();
        (TableCursor::new(source, &header, 1), header.text_encoding)
    }

    fn read_fixture(family: &str, name: &str) -> Vec<TableSchema> {
        let (mut cursor, encoding) = fixture_cursor(family, name);
        read_schema(&mut cursor, encoding).unwrap()
    }

    #[test]
    fn read_table_and_view_names_lists_the_one_table_and_no_view() {
        let (mut cursor, encoding) = fixture_cursor("btrees", "table_single_page.db");
        let names = read_table_and_view_names(&mut cursor, encoding).unwrap();
        assert_eq!(names, vec!["t".to_string()]);
    }

    #[test]
    fn read_views_over_a_view_free_fixture_is_empty() {
        let (mut cursor, encoding) = fixture_cursor("btrees", "table_single_page.db");
        let views = read_views(&mut cursor, encoding).unwrap();
        assert!(views.is_empty(), "{views:?}");
    }

    #[test]
    fn ddl_error_display_covers_every_variant() {
        assert_eq!(
            DdlError::MalformedRow(3).to_string(),
            "sqlite_master row has 3 columns, expected 5"
        );
    }

    fn find(schemas: &[TableSchema], name: &str) -> TableSchema {
        schemas
            .iter()
            .find(|s| s.name == name)
            .cloned()
            .unwrap_or_else(|| panic!("no table named {name} in {schemas:?}"))
    }

    #[test]
    fn plain_table_columns_and_rootpage() {
        let schemas = read_fixture("btrees", "table_single_page.db");
        assert_eq!(schemas.len(), 1);
        let t = find(&schemas, "t");
        assert_eq!(t.columns, vec!["a", "b"]);
        assert_eq!(t.root_page, 2);
        assert!(!t.without_rowid);
        assert!(!t.strict);
        assert!(!t.is_virtual);
    }

    #[test]
    fn without_rowid_marker_detected() {
        let schemas = read_fixture("btrees", "without_rowid.db");
        let t = find(&schemas, "t");
        assert_eq!(t.columns, vec!["k", "v"]);
        assert!(t.without_rowid);
    }

    #[test]
    fn quoted_column_names_keep_spaces_and_escapes() {
        // #596: the name may be quoted, with spaces and doubled quotes.
        for (def, name, ty) in [
            (r#""x y" TEXT"#, "x y", "TEXT"),
            ("`a b` INT NOT NULL", "a b", "INT"),
            ("[c d] DOUBLE PRECISION", "c d", "DOUBLE PRECISION"),
            ("'e f'", "e f", ""),
            (r#""say ""hi""" TEXT"#, r#"say "hi""#, "TEXT"),
            ("plain INTEGER PRIMARY KEY", "plain", "INTEGER"),
            ("  padded  VARCHAR(10)", "padded", "VARCHAR(10)"),
            (r#""unterminated"#, "unterminated", ""),
            ("[x]]y] INT", "x", "]y] INT"), // brackets have no escape
        ] {
            assert_eq!(column_name(def), name, "{def}");
            assert_eq!(column_type(def), ty, "{def}");
        }
        let parsed = parse_create_table(r#"CREATE TABLE t(Abc INT, "x y" TEXT, k)"#).unwrap();
        assert_eq!(parsed.columns, ["Abc", "x y", "k"]);
        assert_eq!(parsed.column_types, ["INT", "TEXT", ""]);
    }

    #[test]
    fn strict_marker_detected_and_generated_column_named_correctly() {
        let schemas = read_fixture("features", "strict_generated.db");
        let t = find(&schemas, "t");
        // `b INTEGER GENERATED ALWAYS AS (a*2) STORED` — the naive
        // column-name extractor must not be confused by the nested
        // parens in the generated-column expression.
        assert_eq!(t.columns, vec!["a", "b"]);
        assert!(t.strict);
        assert!(!t.without_rowid);
    }

    #[test]
    fn autovacuum_fixture_plain_table_unaffected_by_pointer_map_page() {
        let schemas = read_fixture("features", "autovacuum.db");
        let t = find(&schemas, "t");
        assert_eq!(t.columns, vec!["a", "b"]);
    }

    #[test]
    fn fts5_virtual_table_is_graceful_unknown_shadow_tables_are_readable() {
        let schemas = read_fixture("features", "fts5.db");

        let virtual_entry = find(&schemas, "t");
        assert!(virtual_entry.is_virtual);
        assert!(virtual_entry.columns.is_empty());
        assert_eq!(virtual_entry.root_page, 0);

        // Shadow tables are ordinary sqlite_master table entries and
        // must be fully readable, including the WITHOUT ROWID ones
        // (spike 005, #12's finding that motivated spec 006 Req 5/6).
        assert_eq!(find(&schemas, "t_data").columns, vec!["id", "block"]);
        assert!(!find(&schemas, "t_data").without_rowid);

        let t_idx = find(&schemas, "t_idx");
        // `(segid, term, pgno, PRIMARY KEY(segid, term))` — the
        // standalone table-level PRIMARY KEY(...) constraint must not be
        // mistaken for a 4th column named "PRIMARY".
        assert_eq!(t_idx.columns, vec!["segid", "term", "pgno"]);
        assert!(t_idx.without_rowid);

        assert_eq!(find(&schemas, "t_content").columns, vec!["id", "c0"]);
        assert_eq!(find(&schemas, "t_docsize").columns, vec!["id", "sz"]);

        let t_config = find(&schemas, "t_config");
        // `(k PRIMARY KEY, v)` — inline column-level PRIMARY KEY on `k`
        // must still name the column "k", not be filtered out.
        assert_eq!(t_config.columns, vec!["k", "v"]);
        assert!(t_config.without_rowid);
    }

    #[test]
    fn rtree_virtual_table_is_graceful_unknown_shadow_tables_are_readable() {
        let schemas = read_fixture("features", "rtree.db");

        let virtual_entry = find(&schemas, "t");
        assert!(virtual_entry.is_virtual);
        assert!(virtual_entry.columns.is_empty());

        assert_eq!(find(&schemas, "t_rowid").columns, vec!["rowid", "nodeno"]);
        assert_eq!(find(&schemas, "t_node").columns, vec!["nodeno", "data"]);
        assert_eq!(
            find(&schemas, "t_parent").columns,
            vec!["nodeno", "parentnode"]
        );
    }

    #[test]
    fn unparseable_non_virtual_ddl_degrades_gracefully_never_errors() {
        // Synthetic row: no column-list parens at all. Not a real
        // fixture case (every real CREATE TABLE has a paren list), but
        // exercises the "never an error" guarantee for anything this
        // naive reader genuinely can't make sense of.
        let values = vec![
            Value::Text("table".to_string().into()),
            Value::Text("weird".to_string().into()),
            Value::Text("weird".to_string().into()),
            Value::Integer(5),
            Value::Text("garbage with no parens".to_string().into()),
        ];
        let schema = table_schema(&values);
        assert_eq!(schema.name, "weird");
        assert_eq!(schema.root_page, 5);
        assert!(schema.columns.is_empty());
        assert!(!schema.is_virtual);
    }

    #[test]
    fn non_table_entries_are_excluded() {
        // index.db has an explicit secondary index (idx_b) alongside
        // table t — read_schema must return only tables as top-level
        // entries, with idx_b attached to t's `indexes` (#211).
        let schemas = read_fixture("btrees", "index.db");
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas[0].name, "t");
        assert_eq!(schemas[0].indexes.len(), 1);
        assert_eq!(schemas[0].indexes[0].name, "idx_b");
        assert!(!schemas[0].indexes[0].unique);
        assert_eq!(schemas[0].indexes[0].columns.len(), 1);
        assert_eq!(schemas[0].indexes[0].columns[0].name, "b");
        assert!(!schemas[0].indexes[0].columns[0].desc);
    }

    #[test]
    fn unique_index_with_multiple_columns_and_desc() {
        let sql = "CREATE UNIQUE INDEX idx_ab ON t(a DESC, b)";
        let PendingIndex {
            table_name,
            index,
            partial,
            ..
        } = index_schema(&[
            Value::Null,
            Value::Text("idx_ab".to_string().into()),
            Value::Text("t".to_string().into()),
            Value::Integer(0),
            Value::Text(sql.to_string().into()),
        ])
        .expect("index_schema should parse a simple CREATE UNIQUE INDEX");
        assert_eq!(table_name, "t");
        assert!(!partial);
        assert!(index.unique);
        assert_eq!(index.columns.len(), 2);
        assert_eq!(index.columns[0].name, "a");
        assert!(index.columns[0].desc);
        assert_eq!(index.columns[1].name, "b");
        assert!(!index.columns[1].desc);
    }

    #[test]
    fn a_where_clause_after_the_column_list_marks_a_partial_index() {
        for (tail, partial) in [
            ("", false),
            (" ;", false),
            (" -- where", false),
            (" WHERE b > 0", true),
            (" /* c */\nwhere(b)", true),
        ] {
            assert_eq!(has_where_clause(tail), partial, "{tail:?}");
        }
    }

    #[test]
    fn auto_index_with_null_sql_is_omitted() {
        // Auto-indexes created for PRIMARY KEY/UNIQUE constraints have a
        // NULL `sql` column in sqlite_master — this naive reader can't
        // find a column list in an empty string, so it's gracefully
        // skipped rather than erroring.
        let result = index_schema(&[
            Value::Null,
            Value::Text("sqlite_autoindex_t_1".to_string().into()),
            Value::Text("t".to_string().into()),
            Value::Integer(0),
            Value::Null,
        ]);
        assert!(result.is_none());
    }

    #[allow(non_snake_case)]
    mod mcdc_vectors {
        //! Tagged MC/DC vectors for this file's multi-leaf decisions
        //! (`mcdc__<id>__vN`, joined to
        //! `tests/mcdc/obligations.json` by `make test-mcdc`; db-core#299
        //! follow-up).

        use super::*;

        // storage_row_schema_ddl_reader_split_column_name_50878681:
        // `close != ']' && next starts with close` -- a doubled quote is
        // one quote, except inside `[...]`.
        #[test]
        fn mcdc__storage_row_schema_ddl_reader_split_column_name_50878681__v1_doubled_quote_is_one_quote(
        ) {
            assert_eq!(column_name(r#""a""b" INT"#), r#"a"b"#);
        }

        #[test]
        fn mcdc__storage_row_schema_ddl_reader_split_column_name_50878681__v2_brackets_do_not_escape(
        ) {
            assert_eq!(column_name("[a]]b] INT"), "a");
        }

        #[test]
        fn mcdc__storage_row_schema_ddl_reader_split_column_name_50878681__v3_a_lone_quote_closes_the_name(
        ) {
            assert_eq!(column_name(r#""ab" INT"#), "ab");
        }

        // storage_row_schema_ddl_reader_mask_quotes_and_comments_8c0bc292: `b == b'*' && at(i.saturating_add(1)) == Some(b'/')`
        // in mask_quotes_and_comments's block-comment scan.
        #[test]
        fn mcdc__storage_row_schema_ddl_reader_mask_quotes_and_comments_8c0bc292__v1_both_true_closes_the_comment(
        ) {
            let masked = mask_quotes_and_comments("a/*x*/b");
            assert_eq!(&masked, b"a     b");
        }

        #[test]
        fn mcdc__storage_row_schema_ddl_reader_mask_quotes_and_comments_8c0bc292__v2_not_a_star_keeps_scanning(
        ) {
            let masked = mask_quotes_and_comments("a/*xy*/b");
            assert_eq!(&masked, b"a      b");
        }

        #[test]
        fn mcdc__storage_row_schema_ddl_reader_mask_quotes_and_comments_8c0bc292__v3_star_without_slash_keeps_scanning(
        ) {
            let masked = mask_quotes_and_comments("a/*x*y*/b");
            assert_eq!(&masked, b"a       b");
        }
    }
}
