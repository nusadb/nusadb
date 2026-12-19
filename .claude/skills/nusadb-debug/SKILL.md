---
name: nusadb-debug
description: "Use when NusaDB returns a wrong result, panics, aborts, refuses to open a data directory, stops a database after a storage error, conflicts with 40001 more than expected, runs out of memory, or hangs. Triggers: bug, wrong result, regression, panic, backtrace, FATAL, abort, refuses to open, format version, corrupt log, database stopped, 40001 storm, 53200, hang, bisect, RUST_LOG. NOT for writing new features (use nusadb-stage-builder) or choosing a test strategy in general (use nusadb-testing)."
---

# Debugging

The source of truth is [`docs/contributing/debugging.md`](../../../docs/contributing/debugging.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Reduce the failure to the smallest `.slt` file or stepped Rust test before reading code.
- Split the stack: in process versus over the wire, simple versus extended protocol, row path versus vectorized and parallel paths (large tables), SIMD versus scalar (`NUSADB_DISABLE_SIMD=1`), in memory versus spilling (`work_mem`), before versus after a restart.
- For visibility bugs, check which read view the statement used and remember that aborted transactions leave no versions.
- A `40001` comes from a write over a row that a still-active transaction changed, or that a transaction committed after the snapshot (taken at `BEGIN` under `REPEATABLE READ` and `SERIALIZABLE`, per statement under `READ COMMITTED`); locks never wait.
- An abort with a `FATAL` line, a stopped database, and a refusal to open are deliberate. Read the message for the reason; do not remove the check.
- Fix the cause, then look for the same bug in sibling paths (both protocols, `UPDATE` and `DELETE`, row and vectorized, in memory and spilling).
- Never weaken a test to make it pass. Durability fixes need `cargo dst-invariants`.
