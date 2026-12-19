# Testing

A database is only as good as the evidence that it keeps committed data and returns right answers.
This guide covers which tests a change needs, how the engine is tested for recovery and
concurrency, and how to write and run the `.slt` corpus. Where test files go is in
[project structure](project-structure.md#where-a-test-goes).

## The shape of the suite

Think of the suite as layers, from many fast narrow tests to a few slow broad ones. A change gets
tests at the lowest layer that can show its behaviour, plus one higher up if users can see it.

| Layer | What it proves | Where |
| --- | --- | --- |
| unit tests | a codec, a node split, a checksum, an evaluator branch | `#[cfg(test)]` in the module |
| property tests | an invariant over generated input (encode then decode is identity, a tree stays ordered) | `proptest`; today only `nusadb-storage` uses it, any crate may |
| crate integration tests | the crate's public API, one module per file | `crates/<crate>/tests/` |
| engine recovery and concurrency | committed data survives the crash points the tests cut at; the anomalies they check do not occur | `crates/nusadb-btree/tests/` |
| SQL behaviour | results, errors and edge cases of the SQL surface | the `.slt` corpus |
| end to end | several sessions, the wire protocol, restarts, catalogs, privileges | `crates/nusadb-e2e/tests/` |
| docs against code | the protocol document lists every SQLSTATE class and command tag the code sends | `nusadb-wire/tests/test_docs_match_code.rs` |

Benchmarks are not tests; they are covered in [performance](performance.md).

## Test first

Write the test before the change. For a feature, the failing test is the specification: an `.slt`
file that shows the statement and the result you expect, including the errors. For a bug, start
with a test that fails on the current code for the reason the bug report gives; then make it pass
with the smallest change that fixes the cause, then tidy up. The test goes in the same commit as
the fix, so every commit still passes the suite (see
[what one commit holds](workflow.md#what-one-commit-holds)). A bug fix without a test that failed
before it is not finished, because nothing stops the bug coming back.

Name a test for the behaviour it pins (`an_update_that_loses_a_race_reports_40001`), not for the
function it calls. When a test exists because of a specific failure, say in a comment what went
wrong, so whoever reads it later knows what it is guarding.

## Running tests

```bash
cargo test-core                     # one crate (also test-wal, test-btree, test-sql, test-wire)
cargo test -p nusadb-sql --test test_on_conflict    # one test file
cargo test -p nusadb-core sqlstates                 # tests whose name contains a filter
cargo test --workspace --no-fail-fast               # the whole workspace, as CI does
```

The `cargo test-all` alias runs `test --workspace --all-targets`, which also covers the benchmark
targets.

The development profile builds dependencies at `opt-level = 3` and workspace crates at `1`, so the
suite runs at a reasonable speed without a release build. A few long sweeps are marked `#[ignore]`
and meant for release builds; `.cargo/config.toml` has aliases for the important ones, each with a
comment saying what it checks:

```bash
cargo dst-invariants    # 16 seeds, WAL cut every 7 bytes; each cut must recover a committed prefix
cargo tpcc-bench        # order-entry throughput baseline (a measurement, not a pass/fail)
```

A third alias in the same file runs the serializability history sweep over at least 200 seeded
concurrent histories.

## Deterministic tests for the engine

A failure you cannot reproduce cannot be fixed with confidence. The engine's correctness tests are
built so that every failure replays from a seed or a fixed script.

Seeded workloads. `nusadb-btree/tests/test_dst_invariants.rs` runs a seeded sequence of committed
and aborted transactions, then reopens the engine from byte prefixes of its log. Every cut models a
crash that lost the tail. Each must recover, and the visible state must be exactly the transactions
whose commit marker is inside the cut, in order: never part of a transaction and never an aborted
one. The workload generator is a small seeded PRNG in the test, so a failing seed is the whole
reproduction. Print the seed in the assertion message.

Fault points. The `dst-fault` feature of `nusadb-btree` compiles in a few one-shot fault points (a
failing log append, a failing commit fsync). Production builds never enable it; the crate turns it
on for its own tests through a dev-dependency on itself, so `cargo test -p nusadb-btree` runs them
with no flags. A fault that makes the process abort is tested in a child process: the test re-runs
its own binary with an environment variable, lets the child die, and then checks from the parent
that the child died the right way and that recovery gives the right answer
(`test_commit_fsync_failstop.rs`).

Real files in temporary directories. Recovery tests open a durable engine in a
`tempfile::TempDir`, write, drop it without a checkpoint (a crash), reopen, and compare. Corruption
tests damage specific bytes: a torn tail must be truncated, a damaged record in the middle of the log
must make open refuse and leave the file untouched (`test_wal_midlog_corruption.rs`), and a damaged
page that a row or index change, or purge, then meets must stop the database rather than let a
checkpoint make bad memory durable, while a plain read of it only fails (`test_fail_stop.rs`).

Page-level fault injection. `nusadb-sim` provides `SimStorage` and `FaultingStorage`, which inject
torn writes, fsync failures and power loss at seeded rates behind the `PageStore` port. The
`nusadb-storage` tests use them. The B-tree engine does not run on them today (its log and image
files bypass `PageStore`, see [architecture](architecture.md#time-randomness-and-files-in-engine-code)),
which is why its own tests use the techniques above.

Whatever the technique, a deterministic test never depends on how fast the machine is. Do not
sleep to let something happen, and do not assert that something took less than a given time. If a
test needs an ordering, create it explicitly.

## Concurrency

Most concurrency bugs are about interleavings, and the treaty makes interleavings easy to write:
transactions are `TxnId`s, so one test thread can begin two transactions and step them in the
order it wants.

```rust
let t1 = engine.begin(IsolationLevel::ReadCommitted)?;
let t2 = engine.begin(IsolationLevel::ReadCommitted)?;
run_in(&engine, t1, "UPDATE accounts SET bal = bal - 10 WHERE id = 1")?;
let err = run_in(&engine, t2, "UPDATE accounts SET bal = bal + 5 WHERE id = 1").unwrap_err();
assert_eq!(err.sqlstate(), "40001");
```

`nusadb-sql/tests/test_update_conflict.rs` is a complete example of the pattern. Use it for every
specific anomaly you want to rule out: lost update, write skew under `SERIALIZABLE`, a phantom
insert under a full scan, a constraint check racing a delete.

For properties over many interleavings, `nusadb-btree/tests` has a history checker: seeded workers
run list-append transactions, the test rebuilds the dependency graph from the final state and the
recorded reads, and fails on any cycle that the isolation level forbids. If you change locking,
visibility, commit ordering or the `SERIALIZABLE` checks, run the long sweep in release before you
ask for review.

When you do need real threads (to test that latches do not deadlock, or that a background worker
coexists with writers), synchronise with a `Barrier` or a channel, assert on invariants rather than
on timing, and keep the test bounded so a hang fails instead of stalling CI.

## The .slt corpus

SQL behaviour is specified in `.slt` files (the sqllogictest format) under
`crates/nusadb-e2e/tests/slt/`, grouped by area. A file is a script:

```text
# What this file covers, and why the edge cases below matter.

statement ok
CREATE TABLE t (id INT PRIMARY KEY, v TEXT)

statement ok
INSERT INTO t VALUES (1, 'a'), (2, NULL)

query IT rowsort
SELECT id, v FROM t
----
1 a
2 NULL

statement error duplicate key
INSERT INTO t VALUES (1, 'b')
```

`query` takes one letter per column (`I` integer, `T` text, `R` real) and an optional `rowsort` when
the order is not part of what you are testing. `statement error` takes a pattern that the error
message must match. Each file runs against a fresh in-memory engine through one session, so it can
test a transaction block but not two sessions at once; put multi-session behaviour in a Rust test.

Every file runs twice.

1. In process, through `crates/nusadb-e2e/tests/sqllogictest.rs`. That runner has one `#[test]`
   per file, and a guard test fails if a corpus file has no `#[test]`, so a new file needs a new
   entry:

   ```rust
   #[test]
   fn slt_p2_not_null_entry_points() {
       run_slt("tests/slt/p2_dml/not_null_entry_points.slt");
   }
   ```

   Run one file with `cargo test -p nusadb-e2e --test sqllogictest slt_p2_not_null_entry_points`.

2. Over a real connection, through `sqllogictest_over_wire.rs`, which finds every file itself.
   Files that cannot pass over the wire yet are listed with a reason and a pinned line number in
   `crates/nusadb-e2e/tests/slt_over_wire_blocked.txt`. The list can only shrink: a listed file that
   starts passing fails the suite until its line is removed, and editing a blocked file above its
   pinned line also fails it. Read the header of that file before changing a blocked `.slt`. To run
   part of the corpus over the wire:

   ```bash
   SLT_WIRE_ONLY=p12_txn cargo test -p nusadb-e2e --test sqllogictest_over_wire every_corpus_file_runs_over_the_wire
   ```

A good `.slt` file covers the boundaries, not just the happy path: `NULL` in every argument
position, empty tables and empty groups, the minimum and maximum of each type, overflow, values just
inside and just outside a constraint, a statement the surface refuses (with `0A000`), and the same
query with and without an index.

## What a change needs

| Change | Tests |
| --- | --- |
| new or changed SQL | `.slt` with results and errors; a Rust e2e test if it involves several sessions, privileges or restarts |
| a refused construct | an `.slt` `statement error` so the refusal is pinned and cannot widen silently |
| storage, log, checkpoint, recovery | a crash or reopen test in `nusadb-btree/tests`; for log changes, a run of the prefix sweep |
| locking, visibility, isolation | a stepped interleaving per anomaly; the history sweep in release |
| an on-disk format change | a round-trip test, a test that opens data written in the old format (keep it as a fixture), and a test that a newer format is refused |
| a wire message | encode and decode round trip in `nusadb-wire/tests`, a malformed-input test, and the docs check |
| a decoder of external input | malformed-input tests (truncated, oversized lengths, arbitrary bytes): it returns an error, never panics |
| privileges or row-level security | an e2e test as a role without the privilege, over both the simple and the extended protocol |
| a fast path (SIMD, vectorized, parallel, spill) | a differential test that compares it with the plain path on the same input |

There are no fuzz targets in this repository, and property tests are still rare. So when you
change a decoder of anything that comes from a file or a socket (a log record, a page, a wire
frame, a value's binary form), add tests that feed it malformed input: truncated buffers, length
prefixes larger than the data, counts past the maximum, and arbitrary bytes. `proptest` is
already a workspace dev-dependency for the last of these. The decoder must return an error every
time and never panic.

## When a test fails intermittently

A test that sometimes fails is reporting a bug, either in the code or in the test. Do not retry it
until it passes, and do not raise a timeout to make it quiet. Find the ordering it depends on:
usually it is a sleep, a wall-clock assertion, or two threads racing on something the test assumed
was ordered. Fix the cause, or open an issue with the seed and the output.
