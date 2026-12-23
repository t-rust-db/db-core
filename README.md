# db-core

Shared SQL language/execution layer for the t-rust-db family of engines
(`sqlite-rs`, row-oriented; `column-rs`, columnar) — one crate, so
engines share types/expr/parser/join/vm/codegen/emit without duplicating them,
each gated behind Cargo features so a consumer builds only what it uses.

Physical storage is the `storage` module (`src/storage/`: `row`/`column`,
`stream` — [ADR 0006](.openspec/adr/0006-storage-lives-in-db-storage.md),
[ADR 0016](.openspec/adr/0016-absorb-db-storage-as-workspace-member.md)),
behind the `storage-row`/`storage-column`/`storage-stream` features. The language/execution
layer (`parser`/`vm`/`codegen`) stays storage-agnostic: it never imports
`storage`; `storage` imports only `value` and `schema`.

The `engine` module ([ADR 0017](.openspec/adr/0017-engine-seam.md)) is
the client-facing seam over the modes: open a file, run SQL, get `Cell`s --
`engine::row` (SQLite files), `engine::column` (Parquet files) and `engine::stream`
(live log files).

**Charter.** db-core exists to be a safe SQLite in Rust that can be audited
([ADR 0000](.openspec/adr/0000-charter.md)). The *SQLite profile* --
`parser-row, vm-row, codegen-row, storage-row, engine-row`, exactly what
sqlite-rs builds -- has a first-party-only dependency closure, `unsafe`
confined to two named sites in `storage/row/vfs/fcntl.rs`, and compiles no
batch/column/stream file; `make check-sqlite-profile` measures all three from
rustc's dep-info on every PR, `tests/unit/layer_isolation_test.rs` keeps the
two sides from naming each other, and `.github/workflows/assurance.yml`
runs the slow MC/DC dashboard weekly. A crate-wide 85% line-coverage floor
(`make check-coverage`), checked per file as well as in total, runs on
every PR.

Was six separate crates (`sql-types`, `sql-expr`, `sql-parser`,
`sql-join`, `sql-vm`, `sql-codegen`) until this repo's merge into one —
see `CHANGELOG.md`. The module boundaries are unchanged, just no longer
crate boundaries.

## Layout

- **`types`** — `Literal`/`Value`, the base value representation. No
  syntax, no evaluation. Always compiled.
- **`join`** — `JoinHashTable` (a flat open-addressing multimap) and
  join-kind emit semantics. Always compiled (small, no dependencies) —
  its only consumer today is `vm-batch`.
- **`parser`** — tokenizer + recursive-descent parser, producing
  `parser::ast::Select` — the crate's single AST (ADR 0002), consumed
  directly by both the batch and row planners. Two Cargo-feature-gated
  sections: `parser-column` (column-rs's analytics subset, default on —
  a validator over the same AST, enforcing which constructs the batch
  planner accepts) and `parser-row` (sqlite-rs's full grammar —
  DDL/DML/transactions/`PRAGMA`). See `src/parser/grammar.ebnf` for the
  actual EBNF both sections implement.
- **`vm`** — three execution engines over a compiled query: `vm-batch`
  (vectorized/columnar, default on — this is column-rs's VM), `vm-row`
  (cursor-driven, sqlite-rs-style, default on), `vm-stream` (live log
  files, default on; adds segment pruning, windows and standing queries
  around a `vm-batch` program, [ADR 0018](.openspec/adr/0018-stream-engine.md)). `vm::batch::AggFunc`
  is shared by both the batch and row planners.
- **`codegen`** — the planner, AST → executable `vm` `Program` (sqlite-rs's
  meaning of "codegen", [ADR 0007](.openspec/adr/0007-batch-program-instruction-shape.md)):
  `codegen-batch` (default on, needs `vm-batch` and `parser-column`;
  moved here from column-rs's `query.rs`), `codegen-row` (default on,
  the sqlite-rs-style planner), `codegen-stream` (default on; prunes
  segments and delegates the rest of the query to `codegen-batch`).
- **`codegen::batch::emit`** — ahead-of-time Rust-source emitter: a planned
  `Program` → `const PROGRAM` source text for rustc (batch-only, no
  sqlite-rs equivalent). Feature `emit-batch` (default on, needs
  `codegen-batch`).

## Feature flags

```toml
# column-rs's actual dependency shape:
db-core = { git = "...", default-features = false, features = ["parser-column", "vm-batch", "codegen-batch", "emit-batch"] }
```

The default features cover every execution mode (`storage-s3` is opt-in; the
list is in `Cargo.toml`), so a plain `cargo test` exercises them. A consumer that only needs one
execution mode sets `default-features = false` and lists exactly the
features it uses — the others' modules and any dependencies they alone need
then never compile.
