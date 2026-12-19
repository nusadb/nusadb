# Performance

Measure first, change one thing, measure again, and keep the result correct. This guide covers the
method, the benchmark tools in the repository, and the parts of the engine that most often matter.

## Method

Start with a question you can answer with a number: "a point lookup by primary key on a table of
a million rows takes how long?" A vague goal ("make scans faster") produces changes nobody can
evaluate.

Then:

1. Write the benchmark or the measurement first, and run it on the current code to get a
   baseline. Note the machine (CPU, core count, memory, operating system, and whether it was on
   battery), the build profile, and the data size.
2. Profile before you change anything. A sampling profiler on a release build shows where the time
   goes; the release profile keeps line tables (`debug = "line-tables-only"`) so stacks resolve
   without a full debug build. Guessing the hot spot is usually wrong, and the code has comments
   recording optimisations that were built, measured, and dropped because they bought nothing
   (`nusadb-btree/tests/bench_olc_readers.rs` explains one).
3. Change one thing.
4. Measure again under the same conditions. Repeat runs and compare distributions, not single
   numbers; criterion reports a confidence interval and whether the change is outside the noise.
   If the difference is inside run-to-run variation, you have not shown an improvement.
5. Keep the result honest in the pull request: the before and after numbers, the hardware, the
   command that produced them.

A speed-up that changes a result is a bug. A fast path needs a plain path that defines the right
answer and a test that compares the two (see [testing](testing.md#what-a-change-needs)).

## Tools in the repository

Benchmarks live in `benches/` of the crates that have them, each declared in its `Cargo.toml` with
`harness = false`. All but `wal_append`, which counts allocations, use criterion:

| Crate | Benchmarks |
| --- | --- |
| `nusadb-wal` | `wal_append`, `group_commit` |
| `nusadb-sql` | `vectorized_filter`, `json_ops`, `autocommit_retry`, `hnsw_build` |
| `nusadb-server` | `alloc` |
| `nusadb-storage` | `disk_io`, `buffer_pool`, `page_insert` (this crate is not on the server's path) |

```bash
cargo bench -p nusadb-wal --bench wal_append
cargo bench-all                       # every benchmark in the workspace
```

Engine-level probes are ignored tests in `nusadb-btree/tests`, run in release:

```bash
cargo test -p nusadb-btree --release --test bench_point_hops -- --ignored --nocapture
cargo tpcc-bench                      # order-entry throughput across storage, isolation and workers
```

For SQL, `EXPLAIN ANALYZE` runs a statement and reports actual rows per plan node and total time
(see [reading a plan](../sql-reference.md#reading-a-plan-explain)). Estimates and costs appear once a
table has statistics, from `ANALYZE` or the background worker.

## Build profiles

The release profile uses thin LTO, one codegen unit, and keeps `overflow-checks` on: an overflow
traps in production because a silently wrapped length or id is worse for a database than the small
cost of the check. Do not turn it off for a benchmark; measure what ships. The development profile
compiles workspace crates at `opt-level = 1` and dependencies at `3`, so tests are not painfully
slow, but never benchmark a debug build.

On 64-bit ARM, `.cargo/config.toml` enables the AES and carry-less multiply instructions for the
at-rest cipher; on x86-64 they are detected at run time. The server has an optional `mimalloc`
feature (`cargo build -p nusadb-server --release --features mimalloc`) that replaces the global
allocator; compare with and without it when you measure allocation-heavy work.

## Where time usually goes

The executor has two paths. Every plan can run row at a time. A single-table `SELECT` whose
estimated scan is at least 50,000 rows is routed to the vectorized path, which processes
`RecordBatch`es of up to `BATCH_SIZE` (1024) rows and falls back to the row path for any plan shape
it does not support.
The threshold comes from measurement: below it the batch overhead does not pay for itself.
An aggregate over a table scan, grouped or not and with or without a filter, can run on several
threads when the estimate is at least 100,000 rows and every aggregate can be merged in any order.
When spilling is configured, as it is on the server by default, it also needs `ANALYZE` statistics
that put the number of groups at 4,096 or fewer. The vectorized decision uses the `ANALYZE` row
count when there is one and the engine's approximate count otherwise. Measure on analyzed tables.

SIMD kernels in `nusadb-sql/src/vectorized/simd.rs` and `vector.rs` use AVX2 on x86-64 after a
run-time check and scalar loops elsewhere. `NUSADB_DISABLE_SIMD` forces the scalar loops, which
gives you an A/B on one machine.

Allocation is the most common hidden cost. Scans share row bytes (`SharedTuple` is an
`Arc<[u8]>`); copying them into a fresh `Vec` per row, cloning a schema per row, or building a
`String` to compare two values will show up in a profile long before any algorithmic issue does.
Reuse buffers across a batch.

Memory limits change plans. Most sorts, aggregates, hash joins and window functions that pass
`work_mem` spill to disk instead of failing, which is correct but slower; a few stages (the inner
side of a nested-loop join, an `IN` subquery's set, some window frames) fail with `53200` instead
(see [deployment](../deployment.md#one-query-one-transaction-one-load)). When a benchmark of an
operator slows sharply at some size, check whether it started spilling.

On the storage side, the things that move numbers are the page cache bound
(`--max-resident-bytes`: a scan of data that does not fit reads from segments), the commit fsync
(shared between concurrent committers by group commit, so throughput depends on concurrency), the
checkpoint (its pause and its incremental cost grow with the pages changed since the last one), and
encryption at rest, whose measured cost is in the decision record in
[`ARCHITECTURE.md`](../../ARCHITECTURE.md).

Under contention the limit is often not speed but conflicts. Locks never wait, so a hot row turns
into `40001` retries. Measure commits per second and retries per commit together; a change that
raises raw speed but also raises retries may lower throughput.

## Publishing numbers

Benchmark numbers in a pull request, a doc or a comment say what was measured, on what hardware,
with which build and data size, and how many runs. A number without that context cannot be checked
and will be questioned. Do not compare against other database products in the repository.
