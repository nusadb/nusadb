---
name: nusadb-testing
description: "Use when deciding which tests a NusaDB change needs, writing .slt files, testing crash recovery, fault injection, concurrency or isolation anomalies, or chasing a flaky test. Triggers: test plan, test first, regression test, slt, sqllogictest, over the wire, blocked list, deterministic simulation, seed, dst-fault, WAL prefix, crash test, recovery test, interleaving, write skew, history checker, property test, malformed input, flaky. NOT for diagnosing a specific failure (use nusadb-debug) or benchmarks (use nusadb-performance)."
---

# Testing

The source of truth is [`docs/contributing/testing.md`](../../../docs/contributing/testing.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Write the failing test first. A bug fix starts with a test that fails for the reported reason.
- Test at the lowest layer that shows the behaviour, plus an `.slt` or end-to-end test when users can see it. Use the table in the guide to pick the tests.
- A new `.slt` file needs a `#[test]` in `crates/nusadb-e2e/tests/sqllogictest.rs`; it also runs over the wire. Never edit a blocked file above its pinned line without re-measuring.
- `.slt` runs one session. Multi-session behaviour goes in a Rust test that steps two `TxnId`s on one thread.
- No sleeps for ordering, no assertions on elapsed time, and every seeded test prints its seed.
- Fault points live behind the `dst-fault` feature; a fault that aborts the process is tested in a re-executed child process.
- Recovery changes need a reopen-after-drop test in a temporary directory; log changes need `cargo dst-invariants` in release.
- Decoders of external input get malformed-input tests and must never panic.
- Fast paths get a differential test against the plain path.
- A change that keeps state across a restart puts a `CHECKPOINT` and a restart inside the test; the existing fixtures never checkpoint, so they cannot show what a checkpoint loses.
- Stored-format and catalog changes open a fixture written by the previous release (see nusadb-upgrade-compat).
- Behaviour users reach over the wire is checked on both protocols, simple and prepared.
- Waiting for a background effect uses a clock-based wait with a generous bound, not a count of yields; a slow runner breaks yield loops.
