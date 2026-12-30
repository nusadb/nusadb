---
name: nusadb-performance
description: "Use when making NusaDB faster or measuring it: benchmarks, profiling, allocation, the vectorized and parallel executor paths, SIMD kernels, spilling, page cache sizing, commit throughput, conflicts under contention. Triggers: slow, optimize, benchmark, criterion, cargo bench, profile, flame graph, allocation, vectorized, BATCH_SIZE, SIMD, parallel aggregate, work_mem, spill, max-resident-bytes, group commit, checkpoint cost, throughput, EXPLAIN ANALYZE. NOT for correctness tests (use nusadb-testing) or storage design (use nusadb-storage-internals)."
---

# Performance

The source of truth is [`docs/contributing/performance.md`](../../../docs/contributing/performance.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- State the question as a number, write the benchmark, and record a baseline with hardware, build profile and data size before changing anything.
- Profile a release build before optimising. Change one thing, measure again under the same conditions, and compare distributions.
- A faster result that differs is a bug. Keep a differential test against the plain path.
- Benchmark release builds; keep `overflow-checks` on.
- Know the routing: the vectorized path takes single-table `SELECT`s with an estimated scan of 50,000 rows or more; a parallel aggregate, grouped or not, needs 100,000 or more and, on the server, `ANALYZE` statistics. Measure on analyzed tables.
- Look for per-row allocation first: copying `SharedTuple`, cloning schemas, building strings to compare.
- Under contention, report commits per second and retries per commit together.
- Numbers in a pull request carry the hardware, build, data size and run count. No comparisons with other database products.
- Compare against the previous release and current master on the same machine, minimum of at least two rounds.
- Work added at open is measured on a large directory for the first and the second open; per-row cost added to `INSERT` is measured inside a transaction, where the commit's fsync does not hide it.
