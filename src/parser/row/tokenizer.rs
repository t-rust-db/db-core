// Copyright 2026 Schuberg Philis
// SPDX-License-Identifier: Apache-2.0
//! sqlite-rs's tokenizer (`src/parser/tokenizer.rs`), migrated in
//! unchanged (see `#23`, `ADR 0002`) as the first real piece of
//! `crate::parser::row`. Converts SQL source text into a stream of
//! [`Token`]s, each carrying a [`crate::parser::Span`] for error reporting.
//! Malformed input never panics: it produces a [`TokenKind::Error`]
//! token and scanning continues.
//!
//! Uses this crate's own [`crate::parser::Span`] (shared with [`super::super::column`])
//! rather than a second, duplicate `Span` type -- field-for-field
//! identical to sqlite-rs's own, so this is a pure substitution, not a
//! shape change.

use crate::parser::Span;

/// A single lexed unit of SQL source: its [`TokenKind`] plus the [`Span`]
/// it occupies in the original text.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    /// The kind of token and any associated literal value.
    pub kind: TokenKind,
    /// Source location this token was scanned from.
    pub span: Span,
}

/// A `?NNN`/`:name`/`@name`/`$name` bind parameter, per spec 002-parser
/// Requirement 1's "Tokenize parameters" scenario (5 distinct kinds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Param {
    /// Bare `?`.
    Anonymous,
    /// `?NNN`.
    Numbered(u32),
    /// `:name`.
    Colon(String),
    /// `@name`.
    At(String),
    /// `$name`.
    Dollar(String),
}

