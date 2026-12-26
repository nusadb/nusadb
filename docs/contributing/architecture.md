# Architecture and layering

[`ARCHITECTURE.md`](../../ARCHITECTURE.md) has the seven layers and the crate map. This guide is
about the rules that keep that map true, and about the places where the code today is not as clean
as the rules, so you do not copy an exception by accident.

## The dependency graph as it is

These edges come from the crates' `Cargo.toml` files (normal dependencies only):

```text
nusadb-core      <- wal, btree, sql, wire, server, storage, sim, test-utils
nusadb-wal       -> core
nusadb-btree     -> core, wal
nusadb-sql       -> core
nusadb-wire      -> core, sql
nusadb-server    -> core, sql, btree, wire
nusadb-cli       -> wire
nusadb-libnusa   -> wire
nusadb-capi      -> libnusa
nusadb-storage   -> core
nusadb-sim       -> core
nusadb-test-utils -> core
nusadb-e2e       (dev-dependencies only: core, sql, btree, wire, test-utils)
```

Three things in that list matter more than the rest.

`nusadb-sql` does not depend on `nusadb-btree`. The SQL layer only ever sees `&dyn StorageEngine`.
It takes the B-tree engine as a dev-dependency so its own tests can run against the real thing,
and that is the only place it names it. If you find yourself wanting a `nusadb-btree` type inside
`nusadb-sql/src`, the thing you need belongs in the treaty (below) or in `nusadb-core`.

`nusadb-server` is the composition root. It is the one production crate that knows which concrete
engine runs: it opens a `BtreeEngine` per database, hands each to the SQL layer, and starts the
wire server, the checkpoint worker and the purge cadence. Wiring decisions (which store, which
limits, which background tasks) belong there, not inside the layers.

`nusadb-storage` is not on the server's path. It holds a disk manager, a buffer pool, page and
B-tree primitives and a catalog that the engine does not use; the engine has its own page cache
(`PagedStore` in `nusadb-btree`). Do not build new engine features on `nusadb-storage` types. Its
tests are still a useful reference for page-level fault injection with `nusadb-sim`.

An inner crate never imports an outer one, and there are no cycles. Shared vocabulary that more
than one layer needs goes into `nusadb-core`.

## Ports

`nusadb-core` defines the seams the rest of the workspace is built against.

`StorageEngine` and `TupleScan` (`nusadb-core/src/engine.rs`) are the treaty between the storage
and transaction spine and the SQL surface. `BtreeEngine` implements them. Tuples cross the seam as
opaque bytes: the engine stores `&[u8]` on the way in and hands back `SharedTuple`
(`Arc<[u8]>`) from a scan, so a scan shares a row instead of copying it, and the SQL layer owns
every value encoding. Transactions are named by `TxnId` rather than by a borrowed handle, which is
what lets one statement read and write the same transaction (`INSERT ... SELECT`) without fighting
the borrow checker.

`PageStore`, `Clock` and `Rng` (`nusadb-core/src/traits.rs`) are the ports for pages, time and
randomness. `PageStore` has four implementations that matter: `MemPageStore` and `PagedStore` in
`nusadb-btree` (the in-memory engine and the durable page cache), and `SimStorage` and
`FaultingStorage` in `nusadb-sim` (seeded fault injection).

`nusadb-core` itself is `#![forbid(unsafe_code)]` and depends on nothing internal.

The analyzer asks its questions about names, privileges and metadata through the `Catalog` trait
(`nusadb-sql/src/analyzer/mod.rs`). The full implementation over an engine is
`nusadb_wire::EngineCatalog`, the one every connection uses; an application that analyzes
statements itself builds one per statement with `EngineCatalog::new(engine, txn, user, settings)`.
A smaller catalog keeps the trait's defaults for what it does not answer, and the defaults for
inheritance and partitions answer that there are none: through such a catalog a query on a
partitioned or inherited parent reads the parent's own storage only, which for a partitioned table
is empty. Analyze with `EngineCatalog` wherever the database may hold either.

## Changing the treaty

A change to `StorageEngine` touches both halves of the engine, so treat it as an API change:
explain it in the pull request and keep it small.

Most treaty methods have a default body, either a sensible fallback or an error saying the engine
does not support the operation. Adding a method with a default is the usual way to grow the
treaty, because it does not break other implementations (test doubles included). Changing a
signature is a breaking change for every implementor.

`nusadb_core::Error` is not `#[non_exhaustive]`. Adding a variant breaks every exhaustive `match`
on it, so search for those and handle the new variant deliberately. Each variant maps to a
SQLSTATE in `Error::sqlstate`; a new one needs a code that the
[error tables](../sql-reference.md#error-codes) and the wire protocol's error section already
document, or a documentation change in the same pull request (a test enforces the class against
section 14 of the protocol document, see [code standards](code-standards.md#errors-and-sqlstates)).

## Where async is allowed

`tokio` is a dependency of `nusadb-wire`, `nusadb-server`, `nusadb-cli`, `nusadb-libnusa` and
`nusadb-capi`, and of the end-to-end tests. Nothing below the wire layer is async. The wire server
runs SQL work on blocking threads (`spawn_blocking`), except a few bounded statements it runs
inline on the reactor, and calls into `nusadb-sql` synchronously.

Keep it that way. The engine and the SQL layer stay synchronous so that their behaviour does not
depend on a runtime's scheduling, so they can be driven step by step from a test, and so a
blocking call (an fsync, a spill file) never stalls a reactor thread. One consequence shows up in
`nusadb-sql/src/retry.rs`: a statement that runs inline on the reactor does not sleep for its retry
back-off; it is handed back to the blocking pool, which retries it there.

## Time, randomness and files in engine code

The rule in `CONTRIBUTING.md` is that engine code takes time, randomness and page I/O through the
ports, so a test can replace them. That is the direction to follow. It is not yet fully true of
the B-tree engine, and you should know the exceptions before you read the code:

- the durable engine writes its log, checkpoint image and page segments with `std::fs` directly;
  only page reads and writes go through `PageStore`;
- every commit marker carries the wall-clock time in milliseconds (point-in-time recovery replays
  up to a moment), and new page segment names are stamped from the system clock;
- a few waits (the database lock at open, the checkpoint admission pause) measure elapsed time
  with `Instant`;
- the at-rest cipher takes its keys, key ids and nonce bases from the operating system's random
  source (`nusadb_wal::crypto::random_bytes`, over `getrandom`), not from `Rng`. Key material has
  to come from a real random source, so this one stays.

New code should not add to that list, except key material and nonces, which come from
`random_bytes` as the cipher's do. If a feature needs time or other randomness, take it as a
parameter or through the ports, or keep it out of anything a test has to reproduce exactly (a
segment name only has to be unique; a commit order has to be deterministic). How the engine is
tested despite these exceptions is in [testing](testing.md#deterministic-tests-for-the-engine).

## The SQL layer keeps the parser at arm's length

`nusadb-sql` parses with the `sqlparser` crate, but its types stop at `nusadb-sql/src/parser`.
Everything after that works on the crate's own AST in `nusadb-sql/src/ast`. This keeps a parser
upgrade from rippling through the analyzer and planner, and it is where the accepted SQL surface is
enforced: the parser converts what it recognises and refuses the rest with `0A000`. See
[SQL features](sql-features.md).

## Recording a decision

When a change moves a boundary or makes a choice that is expensive to reverse (an on-disk format,
a protocol rule, a locking policy, a new crate), write it down in `ARCHITECTURE.md` with the
context, the decision, and its consequences, as the encryption-at-rest record there does. A useful
test: if two reviewers could reasonably disagree about it a year from now, record it.
