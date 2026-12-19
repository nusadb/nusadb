# SQL features

How a statement travels through `nusadb-sql`, and what adding or changing SQL involves. What the
engine accepts today is documented, with examples, in the [SQL reference](../sql-reference.md);
its [Not accepted](../sql-reference.md#not-accepted) section lists what is recognised and refused.

## The pipeline

A statement goes through four stages, each in its own module tree:

```text
parser/     text -> the crate's own AST (ast/)
analyzer/   names resolved, types checked, privileges checked -> logical plan
planner/    constant folding, predicate pushdown, join order, access paths -> physical plan
executor/   runs the physical plan against &dyn StorageEngine
```

The parser uses the `sqlparser` crate with the project's dialect, then converts its tree into the
types in `ast/`. No `sqlparser` type is used past `parser/`. That boundary is where the accepted
surface is decided: anything the conversion does not handle is refused with `0A000` and a message
naming the construct (`unsupported SQL construct: ...`), rather than half-supported. The dialect
reports itself to `sqlparser` as its generic dialect to unlock some grammar, so `parser/mod.rs`
re-checks identifiers afterwards (`reject_widened_lexicon`) to keep the surface ASCII-only. If you
upgrade `sqlparser` or touch the dialect, add negative tests that pin the old refusals; a parser
upgrade that silently accepts new syntax is a surface change nobody reviewed.

The analyzer talks to the storage engine through the narrow `Catalog` trait in `analyzer/mod.rs`,
not through `StorageEngine` directly. It resolves names through the temporary schema and the
session's `search_path`, checks types (only the conversions listed under
[Type coercion is explicit](../sql-reference.md#type-coercion-is-explicit) happen implicitly; any
other mismatch between unrelated types is an error, not a guess), and asks `rbac.rs` whether the
role may do what it asks.

The planner turns the logical plan into operators, using table statistics for estimates where they
exist. `EXPLAIN` shows the result.

The executor runs the plan row at a time, or through the vectorized operators in `vectorized/` when
the scan is large enough (see [performance](performance.md#where-time-usually-goes)). Both paths
must produce the same rows. `Session` (in `executor/mod.rs`) is the embedded API's per-connection
state: the open transaction, settings, prepared statements and cursors. The wire server does not
use `Session`. It keeps that state per connection in `nusadb-wire/src/server.rs`, together with the
plan cache (one `PlanCache` per connection), and calls the `execute_in_txn_as` family of
functions directly. A change to per-connection behaviour usually has to be made in both places; the
over-the-wire run of the `.slt` corpus is what shows a missed one.

## Cross-cutting concerns every statement must respect

Transactions. A statement runs in the session's transaction. Outside one, a simple-protocol
query runs in one implicit transaction, all of its statements together when it holds several. The
extended-protocol statements between two `Sync` messages also share one implicit transaction, and
a simple query sent before that `Sync` joins it and ends it. `StorageEngine::begin_statement` is
called before each statement is analyzed, so a `READ COMMITTED` statement sees a fresh view. A
single auto-commit statement or a pipeline group that fails with `40001` or `40P01` may be retried
by the server; the policy, including what makes an attempt ineligible, is in `retry.rs`.

Memory. Large intermediate results count against `work_mem`. Sorts, aggregates, `DISTINCT`, window
functions, set operations, hash joins and some CTEs spill to disk past it; anything that cannot spill
fails with `53200` and a message naming the limit. A new operator that holds rows must do one or the
other. The exact list is in [deployment](../deployment.md#one-query-one-transaction-one-load).

Cancellation. The executor is synchronous, so `statement_timeout` and client cancels work by
polling a thread-local token at loop boundaries (`cancel.rs`). A new loop over rows needs a check
point, or it cannot be cancelled.

Depth. A statement runs on a stack of its own size, and nesting of expressions, subqueries, views,
CTEs and routines is bounded, failing with `54001`. Every step of a recursion over what a
statement holds calls `stack::check` first (`stack.rs`); new recursive code must do the same.

Privileges and row-level security. Checks happen in the analyzer and executor, for every object a
statement touches, including indirectly. Policies apply before any user expression runs on a row.
See [security](security.md#row-level-security).

The plan cache. `plan_cache.rs` caches planned read statements per connection and invalidates them
when the schema they were planned against changes. If your change makes a plan depend on something
new (a setting, the role, a catalog row), the cache key or its invalidation must account for it, or
the cache will return a stale plan.

## Larger features and where they live

| Feature | Where |
| --- | --- |
| window functions | `analyzer/window.rs`, the window operators in `executor/` (spilling in `spill_window.rs`) |
| CTEs, including recursive | `analyzer/cte_refs.rs`, `executor/recursive.rs` |
| functions, procedures, `DO` blocks | `udf.rs`, `executor/function.rs`, `executor/procedure.rs`; NusaScript bodies parse in `parser/script.rs` and run in `executor/script.rs` |
| triggers | `executor/trigger.rs` |
| views and materialized views | `analyzer/view_path.rs`; incremental maintenance in `executor/ivm.rs` |
| sequences | `executor/seqcatalog.rs`, backed by the engine's sequence methods |
| partitioned and inherited tables | `executor/partition.rs`, `executor/inheritance.rs` |
| full-text search, JSON, ranges, geometry, network types, XML, vectors | one module per type family at the crate root (`fts.rs`, `json.rs`, `range.rs`, ...) |
| HNSW vector indexes | `hnsw.rs`; held in memory, and after a restart loaded from the saved graph when it still matches the table, rebuilt otherwise |
| system catalogs and `information_schema` | `executor/system_catalogs.rs` and the `info_*` modules |
| `COPY` | `copy.rs` |
| two-phase commit | `two_phase.rs`, with the engine's prepared-transaction methods |

Routines are `LANGUAGE SQL` or NusaScript (a `BEGIN ... END` block language with variables and
control flow). Other routine languages are refused.

The SQL type system lives entirely in this crate. The engine stores opaque bytes and knows only the
small `ColumnType` vocabulary it needs to persist a schema. Adding a type means an encoding, text and
binary input and output (the binary form is part of the wire protocol), casts, comparison and
ordering, and its behaviour in indexes and in the vectorized path.

## Adding SQL

The end-to-end order of work is in [adding a feature](adding-a-feature.md). The SQL-specific points:

- Start with an `.slt` file that shows the statements and the results you want, including the errors
  and their messages. Register it in `tests/sqllogictest.rs`. It will also run over the wire.
- Decide what is in scope and refuse the rest explicitly with `0A000`. A variant of the syntax that is
  parsed and silently ignored is worse than a clear refusal.
- When the feature creates objects, make it work with schemas (qualified names, `search_path`), with
  `DROP ... CASCADE`/`RESTRICT` and the dependency checks, with renames, with ownership and grants,
  and with transactions (DDL is transactional and rolls back).
- If the feature adds an engine-specific catalog (`nusadb_*`), document its columns in the SQL
  reference; `crates/nusadb-e2e/tests/catalog_docs.rs` checks that the reference lists them as the
  engine has them.
- Update the SQL reference with a runnable example, and run it before you commit it.
- If the statement returns a new command tag, add it to the wire protocol document (section 9.1).