/// The kind of a scanned [`Token`], carrying any literal value it holds.
///
/// `Blob`/`Param` are boxed: both are rare token kinds, but `Vec<u8>`
/// and `Param` (which itself carries a `String`) are wide enough that
/// leaving them inline roughly doubles every `TokenKind`'s size to
/// match the widest variant — boxing shrinks the common case (`Eq`,
/// punctuation, small literals) accordingly. See
/// `test_token_kind_size` below for the enforced bound.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // Literals
    /// Integer literal.
    Integer(i64),
    /// Floating-point literal and its source text (#1027).
    Float(f64, Box<str>),
    /// String literal (quotes stripped, escapes resolved).
    String(String),
    /// `X'...'` blob literal, decoded to raw bytes.
    Blob(Box<Vec<u8>>),
    /// The `NULL` literal.
    Null,
    /// The `TRUE` literal.
    True,
    /// The `FALSE` literal.
    False,

    /// An unquoted or quoted identifier (table/column/etc. name).
    Identifier(String),
    /// A reserved SQL keyword.
    Keyword(Keyword),
    /// A bind parameter (`?`, `?NNN`, `:name`, `@name`, `$name`).
    Param(Box<Param>),

    // Punctuation / operators
    /// `*`
    Star,
    /// `,`
    Comma,
    /// `;`
    Semicolon,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[` opening a subscript (`m['k']`); only in subscript mode
    /// ([`Tokenizer::tokenize_with_subscripts`]), where `[` right after an
    /// expression is not a bracket-quoted identifier (#621).
    LBracket,
    /// `]` closing a subscript.
    RBracket,
    /// `::`, the cast operator, in the column dialect only
    /// ([`Tokenizer::tokenize_with_subscripts`], #948); in sqlite3's a `:`
    /// starts a named parameter.
    DoubleColon,
    /// `ILIKE`, case-insensitive `LIKE`: a word only in the column dialect
    /// ([`Tokenizer::tokenize_with_subscripts`], #679), where it is
    /// DuckDB's operator; in sqlite3's dialect it stays an identifier.
    Ilike,
    /// `EXTRACT`: a word only in the column dialect
    /// ([`Tokenizer::tokenize_with_subscripts`], #1046), where
    /// `EXTRACT(part FROM x)` is DuckDB's `date_part`; in sqlite3's
    /// dialect it stays an identifier and fails as an unknown function.
    Extract,
    /// `.`
    Dot,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `=` or `==`
    Eq,
    /// `!=` or `<>`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `||`
    Concat,
    /// `->`
    Arrow,
    /// `->>`
    ArrowArrow,
    /// `&`
    BitAnd,
    /// `|`
    BitOr,
    /// `~`
    BitNot,
    /// `<<`
    Shl,
    /// `>>`
    Shr,

    /// Malformed input; `String` is a human-readable reason.
    Error(String),
    /// End of input.
    Eof,
}

/// SQLite reserved words, excluding `NULL`/`TRUE`/`FALSE` which get
/// their own [`TokenKind`] literal variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum Keyword {
    /// The `ABORT` keyword.
    ABORT,
    /// The `ACTION` keyword.
    ACTION,
    /// The `ADD` keyword.
    ADD,
    /// The `AFTER` keyword.
    AFTER,
    /// The `ALL` keyword.
    ALL,
    /// The `ALTER` keyword.
    ALTER,
    /// The `ALWAYS` keyword.
    ALWAYS,
    /// The `ANALYZE` keyword.
    ANALYZE,
    /// The `AND` keyword.
    AND,
    /// The `AS` keyword.
    AS,
    /// The `ASC` keyword.
    ASC,
    /// The `ATTACH` keyword.
    ATTACH,
    /// The `AUTOINCREMENT` keyword.
    AUTOINCREMENT,
    /// The `BEFORE` keyword.
    BEFORE,
    /// The `BEGIN` keyword.
    BEGIN,
    /// The `BETWEEN` keyword.
    BETWEEN,
    /// The `BY` keyword.
    BY,
    /// The `CASCADE` keyword.
    CASCADE,
    /// The `CASE` keyword.
    CASE,
    /// The `CAST` keyword.
    CAST,
    /// The `CHECK` keyword.
    CHECK,
    /// The `COLLATE` keyword.
    COLLATE,
    /// The `COLUMN` keyword.
    COLUMN,
    /// The `COMMIT` keyword.
    COMMIT,
    /// The `CONFLICT` keyword.
    CONFLICT,
    /// The `CONSTRAINT` keyword.
    CONSTRAINT,
    /// The `CREATE` keyword.
    CREATE,
    /// The `CROSS` keyword.
    CROSS,
    /// The `CURRENT` keyword.
    CURRENT,
    /// The `CURRENT_DATE` keyword.
    CURRENT_DATE,
    /// The `CURRENT_TIME` keyword.
    CURRENT_TIME,
    /// The `CURRENT_TIMESTAMP` keyword.
    CURRENT_TIMESTAMP,
    /// The `DATABASE` keyword.
    DATABASE,
    /// The `DEFAULT` keyword.
    DEFAULT,
    /// The `DEFERRABLE` keyword.
    DEFERRABLE,
    /// The `DEFERRED` keyword.
    DEFERRED,
    /// The `DELETE` keyword.
    DELETE,
    /// The `DESC` keyword.
    DESC,
    /// The `DETACH` keyword.
    DETACH,
    /// The `DISTINCT` keyword.
    DISTINCT,
    /// The `DO` keyword.
    DO,
    /// The `DROP` keyword.
    DROP,
    /// The `EACH` keyword.
    EACH,
    /// The `ELSE` keyword.
    ELSE,
    /// The `END` keyword.
    END,
    /// The `ESCAPE` keyword.
    ESCAPE,
    /// The `EXCEPT` keyword.
    EXCEPT,
    /// The `EXCLUDE` keyword.
    EXCLUDE,
    /// The `EXCLUSIVE` keyword.
    EXCLUSIVE,
    /// The `EXISTS` keyword.
    EXISTS,
    /// The `EXPLAIN` keyword.
    EXPLAIN,
    /// The `FAIL` keyword.
    FAIL,
    /// The `FILTER` keyword.
    FILTER,
    /// The `FIRST` keyword.
    FIRST,
    /// The `FOLLOWING` keyword.
    FOLLOWING,
    /// The `FOR` keyword.
    FOR,
    /// The `FOREIGN` keyword.
    FOREIGN,
    /// The `FROM` keyword.
    FROM,
    /// The `FULL` keyword.
    FULL,
    /// The `GENERATED` keyword.
    GENERATED,
    /// The `GLOB` keyword.
    GLOB,
    /// The `GROUP` keyword.
    GROUP,
    /// The `GROUPS` keyword.
    GROUPS,
    /// The `HAVING` keyword.
    HAVING,
    /// The `IF` keyword.
    IF,
    /// The `IGNORE` keyword.
    IGNORE,
    /// The `IMMEDIATE` keyword.
    IMMEDIATE,
    /// The `IN` keyword.
    IN,
    /// The `INDEX` keyword.
    INDEX,
    /// The `INDEXED` keyword.
    INDEXED,
    /// The `INITIALLY` keyword.
    INITIALLY,
    /// The `INNER` keyword.
    INNER,
    /// The `INSERT` keyword.
    INSERT,
    /// The `INSTEAD` keyword.
    INSTEAD,
    /// The `INTERSECT` keyword.
    INTERSECT,
    /// The `INTO` keyword.
    INTO,
    /// The `IS` keyword.
    IS,
    /// The `ISNULL` keyword.
    ISNULL,
    /// The `JOIN` keyword.
    JOIN,
    /// The `KEY` keyword.
    KEY,
    /// The `LAST` keyword.
    LAST,
    /// The `LEFT` keyword.
    LEFT,
    /// The `LIKE` keyword.
    LIKE,
    /// The `LIMIT` keyword.
    LIMIT,
    /// The `MATCH` keyword.
    MATCH,
    /// The `MATERIALIZED` keyword.
    MATERIALIZED,
    /// The `NATURAL` keyword.
    NATURAL,
    /// The `NO` keyword.
    NO,
    /// The `NOT` keyword.
    NOT,
    /// The `NOTHING` keyword.
    NOTHING,
    /// The `NOTNULL` keyword.
    NOTNULL,
    /// The `NULLS` keyword.
    NULLS,
    /// The `OF` keyword.
    OF,
    /// The `OFFSET` keyword.
    OFFSET,
    /// The `ON` keyword.
    ON,
    /// The `OR` keyword.
    OR,
    /// The `ORDER` keyword.
    ORDER,
    /// The `OTHERS` keyword.
    OTHERS,
    /// The `OUTER` keyword.
    OUTER,
    /// The `OVER` keyword.
    OVER,
    /// The `PARTITION` keyword.
    PARTITION,
    /// The `PLAN` keyword.
    PLAN,
    /// The `PRAGMA` keyword.
    PRAGMA,
    /// The `PRECEDING` keyword.
    PRECEDING,
    /// The `PRIMARY` keyword.
    PRIMARY,
    /// The `QUERY` keyword.
    QUERY,
    /// The `RAISE` keyword.
    RAISE,
    /// The `RANGE` keyword.
    RANGE,
    /// The `RECURSIVE` keyword.
    RECURSIVE,
    /// The `REFERENCES` keyword.
    REFERENCES,
    /// The `REGEXP` keyword.
    REGEXP,
    /// The `REINDEX` keyword.
    REINDEX,
    /// The `RELEASE` keyword.
    RELEASE,
    /// The `RENAME` keyword.
    RENAME,
    /// The `REPLACE` keyword.
    REPLACE,
    /// The `RESTRICT` keyword.
    RESTRICT,
    /// The `RETURNING` keyword.
    RETURNING,
    /// The `RIGHT` keyword.
    RIGHT,
    /// The `ROLLBACK` keyword.
    ROLLBACK,
    /// The `ROW` keyword.
    ROW,
    /// The `ROWS` keyword.
    ROWS,
    /// The `SAVEPOINT` keyword.
    SAVEPOINT,
    /// The `SELECT` keyword.
    SELECT,
    /// The `SET` keyword.
    SET,
    /// The `SINCE` keyword (ADR 0018 stream scope).
    SINCE,
    /// The `TABLE` keyword.
    TABLE,
    /// The `TEMP` keyword.
    TEMP,
    /// The `TEMPORARY` keyword.
    TEMPORARY,
    /// The `THEN` keyword.
    THEN,
    /// The `TIES` keyword.
    TIES,
    /// The `TO` keyword.
    TO,
    /// The `TRANSACTION` keyword.
    TRANSACTION,
    /// The `TRIGGER` keyword.
    TRIGGER,
    /// The `UNBOUNDED` keyword.
    UNBOUNDED,
    /// The `UNION` keyword.
    UNION,
    /// The `UNIQUE` keyword.
    UNIQUE,
    /// The `UNTIL` keyword (ADR 0018 stream scope).
    UNTIL,
    /// The `UPDATE` keyword.
    UPDATE,
    /// The `USING` keyword.
    USING,
    /// The `VACUUM` keyword.
    VACUUM,
    /// The `VALUES` keyword.
    VALUES,
    /// The `VIEW` keyword.
    VIEW,
    /// The `VIRTUAL` keyword.
    VIRTUAL,
    /// The `WHEN` keyword.
    WHEN,
    /// The `WHERE` keyword.
    WHERE,
    /// The `WINDOW` keyword.
    WINDOW,
    /// The `WITH` keyword.
    WITH,
    /// The `WITHOUT` keyword.
    WITHOUT,
}

/// (uppercased keyword text, variant) sorted by text for binary search.
/// `NULL`/`TRUE`/`FALSE` are intentionally absent — see [`lookup_word`].
const KEYWORDS: &[(&str, Keyword)] = &[
    ("ABORT", Keyword::ABORT),
    ("ACTION", Keyword::ACTION),
    ("ADD", Keyword::ADD),
    ("AFTER", Keyword::AFTER),
    ("ALL", Keyword::ALL),
    ("ALTER", Keyword::ALTER),
    ("ALWAYS", Keyword::ALWAYS),
    ("ANALYZE", Keyword::ANALYZE),
    ("AND", Keyword::AND),
    ("AS", Keyword::AS),
    ("ASC", Keyword::ASC),
    ("ATTACH", Keyword::ATTACH),
    ("AUTOINCREMENT", Keyword::AUTOINCREMENT),
    ("BEFORE", Keyword::BEFORE),
    ("BEGIN", Keyword::BEGIN),
    ("BETWEEN", Keyword::BETWEEN),
    ("BY", Keyword::BY),
    ("CASCADE", Keyword::CASCADE),
    ("CASE", Keyword::CASE),
    ("CAST", Keyword::CAST),
    ("CHECK", Keyword::CHECK),
    ("COLLATE", Keyword::COLLATE),
    ("COLUMN", Keyword::COLUMN),
    ("COMMIT", Keyword::COMMIT),
    ("CONFLICT", Keyword::CONFLICT),
    ("CONSTRAINT", Keyword::CONSTRAINT),
    ("CREATE", Keyword::CREATE),
    ("CROSS", Keyword::CROSS),
    ("CURRENT", Keyword::CURRENT),
    ("CURRENT_DATE", Keyword::CURRENT_DATE),
    ("CURRENT_TIME", Keyword::CURRENT_TIME),
    ("CURRENT_TIMESTAMP", Keyword::CURRENT_TIMESTAMP),
    ("DATABASE", Keyword::DATABASE),
    ("DEFAULT", Keyword::DEFAULT),
    ("DEFERRABLE", Keyword::DEFERRABLE),
    ("DEFERRED", Keyword::DEFERRED),
    ("DELETE", Keyword::DELETE),
    ("DESC", Keyword::DESC),
    ("DETACH", Keyword::DETACH),
    ("DISTINCT", Keyword::DISTINCT),
    ("DO", Keyword::DO),
    ("DROP", Keyword::DROP),
    ("EACH", Keyword::EACH),
    ("ELSE", Keyword::ELSE),
    ("END", Keyword::END),
    ("ESCAPE", Keyword::ESCAPE),
    ("EXCEPT", Keyword::EXCEPT),
    ("EXCLUDE", Keyword::EXCLUDE),
    ("EXCLUSIVE", Keyword::EXCLUSIVE),
    ("EXISTS", Keyword::EXISTS),
    ("EXPLAIN", Keyword::EXPLAIN),
    ("FAIL", Keyword::FAIL),
    ("FILTER", Keyword::FILTER),
    ("FIRST", Keyword::FIRST),
    ("FOLLOWING", Keyword::FOLLOWING),
    ("FOR", Keyword::FOR),
    ("FOREIGN", Keyword::FOREIGN),
    ("FROM", Keyword::FROM),
    ("FULL", Keyword::FULL),
    ("GENERATED", Keyword::GENERATED),
    ("GLOB", Keyword::GLOB),
    ("GROUP", Keyword::GROUP),
    ("GROUPS", Keyword::GROUPS),
    ("HAVING", Keyword::HAVING),
    ("IF", Keyword::IF),
    ("IGNORE", Keyword::IGNORE),
    ("IMMEDIATE", Keyword::IMMEDIATE),
    ("IN", Keyword::IN),
    ("INDEX", Keyword::INDEX),
    ("INDEXED", Keyword::INDEXED),
    ("INITIALLY", Keyword::INITIALLY),
    ("INNER", Keyword::INNER),
    ("INSERT", Keyword::INSERT),
    ("INSTEAD", Keyword::INSTEAD),
    ("INTERSECT", Keyword::INTERSECT),
    ("INTO", Keyword::INTO),
    ("IS", Keyword::IS),
    ("ISNULL", Keyword::ISNULL),
    ("JOIN", Keyword::JOIN),
    // Deliberately not reserved (#71): unlike SQLite's real grammar, this
    // tokenizer has no LALR-style keyword-as-identifier fallback, so
    // reserving `KEY` here made it unusable as a column name (e.g.
    // `regions.key`) anywhere `parser::column`'s shared grammar is used.
    // `KEY` only matters syntactically in `PRIMARY KEY` (see
    // `Parser::expect_bareword_ci`, `grammar.rs`), which never needed a
    // dedicated token: it's tokenized as a plain identifier instead.
    ("LAST", Keyword::LAST),
    ("LEFT", Keyword::LEFT),
    ("LIKE", Keyword::LIKE),
    ("LIMIT", Keyword::LIMIT),
    ("MATCH", Keyword::MATCH),
    ("MATERIALIZED", Keyword::MATERIALIZED),
    ("NATURAL", Keyword::NATURAL),
    ("NO", Keyword::NO),
    ("NOT", Keyword::NOT),
    ("NOTHING", Keyword::NOTHING),
    ("NOTNULL", Keyword::NOTNULL),
    ("NULLS", Keyword::NULLS),
    ("OF", Keyword::OF),
    ("OFFSET", Keyword::OFFSET),
    ("ON", Keyword::ON),
    ("OR", Keyword::OR),
    ("ORDER", Keyword::ORDER),
    ("OTHERS", Keyword::OTHERS),
    ("OUTER", Keyword::OUTER),
    ("OVER", Keyword::OVER),
    ("PARTITION", Keyword::PARTITION),
    ("PLAN", Keyword::PLAN),
    ("PRAGMA", Keyword::PRAGMA),
    ("PRECEDING", Keyword::PRECEDING),
    ("PRIMARY", Keyword::PRIMARY),
    ("QUERY", Keyword::QUERY),
    ("RAISE", Keyword::RAISE),
    ("RANGE", Keyword::RANGE),
    ("RECURSIVE", Keyword::RECURSIVE),
    ("REFERENCES", Keyword::REFERENCES),
    ("REGEXP", Keyword::REGEXP),
    ("REINDEX", Keyword::REINDEX),
    ("RELEASE", Keyword::RELEASE),
    ("RENAME", Keyword::RENAME),
    ("REPLACE", Keyword::REPLACE),
    ("RESTRICT", Keyword::RESTRICT),
    ("RETURNING", Keyword::RETURNING),
    ("RIGHT", Keyword::RIGHT),
    ("ROLLBACK", Keyword::ROLLBACK),
    ("ROW", Keyword::ROW),
    ("ROWS", Keyword::ROWS),
    ("SAVEPOINT", Keyword::SAVEPOINT),
    ("SELECT", Keyword::SELECT),
    ("SET", Keyword::SET),
    ("SINCE", Keyword::SINCE),
    ("TABLE", Keyword::TABLE),
    ("TEMP", Keyword::TEMP),
    ("TEMPORARY", Keyword::TEMPORARY),
    ("THEN", Keyword::THEN),
    ("TIES", Keyword::TIES),
    ("TO", Keyword::TO),
    ("TRANSACTION", Keyword::TRANSACTION),
    ("TRIGGER", Keyword::TRIGGER),
    ("UNBOUNDED", Keyword::UNBOUNDED),
    ("UNION", Keyword::UNION),
    ("UNIQUE", Keyword::UNIQUE),
    ("UNTIL", Keyword::UNTIL),
    ("UPDATE", Keyword::UPDATE),
    ("USING", Keyword::USING),
    ("VACUUM", Keyword::VACUUM),
    ("VALUES", Keyword::VALUES),
    ("VIEW", Keyword::VIEW),
    ("VIRTUAL", Keyword::VIRTUAL),
    ("WHEN", Keyword::WHEN),
    ("WHERE", Keyword::WHERE),
    ("WINDOW", Keyword::WINDOW),
    ("WITH", Keyword::WITH),
    ("WITHOUT", Keyword::WITHOUT),
];

/// Every keyword's canonical (uppercase) spelling, `NULL`/`TRUE`/
/// `FALSE` included even though [`KEYWORDS`] itself omits them (they're
/// tokenized as their own `TokenKind` variants, not `Keyword`, per
/// [`lookup_word`]) -- the single source of truth for "what is a SQL
/// keyword here," so a client-side completion popup (t-rust-db/
/// db-studio#46) or highlighter doesn't need its own hand-maintained
/// copy that can drift from what this tokenizer actually accepts.
pub fn keyword_names() -> impl Iterator<Item = &'static str> {
    KEYWORDS
        .iter()
        .map(|&(name, _)| name)
        .chain(["NULL", "TRUE", "FALSE"])
}

/// Case-insensitive ASCII ordering of `a` against `b`, without
/// allocating an uppercased copy of either — used by [`lookup_word`]'s
/// binary search so per-identifier lookup costs no heap allocation.
/// SQL keywords and identifiers are ASCII, so ASCII case-folding (not a
/// full Unicode fold) is exactly what SQLite itself does here too.
fn cmp_ignore_ascii_case(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|c| c.to_ascii_uppercase())
        .cmp(b.bytes().map(|c| c.to_ascii_uppercase()))
}

/// `KEYWORDS` partitioned by first letter: `buckets()[letter - b'A']` is
/// the `start..end` index range of the keywords starting with that
/// letter (empty for a letter no keyword starts with). Built once, on
/// first use, from the sorted table itself.
fn keyword_buckets() -> &'static [(usize, usize); 26] {
    static BUCKETS: std::sync::OnceLock<[(usize, usize); 26]> = std::sync::OnceLock::new();
    BUCKETS.get_or_init(|| {
        let mut out = [(0usize, 0usize); 26];
        for (i, (text, _)) in KEYWORDS.iter().enumerate() {
            let Some(&first) = text.as_bytes().first() else {
                continue;
            };
            let Some(slot) = out.get_mut(usize::from(first.wrapping_sub(b'A'))) else {
                continue;
            };
            if slot.1 == 0 {
                slot.0 = i;
            }
            slot.1 = i.saturating_add(1);
        }
        out
    })
}

/// Classifies an identifier-shaped word (already scanned) as a
/// keyword, `NULL`/`TRUE`/`FALSE` literal, or plain identifier.
///
/// Only the keywords sharing the word's first letter are searched
/// (#253): the full-table binary search took ~8 case-folding probes per
/// identifier and was the parser's single hottest function; a bucket is
/// at most 14 entries, and a first byte outside `A..=Z` is an identifier
/// without touching the table at all.
fn lookup_word(word: &str) -> TokenKind {
    let Some(&first) = word.as_bytes().first() else {
        return TokenKind::Identifier(word.to_string());
    };
    let letter = first.to_ascii_uppercase();
    match letter {
        b'N' if word.eq_ignore_ascii_case("NULL") => return TokenKind::Null,
        b'T' if word.eq_ignore_ascii_case("TRUE") => return TokenKind::True,
        b'F' if word.eq_ignore_ascii_case("FALSE") => return TokenKind::False,
        _ => {}
    }
    let bucket = keyword_buckets()
        .get(usize::from(letter.wrapping_sub(b'A')))
        .and_then(|&(start, end)| KEYWORDS.get(start..end))
        .unwrap_or(&[]);
    match bucket.binary_search_by(|(text, _)| cmp_ignore_ascii_case(text, word)) {
        Ok(idx) => bucket
            .get(idx)
            .map(|(_, kw)| TokenKind::Keyword(*kw))
            .unwrap_or_else(|| TokenKind::Identifier(word.to_string())),
        Err(_) => TokenKind::Identifier(word.to_string()),
    }
}

/// Walks the source with a byte cursor (`pos`) rather than pre-decoding
/// the whole input into a `Vec<(usize, char)>` up front. Holds no
/// reference to the source itself — every method takes `src: &str` as a
/// parameter instead, since the qualified subset (`make mvl-limit`)
/// disallows explicit lifetimes beyond function-scoped elision, and a
/// `src` field would need one to be borrowed (rather than copied) across
/// calls. Every scan function reads through `peek_char`/`peek_at`, which
/// decode at most one UTF-8 character on demand from the byte cursor's
/// position rather than indexing into a fully-materialized per-character
/// buffer; ASCII SQL syntax (the overwhelming majority of real input)
/// never pays more than a single-byte check.
pub struct Tokenizer {
    pos: usize,
    line: u32,
    column: u32,
    /// Subscript mode (#621): `[` after an identifier, `)` or `]` opens a
    /// subscript instead of a bracket-quoted identifier.
    subscripts: bool,
    /// The previous token can end an expression.
    after_expr: bool,
    /// Subscripts open.
    open_brackets: u32,
}

impl Tokenizer {
    /// Creates a tokenizer positioned at the start of the source.
    pub fn new() -> Self {
        Tokenizer {
            pos: 0,
            line: 1,
            column: 1,
            subscripts: false,
            after_expr: false,
            open_brackets: 0,
        }
    }

    /// [`Tokenizer::tokenize`] for the column dialect (#621): `[` directly
    /// after an identifier, `)` or `]` is [`TokenKind::LBracket`] (a
    /// subscript, `m['k']`), elsewhere still a bracket-quoted identifier.
    pub fn tokenize_with_subscripts(src: &str) -> Vec<Token> {
        Self::tokenize_mode(src, true)
    }

    /// Tokenizes the whole input, including the trailing [`TokenKind::Eof`].
    pub fn tokenize(src: &str) -> Vec<Token> {
        Self::tokenize_mode(src, false)
    }

    fn tokenize_mode(src: &str, subscripts: bool) -> Vec<Token> {
        // Spans carry `u32` offsets. Rather than let offsets past 4 GiB
        // saturate (which would silently mis-slice `split_statements`),
        // refuse the input up front; everything below may then assume
        // every byte offset fits (db-core#232).
        if u32::try_from(src.len()).is_err() {
            let span = Span {
                line: 1,
                column: 1,
                offset: 0,
                len: 0,
            };
            return vec![
                Token {
                    kind: TokenKind::Error("SQL text longer than 4 GiB is not supported".into()),
                    span,
                },
                Token {
                    kind: TokenKind::Eof,
                    span,
                },
            ];
        }
        // A rough token-count estimate (one token per ~4 source bytes:
        // shortest real tokens are single-character punctuation/
        // operators, but identifiers/keywords/literals are typically
        // several bytes) avoids repeated reallocation as `out` grows for
        // any but the shortest inputs.
        let mut out = Vec::with_capacity(src.len().saturating_div(4).saturating_add(1));
        let mut tokenizer = Tokenizer::new();
        tokenizer.subscripts = subscripts;
        loop {
            let mut tok = tokenizer.next_token(src);
            if subscripts
                && matches!(&tok.kind, TokenKind::Identifier(w) if w.eq_ignore_ascii_case("ilike"))
            {
                tok.kind = TokenKind::Ilike;
            }
            if subscripts
                && matches!(&tok.kind, TokenKind::Identifier(w) if w.eq_ignore_ascii_case("extract"))
            {
                tok.kind = TokenKind::Extract;
            }
            tokenizer.after_expr = matches!(
                tok.kind,
                TokenKind::Identifier(_) | TokenKind::RParen | TokenKind::RBracket
            );
            let is_eof = matches!(tok.kind, TokenKind::Eof);
            out.push(tok);
            if is_eof {
                break;
            }
        }
        out
    }

    /// Whether the `[` at the cursor opens a list literal (#827): the next
    /// non-blank character starts a string, a number or `]`, or the next
    /// word is `NULL`.
    fn opens_list(&self, src: &str) -> bool {
        let after = rest(src, self.pos).get(1..).unwrap_or("").trim_start();
        let null_word = after
            .get(..4)
            .is_some_and(|w| w.eq_ignore_ascii_case("null"))
            && !after
                .get(4..)
                .and_then(|r| r.chars().next())
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        matches!(after.chars().next(), Some('\'' | ']' | '-' | '0'..='9')) || null_word
    }

    fn peek_char(&self, src: &str) -> Option<char> {
        rest(src, self.pos).chars().next()
    }

    /// Looks `ahead` characters past the current position without
    /// consuming anything (`ahead == 0` is the current character).
    /// Decodes at most `ahead + 1` characters from the byte cursor —
    /// call sites only ever look 1-2 characters ahead, so this stays
    /// cheap despite not being a random-access index.
    fn peek_at(&self, src: &str, ahead: usize) -> Option<char> {
        rest(src, self.pos).chars().nth(ahead)
    }

    fn bump(&mut self, src: &str) -> Option<char> {
        let c = self.peek_char(src)?;
        self.pos = self.pos.saturating_add(c.len_utf8());
        if c == '\n' {
            self.line = self.line.saturating_add(1);
            self.column = 1;
        } else {
            self.column = self.column.saturating_add(1);
        }
        Some(c)
    }

    // `tokenize` refuses input longer than `u32::MAX` bytes, so these two
    // saturations are unreachable; they only keep the conversion total.
    fn current_pos(&self) -> (u32, u32, u32) {
        (
            self.line,
            self.column,
            u32::try_from(self.pos).unwrap_or(u32::MAX),
        )
    }

    fn span_from(&self, start: (u32, u32, u32)) -> Span {
        let end_offset = u32::try_from(self.pos).unwrap_or(u32::MAX);
        Span {
            line: start.0,
            column: start.1,
            offset: start.2,
            len: end_offset.saturating_sub(start.2),
        }
    }

    /// Skips whitespace and comments. Returns `Some(reason)` if an
    /// unterminated block comment ran to EOF.
    fn skip_trivia(&mut self, src: &str) -> Option<String> {
        loop {
            match self.peek_char(src) {
                Some(c) if c.is_whitespace() => {
                    self.bump(src);
                }
                Some('-') => {
                    // Lookahead for `--` line comment without consuming
                    // a lone `-` (the Minus operator).
                    if self.peek_at(src, 1) == Some('-') {
                        self.bump(src);
                        self.bump(src);
                        while let Some(c) = self.peek_char(src) {
                            if c == '\n' {
                                break;
                            }
                            self.bump(src);
                        }
                        continue;
                    }
                    break;
                }
                Some('/') => {
                    if self.peek_at(src, 1) == Some('*') {
                        self.bump(src);
                        self.bump(src);
                        loop {
                            match self.peek_char(src) {
                                None => {
                                    return Some("unterminated block comment".to_string());
                                }
                                Some('*') => {
                                    self.bump(src);
                                    if self.peek_char(src) == Some('/') {
                                        self.bump(src);
                                        break;
                                    }
                                }
                                Some(_) => {
                                    self.bump(src);
                                }
                            }
                        }
                        continue;
                    }
                    break;
                }
                _ => break,
            }
        }
        None
    }

    /// Scans and returns the next [`Token`], including trivia skipping.
    /// Returns [`TokenKind::Eof`] once the input is exhausted; never panics.
    pub fn next_token(&mut self, src: &str) -> Token {
        // Captured before `skip_trivia` so an unterminated-comment error
        // span points at the comment's start, not the EOF it scanned to.
        let trivia_start = self.current_pos();
        if let Some(reason) = self.skip_trivia(src) {
            return Token {
                kind: TokenKind::Error(reason),
                span: self.span_from(trivia_start),
            };
        }
        let start = self.current_pos();

        let Some(c) = self.peek_char(src) else {
            return Token {
                kind: TokenKind::Eof,
                span: self.span_from(start),
            };
        };

        let kind = match c {
            '0'..='9' => self.scan_number(src),
            '.' => {
                // Lookahead: `.5` is a float; a lone `.` is Dot.
                if matches!(self.peek_at(src, 1), Some('0'..='9')) {
                    self.scan_number(src)
                } else {
                    self.bump(src);
                    TokenKind::Dot
                }
            }
            '\'' => self.scan_string(src),
            '"' => self.scan_quoted_identifier(src, '"', '"'),
            '[' if self.subscripts && self.after_expr => {
                self.bump(src);
                self.open_brackets = self.open_brackets.saturating_add(1);
                TokenKind::LBracket
            }
            ']' if self.open_brackets > 0 => {
                self.bump(src);
                self.open_brackets = self.open_brackets.saturating_sub(1);
                TokenKind::RBracket
            }
            // #827: elsewhere in the column dialect, `[` opening a string,
            // number, NULL or `]` is a list literal (`['a', 'b']`); any
            // other `[` still quotes an identifier.
            '[' if self.subscripts && self.opens_list(src) => {
                self.bump(src);
                self.open_brackets = self.open_brackets.saturating_add(1);
                TokenKind::LBracket
            }
            '[' => self.scan_quoted_identifier(src, '[', ']'),
            '`' => self.scan_quoted_identifier(src, '`', '`'),
            '?' => self.scan_param_question(src),
            ':' if self.subscripts && self.peek_at(src, 1) == Some(':') => {
                self.bump(src);
                self.bump(src);
                TokenKind::DoubleColon
            }
            ':' => self.scan_param_named(src, ':'),
            '@' => self.scan_param_named(src, '@'),
            '$' => self.scan_param_named(src, '$'),
            c if c == 'x' || c == 'X' => self.scan_maybe_blob(src, c),
            c if is_ident_start(c) => self.scan_identifier_or_keyword(src),
            _ => self.scan_operator(src),
        };

        Token {
            kind,
            span: self.span_from(start),
        }
    }

    fn scan_identifier_or_keyword(&mut self, src: &str) -> TokenKind {
        let start = self.pos;
        // ASCII fast path (#253): identifiers are overwhelmingly
        // `[A-Za-z0-9_]`, so step bytes directly -- one bounds check per
        // byte instead of a UTF-8 decode in `peek_char` and a second one
        // in `bump`. A non-ASCII byte hands over to the char-wise loop.
        let bytes = src.as_bytes();
        while let Some(&b) = bytes.get(self.pos) {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos = self.pos.saturating_add(1);
                self.column = self.column.saturating_add(1);
            } else {
                break;
            }
        }
        while let Some(c) = self.peek_char(src) {
            if is_ident_continue(c) {
                self.bump(src);
            } else {
                break;
            }
        }
        let word = src.get(start..self.pos).unwrap_or("");
        lookup_word(word)
    }

    /// `X'...'`/`x'...'` blob literal, or falls back to a plain
    /// identifier/keyword starting with `x`/`X`.
    fn scan_maybe_blob(&mut self, src: &str, x: char) -> TokenKind {
        if self.peek_at(src, 1) == Some('\'') {
            self.bump(src); // consume x/X
            self.bump(src); // consume opening '
            let hex_start = self.pos;
            loop {
                match self.peek_char(src) {
                    None => {
                        return TokenKind::Error(format!(
                            "unterminated blob literal starting with {x}'"
                        ));
                    }
                    Some('\'') => {
                        break;
                    }
                    Some(_) => {
                        self.bump(src);
                    }
                }
            }
            let hex_end = self.pos;
            let hex = src.get(hex_start..hex_end).unwrap_or("");
            if !hex.len().is_multiple_of(2) || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                let msg = format!("invalid blob literal hex digits: {hex:?}");
                self.bump(src); // closing '
                return TokenKind::Error(msg);
            }
            let mut bytes = Vec::with_capacity(hex.len() / 2);
            for pair in hex.as_bytes().chunks(2) {
                let pair = std::str::from_utf8(pair).unwrap_or_default();
                match u8::from_str_radix(pair, 16) {
                    Ok(b) => bytes.push(b),
                    Err(_) => {
                        let msg = format!("invalid blob byte: {pair:?}");
                        self.bump(src); // closing '
                        return TokenKind::Error(msg);
                    }
                }
            }
            self.bump(src); // closing '
            TokenKind::Blob(Box::new(bytes))
        } else {
            self.scan_identifier_or_keyword(src)
        }
    }

    fn scan_string(&mut self, src: &str) -> TokenKind {
        self.bump(src); // opening '
                        // Only allocates a `String` once a `''`-escape is actually seen;
                        // the common case (no embedded quote) returns a single slice of
                        // the source instead of a char-by-char rebuild.
        let mut acc: Option<String> = None;
        let mut seg_start = self.pos;
        loop {
            match self.peek_char(src) {
                None => return TokenKind::Error("unterminated string literal".to_string()),
                Some('\'') => {
                    let quote_pos = self.pos;
                    self.bump(src); // consume this quote
                    if self.peek_char(src) == Some('\'') {
                        let seg = src.get(seg_start..quote_pos).unwrap_or("");
                        let buf = acc.get_or_insert_with(String::new);
                        buf.push_str(seg);
                        buf.push('\'');
                        self.bump(src); // consume the second quote
                        seg_start = self.pos;
                    } else {
                        let seg = src.get(seg_start..quote_pos).unwrap_or("");
                        return TokenKind::String(match acc {
                            Some(mut buf) => {
                                buf.push_str(seg);
                                buf
                            }
                            None => seg.to_string(),
                        });
                    }
                }
                Some(_) => {
                    self.bump(src);
                }
            }
        }
    }

    /// Quoted identifier with `open`/`close` delimiters. `"..."` and
    /// `` `...` `` double their closing delimiter to escape it (SQLite
    /// / MySQL convention); `[...]` has no escape mechanism.
    fn scan_quoted_identifier(&mut self, src: &str, open: char, close: char) -> TokenKind {
        self.bump(src); // opening delimiter
        let escapes = open == close;
        let mut seg_start = self.pos;
        let mut acc: Option<String> = None;
        loop {
            match self.peek_char(src) {
                None => {
                    return TokenKind::Error(format!(
                        "unterminated quoted identifier starting with {open:?}"
                    ));
                }
                Some(c) if c == close => {
                    let close_pos = self.pos;
                    self.bump(src); // consume this closing delimiter
                    if escapes && self.peek_char(src) == Some(close) {
                        let seg = src.get(seg_start..close_pos).unwrap_or("");
                        let buf = acc.get_or_insert_with(String::new);
                        buf.push_str(seg);
                        buf.push(close);
                        self.bump(src); // consume the doubled delimiter
                        seg_start = self.pos;
                    } else {
                        let seg = src.get(seg_start..close_pos).unwrap_or("");
                        return TokenKind::Identifier(match acc {
                            Some(mut buf) => {
                                buf.push_str(seg);
                                buf
                            }
                            None => seg.to_string(),
                        });
                    }
                }
                Some(_) => {
                    self.bump(src);
                }
            }
        }
    }

    fn scan_param_question(&mut self, src: &str) -> TokenKind {
        self.bump(src); // '?'
        let start = self.pos;
        while matches!(self.peek_char(src), Some('0'..='9')) {
            self.bump(src);
        }
        let digits = src.get(start..self.pos).unwrap_or("");
        if digits.is_empty() {
            TokenKind::Param(Box::new(Param::Anonymous))
        } else {
            match digits.parse::<u32>() {
                Ok(n) => TokenKind::Param(Box::new(Param::Numbered(n))),
                Err(_) => TokenKind::Error(format!("parameter number out of range: {digits}")),
            }
        }
    }

    fn scan_param_named(&mut self, src: &str, sigil: char) -> TokenKind {
        self.bump(src); // sigil
        let start = self.pos;
        while let Some(c) = self.peek_char(src) {
            if is_ident_continue(c) {
                self.bump(src);
            } else {
                break;
            }
        }
        let name = src.get(start..self.pos).unwrap_or("");
        if name.is_empty() {
            return TokenKind::Error(format!("expected parameter name after {sigil:?}"));
        }
        let name = name.to_string();
        match sigil {
            ':' => TokenKind::Param(Box::new(Param::Colon(name))),
            '@' => TokenKind::Param(Box::new(Param::At(name))),
            '$' => TokenKind::Param(Box::new(Param::Dollar(name))),
            _ => TokenKind::Error(format!("unsupported parameter sigil {sigil:?}")),
        }
    }

    fn scan_number(&mut self, src: &str) -> TokenKind {
        let start = self.pos;
        let mut is_float = false;

        if self.peek_char(src) == Some('0') && matches!(self.peek_at(src, 1), Some('x' | 'X')) {
            self.bump(src);
            self.bump(src);
            let hex_start = self.pos;
            while matches!(self.peek_char(src), Some(c) if c.is_ascii_hexdigit()) {
                self.bump(src);
            }
            let hex = src.get(hex_start..self.pos).unwrap_or("");
            if hex.is_empty() {
                return TokenKind::Error("hex literal has no digits".to_string());
            }
            // SQLite parses hex integer literals as unsigned 64-bit and
            // bit-reinterprets them as signed i64 (values above i64::MAX
            // wrap to negative, e.g. 0xFFFFFFFFFFFFFFFF -> -1) — matched
            // here intentionally, not an unreviewed truncation.
            return match i64::from_str_radix(hex, 16) {
                Ok(n) => TokenKind::Integer(n),
                Err(_) => match u64::from_str_radix(hex, 16) {
                    // SQLite hex literals above `i64::MAX` wrap to their
                    // two's-complement value (`0xFFFFFFFFFFFFFFFF` is -1).
                    Ok(n) => TokenKind::Integer(i64::from_ne_bytes(n.to_ne_bytes())),
                    Err(e) => TokenKind::Error(format!("invalid hex literal: {e}")),
                },
            };
        }

        while matches!(self.peek_char(src), Some('0'..='9')) {
            self.bump(src);
        }

        if self.peek_char(src) == Some('.') {
            is_float = true;
            self.bump(src);
            while matches!(self.peek_char(src), Some('0'..='9')) {
                self.bump(src);
            }
        }

        if matches!(self.peek_char(src), Some('e' | 'E')) {
            let sign_char = matches!(self.peek_at(src, 1), Some('+' | '-'));
            let digits_ahead = if sign_char { 2 } else { 1 };
            let has_exp_digits = matches!(self.peek_at(src, digits_ahead), Some('0'..='9'));
            if has_exp_digits {
                is_float = true;
                self.bump(src); // e/E
                if sign_char {
                    self.bump(src);
                }
                while matches!(self.peek_char(src), Some('0'..='9')) {
                    self.bump(src);
                }
            }
        }

        let text = src.get(start..self.pos).unwrap_or("");
        if is_float {
            match text.parse::<f64>() {
                Ok(f) => TokenKind::Float(f, text.into()),
                Err(e) => TokenKind::Error(format!("invalid float literal {text:?}: {e}")),
            }
        } else {
            match text.parse::<i64>() {
                Ok(n) => TokenKind::Integer(n),
                Err(_) => match text.parse::<f64>() {
                    Ok(f) => TokenKind::Float(f, text.into()),
                    Err(e) => TokenKind::Error(format!("invalid integer literal {text:?}: {e}")),
                },
            }
        }
    }

    fn scan_operator(&mut self, src: &str) -> TokenKind {
        let c = match self.bump(src) {
            Some(c) => c,
            None => return TokenKind::Eof,
        };
        match c {
            '*' => TokenKind::Star,
            ',' => TokenKind::Comma,
            ';' => TokenKind::Semicolon,
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            '+' => TokenKind::Plus,
            '/' => TokenKind::Slash,
            '%' => TokenKind::Percent,
            '~' => TokenKind::BitNot,
            '-' => {
                if self.peek_char(src) == Some('>') {
                    self.bump(src);
                    if self.peek_char(src) == Some('>') {
                        self.bump(src);
                        TokenKind::ArrowArrow
                    } else {
                        TokenKind::Arrow
                    }
                } else {
                    TokenKind::Minus
                }
            }
            '=' => {
                if self.peek_char(src) == Some('=') {
                    self.bump(src);
                }
                TokenKind::Eq
            }
            '!' => {
                if self.peek_char(src) == Some('=') {
                    self.bump(src);
                    TokenKind::Ne
                } else {
                    TokenKind::Error("expected '=' after '!'".to_string())
                }
            }
            '<' => match self.peek_char(src) {
                Some('=') => {
                    self.bump(src);
                    TokenKind::Le
                }
                Some('>') => {
                    self.bump(src);
                    TokenKind::Ne
                }
                Some('<') => {
                    self.bump(src);
                    TokenKind::Shl
                }
                _ => TokenKind::Lt,
            },
            '>' => match self.peek_char(src) {
                Some('=') => {
                    self.bump(src);
                    TokenKind::Ge
                }
                Some('>') => {
                    self.bump(src);
                    TokenKind::Shr
                }
                _ => TokenKind::Gt,
            },
            '|' => {
                if self.peek_char(src) == Some('|') {
                    self.bump(src);
                    TokenKind::Concat
                } else {
                    TokenKind::BitOr
                }
            }
            '&' => TokenKind::BitAnd,
            other => TokenKind::Error(format!("unexpected character {other:?}")),
        }
    }
}

impl Default for Tokenizer {
    fn default() -> Self {
        Self::new()
    }
}

/// Splits a multi-statement script into individual statement source
/// slices at top-level `;` boundaries — a `;` inside a string/blob
/// literal or a comment never splits, since this goes through the real
/// tokenizer rather than a naive `str::split(';')` (#358's CLI session
/// wiring: `sqlite-rs exec <db> "BEGIN; UPDATE ...; ROLLBACK;"` needs
/// each statement compiled and run separately, sharing one `Pager`).
/// Whether `sql` ends (ignoring trailing whitespace/comments) with a
/// top-level `;` — the REPL's (#365) "has the user finished typing a
/// statement, or do we need another line" test, going through the real
/// tokenizer so a `;` inside a string/blob literal spanning multiple
/// input lines never counts. Empty input is never complete.
pub fn ends_with_semicolon(sql: &str) -> bool {
    let tokens = Tokenizer::tokenize(sql);
    // `tokenize` always appends a trailing `Eof`; the token before it
    // (if any) is the last real token.
    let last_real = tokens.len().checked_sub(2).and_then(|i| tokens.get(i));
    matches!(last_real, Some(tok) if tok.kind == TokenKind::Semicolon)
}

/// Empty statements (a bare `;`, whitespace or comments only) are
/// dropped, matching `sqlite3`'s own script handling. Each statement
/// starts at its first token, so a comment before it is not part of it.
pub fn split_statements(sql: &str) -> Vec<String> {
    let tokens = Tokenizer::tokenize(sql);
    let mut statements = Vec::new();
    // Where the current statement's first token begins, if it has one.
    let mut start = None;
    for tok in &tokens {
        match tok.kind {
            TokenKind::Semicolon | TokenKind::Eof => {
                // Offsets come from this same `sql` (and `tokenize` refused
                // anything the `u32` cannot address), so the slice below
                // always hits; `""` is the total-slicing fallback only.
                if let Some(start) = start.take() {
                    let end = tok.span.offset as usize;
                    push_trimmed(&mut statements, sql.get(start..end).unwrap_or(""));
                }
            }
            _ => {
                start.get_or_insert(tok.span.offset as usize);
            }
        }
    }
    statements
}

fn push_trimmed(statements: &mut Vec<String>, slice: &str) {
    let trimmed = slice.trim();
    if !trimmed.is_empty() {
        statements.push(trimmed.to_string());
    }
}

/// The remaining unconsumed source, from the given byte cursor.
fn rest(src: &str, pos: usize) -> &str {
    src.get(pos..).unwrap_or("")
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident_continue(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1046: `EXTRACT` is a token only in the column dialect, like
    /// `ILIKE`; in sqlite3's it stays an identifier (and a call to it fails
    /// as an unknown function, as sqlite3 does).
    #[test]
    fn extract_is_a_token_only_in_the_column_dialect() {
        let kinds = |toks: Vec<Token>| toks.into_iter().map(|t| t.kind).collect::<Vec<_>>();
        assert!(
            kinds(Tokenizer::tokenize_with_subscripts("EXTRACT(year FROM ts)"))
                .contains(&TokenKind::Extract)
        );
        assert!(
            kinds(Tokenizer::tokenize_with_subscripts("extract(year from ts)"))
                .contains(&TokenKind::Extract)
        );
        assert!(!kinds(Tokenizer::tokenize("EXTRACT(year FROM ts)")).contains(&TokenKind::Extract));
    }

    /// #679: `ILIKE` is an operator only in the column dialect; in
    /// sqlite3's it stays an identifier.
    #[test]
    fn ilike_is_a_token_only_in_the_column_dialect() {
        let kinds = |toks: Vec<Token>| toks.into_iter().map(|t| t.kind).collect::<Vec<_>>();
        assert!(
            kinds(Tokenizer::tokenize_with_subscripts("a ILIKE 'x'")).contains(&TokenKind::Ilike)
        );
        assert!(
            kinds(Tokenizer::tokenize_with_subscripts("a ilike 'x'")).contains(&TokenKind::Ilike)
        );
        assert!(!kinds(Tokenizer::tokenize("a ILIKE 'x'")).contains(&TokenKind::Ilike));
    }

    #[test]
    fn subscript_mode_reads_brackets_after_an_expression_as_a_subscript() {
        let kinds = |toks: Vec<Token>| toks.into_iter().map(|t| t.kind).collect::<Vec<_>>();
        assert_eq!(
            kinds(Tokenizer::tokenize_with_subscripts("m['k']")),
            [
                TokenKind::Identifier("m".into()),
                TokenKind::LBracket,
                TokenKind::String("k".into()),
                TokenKind::RBracket,
                TokenKind::Eof
            ]
        );
        // After `)` and `]` too; after a keyword `[x]` is still an identifier.
        let toks = kinds(Tokenizer::tokenize_with_subscripts(
            "f(m)['a']['b'] SELECT [x]",
        ));
        assert_eq!(
            toks.iter().filter(|k| **k == TokenKind::LBracket).count(),
            2
        );
        assert!(toks.contains(&TokenKind::Identifier("x".into())));
        // The sqlite dialect keeps `[...]` a bracket-quoted identifier.
        assert_eq!(
            kinds(Tokenizer::tokenize("m['k']")),
            [
                TokenKind::Identifier("m".into()),
                TokenKind::Identifier("'k'".into()),
                TokenKind::Eof
            ]
        );
    }

    #[test]
    fn split_statements_splits_on_top_level_semicolons_and_trims_whitespace() {
        let stmts = split_statements("BEGIN;  UPDATE t SET a = 99 ;ROLLBACK");
        assert_eq!(stmts, vec!["BEGIN", "UPDATE t SET a = 99", "ROLLBACK"]);
    }

    #[test]
    fn split_statements_ignores_semicolons_inside_string_literals() {
        let stmts = split_statements("INSERT INTO t VALUES ('a;b'); SELECT 1");
        assert_eq!(
            stmts,
            vec![
                "INSERT INTO t VALUES ('a;b')".to_string(),
                "SELECT 1".to_string()
            ]
        );
    }

    #[test]
    fn split_statements_drops_comments_around_statements() {
        let stmts = split_statements("SELECT 1; -- a\n/* b */ SELECT 2; /* c */");
        assert_eq!(stmts, vec!["SELECT 1", "SELECT 2"]);
        assert!(split_statements("-- only a comment").is_empty());
    }

    #[test]
    fn split_statements_drops_empty_and_whitespace_only_statements() {
        let stmts = split_statements("  ; BEGIN ;  ; ROLLBACK ; ");
        assert_eq!(stmts, vec!["BEGIN", "ROLLBACK"]);
    }

    #[test]
    fn ends_with_semicolon_true_for_a_trailing_top_level_semicolon() {
        assert!(ends_with_semicolon("SELECT * FROM t;"));
        assert!(ends_with_semicolon("SELECT * FROM t ; -- trailing comment"));
    }

    #[test]
    fn ends_with_semicolon_false_when_no_trailing_semicolon() {
        assert!(!ends_with_semicolon("SELECT * FROM t"));
        assert!(!ends_with_semicolon(""));
        assert!(!ends_with_semicolon("   "));
    }

    #[test]
    fn ends_with_semicolon_ignores_a_semicolon_inside_a_string_literal() {
        assert!(!ends_with_semicolon("SELECT 'a;b'"));
        assert!(ends_with_semicolon("SELECT 'a;b';"));
    }

    fn kinds(src: &str) -> Vec<TokenKind> {
        Tokenizer::tokenize(src)
            .into_iter()
            .map(|t| t.kind)
            .collect()
    }

    /// **Tests:** `src/parser/tokenizer.rs::test_tokenize_select`
    #[test]
    fn test_tokenize_select() {
        let got = kinds("SELECT a, b FROM t WHERE x > 10");
        assert_eq!(
            got,
            vec![
                TokenKind::Keyword(Keyword::SELECT),
                TokenKind::Identifier("a".to_string()),
                TokenKind::Comma,
                TokenKind::Identifier("b".to_string()),
                TokenKind::Keyword(Keyword::FROM),
                TokenKind::Identifier("t".to_string()),
                TokenKind::Keyword(Keyword::WHERE),
                TokenKind::Identifier("x".to_string()),
                TokenKind::Gt,
                TokenKind::Integer(10),
                TokenKind::Eof,
            ]
        );
    }

    /// **Tests:** `src/parser/tokenizer.rs::test_tokenize_string_literal_escaping`
    #[test]
    fn test_tokenize_string_literal_escaping() {
        let got = kinds("'hello''world'");
        assert_eq!(
            got,
            vec![TokenKind::String("hello'world".to_string()), TokenKind::Eof]
        );
    }

    /// **Tests:** `src/parser/tokenizer.rs::test_tokenize_blob_literal`
    #[test]
    fn test_tokenize_blob_literal() {
        let got = kinds("X'48454C4C4F'");
        assert_eq!(
            got,
            vec![
                TokenKind::Blob(Box::new(vec![72, 69, 76, 76, 79])),
                TokenKind::Eof
            ]
        );
    }

    /// **Tests:** `src/parser/tokenizer.rs::test_tokenize_parameters`
    #[test]
    fn test_tokenize_parameters() {
        let got = kinds("?, ?1, :name, @var, $param");
        assert_eq!(
            got,
            vec![
                TokenKind::Param(Box::new(Param::Anonymous)),
                TokenKind::Comma,
                TokenKind::Param(Box::new(Param::Numbered(1))),
                TokenKind::Comma,
                TokenKind::Param(Box::new(Param::Colon("name".to_string()))),
                TokenKind::Comma,
                TokenKind::Param(Box::new(Param::At("var".to_string()))),
                TokenKind::Comma,
                TokenKind::Param(Box::new(Param::Dollar("param".to_string()))),
                TokenKind::Eof,
            ]
        );
    }

    /// `NULLS` (for `ORDER BY ... NULLS FIRST/LAST`) is a genuine
    /// SQLite keyword per `.openspec/grammar/sqlite.ebnf`'s sortlist
    /// rule, distinct from the `NULL` literal.
    #[test]
    fn test_nulls_keyword() {
        assert_eq!(
            kinds("NULLS FIRST"),
            vec![
                TokenKind::Keyword(Keyword::NULLS),
                TokenKind::Keyword(Keyword::FIRST),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn test_keyword_lookup_is_case_insensitive() {
        assert_eq!(kinds("select"), kinds("SELECT"));
        assert_eq!(kinds("SeLeCt"), kinds("SELECT"));
    }

    #[test]
    fn test_quoted_bracketed_backticked_identifiers() {
        assert_eq!(
            kinds(r#""a b""c""#),
            vec![TokenKind::Identifier("a b\"c".to_string()), TokenKind::Eof]
        );
        assert_eq!(
            kinds("[my col]"),
            vec![TokenKind::Identifier("my col".to_string()), TokenKind::Eof]
        );
        assert_eq!(
            kinds("`a``b`"),
            vec![TokenKind::Identifier("a`b".to_string()), TokenKind::Eof]
        );
    }

    #[test]
    fn test_null_true_false_are_literals_not_identifiers() {
        assert_eq!(
            kinds("NULL true FALSE"),
            vec![
                TokenKind::Null,
                TokenKind::True,
                TokenKind::False,
                TokenKind::Eof
            ]
        );
    }

    #[test]
    fn test_float_forms() {
        assert_eq!(
            kinds("1e5"),
            vec![TokenKind::Float(1e5, "1e5".into()), TokenKind::Eof]
        );
        assert_eq!(
            kinds(".5"),
            vec![TokenKind::Float(0.5, ".5".into()), TokenKind::Eof]
        );
        assert_eq!(
            kinds("1."),
            vec![TokenKind::Float(1.0, "1.".into()), TokenKind::Eof]
        );
        assert_eq!(
            kinds("1.5e-3"),
            vec![TokenKind::Float(1.5e-3, "1.5e-3".into()), TokenKind::Eof]
        );
    }

    #[test]
    fn test_hex_integer() {
        assert_eq!(kinds("0x1F"), vec![TokenKind::Integer(31), TokenKind::Eof]);
    }

    /// Hex literals above `i64::MAX` bit-wrap to negative rather than
    /// erroring, matching SQLite's unsigned-parse-then-reinterpret
    /// semantics — see the comment at the hex branch of `scan_number`.
    #[test]
    fn test_hex_integer_wraps_above_i64_max() {
        assert_eq!(
            kinds("0xFFFFFFFFFFFFFFFF"),
            vec![TokenKind::Integer(-1), TokenKind::Eof]
        );
    }

    /// `lookup_word`'s `KEYWORDS.binary_search_by` requires this table
    /// sorted by text; an out-of-order insertion would silently
    /// misclassify keywords instead of failing loudly.
    #[test]
    fn test_keywords_table_is_sorted() {
        assert!(KEYWORDS.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn test_operators_and_punctuation() {
        assert_eq!(
            kinds("|| -> ->> <= >= <> != == <<>>"),
            vec![
                TokenKind::Concat,
                TokenKind::Arrow,
                TokenKind::ArrowArrow,
                TokenKind::Le,
                TokenKind::Ge,
                TokenKind::Ne,
                TokenKind::Ne,
                TokenKind::Eq,
                TokenKind::Shl,
                TokenKind::Shr,
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn test_comments_are_skipped() {
        assert_eq!(
            kinds("SELECT 1 -- trailing comment\nFROM t /* block\ncomment */ WHERE 1"),
            vec![
                TokenKind::Keyword(Keyword::SELECT),
                TokenKind::Integer(1),
                TokenKind::Keyword(Keyword::FROM),
                TokenKind::Identifier("t".to_string()),
                TokenKind::Keyword(Keyword::WHERE),
                TokenKind::Integer(1),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn test_malformed_input_never_panics() {
        let inputs = [
            "'unterminated",
            "X'ABC'",
            "X'ZZ'",
            "\"unterminated",
            "`unterminated",
            "/* unterminated",
            ":",
            "@",
            "$",
            "!",
            "\u{1}",
            "?4294967296000",
        ];
        for input in inputs {
            let toks = Tokenizer::tokenize(input);
            assert!(
                toks.iter().any(|t| matches!(t.kind, TokenKind::Error(_))),
                "expected an Error token for {input:?}, got {toks:?}"
            );
        }
    }

    #[test]
    fn test_spans_track_line_and_column() {
        let toks = Tokenizer::tokenize("SELECT 1\nFROM t");
        let select = &toks[0];
        assert_eq!(select.span.line, 1);
        assert_eq!(select.span.column, 1);
        assert_eq!(select.span.offset, 0);
        let from = &toks[2];
        assert_eq!(from.span.line, 2);
        assert_eq!(from.span.column, 1);
    }

    /// A `TokenKind` no wider than two machine words plus a
    /// discriminant — `Blob`/`Param` are boxed precisely so the many
    /// small variants (punctuation, `Eq`, `Keyword`) don't all inflate
    /// to match those two's original inline width. Guards item 5 of
    /// #590 (`Box` rare variants) against silent regression.
    #[test]
    fn test_token_kind_size() {
        // The widest remaining inline field is `String` (24 bytes on a
        // 64-bit target) from `Identifier`/`String`/`Error`, plus an
        // 8-byte discriminant — 32 bytes, down from ~40 before `Blob`/
        // `Param` were boxed (issue #590 item 5).
        assert!(
            std::mem::size_of::<TokenKind>() <= 32,
            "TokenKind grew to {} bytes",
            std::mem::size_of::<TokenKind>()
        );
    }

    /// Multi-byte UTF-8 in a quoted identifier and string literal round-
    /// trips correctly through the byte-cursor scanner (non-ASCII slow
    /// path exercised by `peek_char`/`bump` decoding one `char` at a
    /// time from the byte cursor).
    #[test]
    fn test_non_ascii_identifiers_and_strings() {
        assert_eq!(
            kinds("\"café\""),
            vec![TokenKind::Identifier("café".to_string()), TokenKind::Eof]
        );
        assert_eq!(
            kinds("'héllo'"),
            vec![TokenKind::String("héllo".to_string()), TokenKind::Eof]
        );
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_816`, match guard
    /// `c == 'x' || c == 'X'` dispatching to `scan_maybe_blob`): leaf A
    /// (`c == 'x'`) true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_95992c1d__v1_lowercase_x() {
        assert_eq!(
            kinds("x'41'"),
            vec![TokenKind::Blob(Box::new(vec![0x41])), TokenKind::Eof]
        );
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_816`): both
    /// leaves false — falls through to the identifier-start arm.
    /// Independence pair for A against
    /// `mcdc__parser_row_tokenizer_next_token_95992c1d__v1_lowercase_x`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_95992c1d__v2_neither_x_nor_capital_x() {
        assert_eq!(
            kinds("y"),
            vec![TokenKind::Identifier("y".to_string()), TokenKind::Eof]
        );
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_816`): leaf B
    /// (`c == 'X'`) true, leaf A false. Independence pair for B against
    /// `mcdc__parser_row_tokenizer_next_token_95992c1d__v2_neither_x_nor_capital_x`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_95992c1d__v3_uppercase_x() {
        assert_eq!(
            kinds("X'41'"),
            vec![TokenKind::Blob(Box::new(vec![0x41])), TokenKind::Eof]
        );
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_864`, decision
    /// `!hex.len().is_multiple_of(2) || !hex.chars().all(is_ascii_hexdigit)`):
    /// leaf A (odd digit count) true.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_maybe_blob_c47c3091__v1_odd_digit_count() {
        assert!(matches!(kinds("x'411'")[0], TokenKind::Error(_)));
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_864`): both
    /// leaves false — a valid, even-length, all-hex blob literal.
    /// Independence pair for A against
    /// `mcdc__parser_row_tokenizer_scan_maybe_blob_c47c3091__v1_odd_digit_count`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_maybe_blob_c47c3091__v2_valid_hex() {
        assert_eq!(
            kinds("x'41'"),
            vec![TokenKind::Blob(Box::new(vec![0x41])), TokenKind::Eof]
        );
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_864`): leaf B
    /// (a non-hex-digit character) true, leaf A false — even length, but
    /// not all hex digits. Independence pair for B against
    /// `mcdc__parser_row_tokenizer_scan_maybe_blob_c47c3091__v2_valid_hex`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_maybe_blob_c47c3091__v3_even_length_non_hex_digit() {
        assert!(matches!(kinds("x'4g'")[0], TokenKind::Error(_)));
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_944`, decision
    /// `escapes && self.peek_char() == Some(close)` in
    /// `scan_quoted_identifier`): both leaves true — a doubled closing
    /// delimiter (`""`) inside a delimiter where open == close escapes.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_quoted_identifier_aa1fa4b7__v1_escaped_doubled_delimiter() {
        assert_eq!(
            kinds(r#""a""b""#),
            vec![TokenKind::Identifier("a\"b".to_string()), TokenKind::Eof]
        );
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_944`): leaf A
    /// (`escapes`) false — `[...]` has no escape mechanism (open != close),
    /// so leaf B is never even reached. Independence pair for A against
    /// `mcdc__parser_row_tokenizer_scan_quoted_identifier_aa1fa4b7__v1_escaped_doubled_delimiter`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_quoted_identifier_aa1fa4b7__v2_bracket_identifier_does_not_escape(
    ) {
        assert_eq!(
            kinds("[abc]"),
            vec![TokenKind::Identifier("abc".to_string()), TokenKind::Eof]
        );
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_944`): leaf A true,
    /// leaf B false — a simple double-quoted identifier with no doubled
    /// closing delimiter. Independence pair for B against
    /// `mcdc__parser_row_tokenizer_scan_quoted_identifier_aa1fa4b7__v1_escaped_doubled_delimiter`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_quoted_identifier_aa1fa4b7__v3_unescaped_double_quoted() {
        assert_eq!(
            kinds("\"abc\""),
            vec![TokenKind::Identifier("abc".to_string()), TokenKind::Eof]
        );
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_1013`, decision
    /// `self.peek_char() == Some('0') && matches!(self.peek_at(1), Some('x' | 'X'))`
    /// in `scan_number`): both leaves true — a hex literal.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_number_07c2b2c9__v1_hex_prefix() {
        assert_eq!(kinds("0x1A"), vec![TokenKind::Integer(26), TokenKind::Eof]);
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_1013`): leaf A
    /// false — a number not starting with `0`. Independence pair for A
    /// against `mcdc__parser_row_tokenizer_scan_number_07c2b2c9__v1_hex_prefix`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_number_07c2b2c9__v2_not_leading_zero() {
        assert_eq!(kinds("123"), vec![TokenKind::Integer(123), TokenKind::Eof]);
    }

    /// #368 tagged MC/DC vector (obligation `tokenizer_1013`): leaf A
    /// true, leaf B false — a leading zero not followed by `x`/`X`,
    /// parsed as a plain decimal integer. Independence pair for B against
    /// `mcdc__parser_row_tokenizer_scan_number_07c2b2c9__v1_hex_prefix`.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_number_07c2b2c9__v3_leading_zero_not_hex() {
        assert_eq!(kinds("05"), vec![TokenKind::Integer(5), TokenKind::Eof]);
    }

    // #253 tagged MC/DC vectors (obligation `tokenizer_883`): the ASCII
    // fast path's `b.is_ascii_alphanumeric() || b == b'_'`.

    fn first_kind(src: &str) -> TokenKind {
        Tokenizer::tokenize(src)
            .into_iter()
            .next()
            .map(|t| t.kind)
            .unwrap_or(TokenKind::Eof)
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_identifier_or_keyword_2f93ed48__v1_alphanumeric_bytes_extend_the_identifier(
    ) {
        assert_eq!(
            first_kind("ab12 x"),
            TokenKind::Identifier("ab12".to_string())
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_identifier_or_keyword_2f93ed48__v2_underscore_extends_the_identifier(
    ) {
        assert_eq!(
            first_kind("a_b x"),
            TokenKind::Identifier("a_b".to_string())
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_scan_identifier_or_keyword_2f93ed48__v3_any_other_ascii_byte_ends_the_identifier(
    ) {
        assert_eq!(first_kind("ab-c"), TokenKind::Identifier("ab".to_string()));
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod mcdc_subscript_vectors {
    //! Tagged MC/DC vectors (`mcdc__<id>__vN`, joined to
    //! `tests/mcdc/obligations.json` by `make test-mcdc`).
    use super::*;

    fn second(tokens: Vec<Token>) -> TokenKind {
        tokens
            .into_iter()
            .nth(1)
            .map(|t| t.kind)
            .unwrap_or(TokenKind::Eof)
    }

    // parser_row_tokenizer_next_token_a1d138c1: `self.subscripts && self.after_expr`
    #[test]
    fn mcdc__parser_row_tokenizer_next_token_a1d138c1__v1_after_an_expression_in_subscript_mode_is_a_subscript(
    ) {
        assert_eq!(
            second(Tokenizer::tokenize_with_subscripts("m['k']")),
            TokenKind::LBracket
        );
    }

    #[test]
    fn mcdc__parser_row_tokenizer_next_token_a1d138c1__v2_the_sqlite_dialect_keeps_a_bracket_identifier(
    ) {
        assert_eq!(
            second(Tokenizer::tokenize("m['k']")),
            TokenKind::Identifier("'k'".into())
        );
    }

    #[test]
    fn mcdc__parser_row_tokenizer_next_token_a1d138c1__v3_after_a_keyword_it_is_a_bracket_identifier(
    ) {
        assert_eq!(
            second(Tokenizer::tokenize_with_subscripts("SELECT [k]")),
            TokenKind::Identifier("k".into())
        );
    }

    // parser_row_tokenizer_next_token_dbc144f1: `self.subscripts && self.opens_list(src)` (#827)
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_dbc144f1__v1_a_string_after_the_bracket_opens_a_list()
    {
        assert_eq!(
            second(Tokenizer::tokenize_with_subscripts("SELECT ['a']")),
            TokenKind::LBracket
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_dbc144f1__v2_the_sqlite_dialect_has_no_list_literal() {
        assert_eq!(
            second(Tokenizer::tokenize("SELECT ['a']")),
            TokenKind::Identifier("'a'".into())
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_dbc144f1__v3_a_name_after_the_bracket_quotes_it() {
        assert_eq!(
            second(Tokenizer::tokenize_with_subscripts("SELECT [k]")),
            TokenKind::Identifier("k".into())
        );
    }

    /// #827: what opens a list literal in the column dialect, and what
    /// still quotes an identifier.
    #[test]
    fn a_list_literal_opens_on_a_string_number_null_or_empty_list() {
        for list in [
            "[]",
            "[ ]",
            "['a']",
            "[ 'a']",
            "[1]",
            "[-1]",
            "[NULL]",
            "[null, 'a']",
        ] {
            assert_eq!(
                second(Tokenizer::tokenize_with_subscripts(&format!(
                    "SELECT {list}"
                ))),
                TokenKind::LBracket,
                "{list}"
            );
        }
        for (quoted, name) in [
            ("[k]", "k"),
            ("[nullable]", "nullable"),
            ("[null_x]", "null_x"),
        ] {
            assert_eq!(
                second(Tokenizer::tokenize_with_subscripts(&format!(
                    "SELECT {quoted}"
                ))),
                TokenKind::Identifier(name.into()),
                "{quoted}"
            );
        }
    }

    // parser_row_tokenizer_tokenize_mode_4d0617f3: subscripts && matches!(.. "ilike")
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_tokenize_mode_4d0617f3__v1_sqlite_dialect_keeps_the_identifier() {
        let kind = |toks: Vec<Token>| {
            toks.into_iter()
                .next()
                .map(|t| t.kind)
                .unwrap_or(TokenKind::Eof)
        };
        assert_eq!(
            kind(Tokenizer::tokenize("ILIKE")),
            TokenKind::Identifier("ILIKE".into())
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_tokenize_mode_4d0617f3__v2_other_identifier_stays_an_identifier()
    {
        let kind = |toks: Vec<Token>| {
            toks.into_iter()
                .next()
                .map(|t| t.kind)
                .unwrap_or(TokenKind::Eof)
        };
        assert_eq!(
            kind(Tokenizer::tokenize_with_subscripts("abc")),
            TokenKind::Identifier("abc".into())
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_tokenize_mode_4d0617f3__v3_ilike_becomes_the_operator() {
        let kind = |toks: Vec<Token>| {
            toks.into_iter()
                .next()
                .map(|t| t.kind)
                .unwrap_or(TokenKind::Eof)
        };
        assert_eq!(
            kind(Tokenizer::tokenize_with_subscripts("ILIKE")),
            TokenKind::Ilike
        );
    }

    // parser_row_tokenizer_tokenize_mode_80f60f18 (#1046): subscripts &&
    // matches!(.. "extract")
    fn first_kind(toks: Vec<Token>) -> TokenKind {
        toks.into_iter()
            .next()
            .map(|t| t.kind)
            .unwrap_or(TokenKind::Eof)
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_tokenize_mode_80f60f18__v1_sqlite_dialect_keeps_extract_an_identifier(
    ) {
        assert_eq!(
            first_kind(Tokenizer::tokenize("EXTRACT")),
            TokenKind::Identifier("EXTRACT".into())
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_tokenize_mode_80f60f18__v2_other_identifier_stays_an_identifier()
    {
        assert_eq!(
            first_kind(Tokenizer::tokenize_with_subscripts("abc")),
            TokenKind::Identifier("abc".into())
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_tokenize_mode_80f60f18__v3_extract_becomes_the_keyword() {
        assert_eq!(
            first_kind(Tokenizer::tokenize_with_subscripts("EXTRACT")),
            TokenKind::Extract
        );
    }

    // parser_row_tokenizer_next_token_6cec4f78 (#948): `self.subscripts &&
    // next is ':'` -- `::` is the cast operator in the column dialect only.
    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_6cec4f78__v1_column_dialect_reads_a_cast() {
        let kinds: Vec<TokenKind> = Tokenizer::tokenize_with_subscripts("a::INT")
            .into_iter()
            .map(|t| t.kind)
            .collect();
        assert_eq!(kinds.get(1), Some(&TokenKind::DoubleColon));
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_6cec4f78__v2_sqlite_dialect_has_no_cast_operator() {
        let kinds: Vec<TokenKind> = Tokenizer::tokenize("a::INT")
            .into_iter()
            .map(|t| t.kind)
            .collect();
        assert!(!kinds.contains(&TokenKind::DoubleColon), "{kinds:?}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn mcdc__parser_row_tokenizer_next_token_6cec4f78__v3_one_colon_is_still_a_parameter() {
        let kinds: Vec<TokenKind> = Tokenizer::tokenize_with_subscripts(":name")
            .into_iter()
            .map(|t| t.kind)
            .collect();
        assert!(
            matches!(kinds.first(), Some(TokenKind::Param(_))),
            "{kinds:?}"
        );
    }
}
