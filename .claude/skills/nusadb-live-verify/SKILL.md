---
name: nusadb-live-verify
description: "Use before claiming that a NusaDB fix works, a behaviour changed or a number improved: run it on a release build of the change and compare it with the previous release and master on the same script. Triggers: verify, prove, reproduce, live check, release binary, compare with the previous release, before and after, does it work, numbers for the pull request. NOT for writing unit or end-to-end tests (use nusadb-testing) or profiling (use nusadb-performance)."
---

# Checking a claim on a running server

Tests show the cases someone thought of; a run of the release binary shows what a user gets. Use
this together with [`docs/contributing/testing.md`](../../../docs/contributing/testing.md) and
[`performance.md`](../../../docs/contributing/performance.md).

Must follow:

- Build a release binary of the exact commit with `cargo build --release -p nusadb-server`. After `cargo clean -p <crate>`, also run `cargo clean --release -p <crate>`, or the release build keeps old code.
- Give each checkout its own `CARGO_TARGET_DIR`; two checkouts sharing one rebuild each other's artefacts.
- Run the same script on three binaries: the previous release, current master and the change. Note the commit of each.
- Use a fresh data directory for every run, and also a directory written by the previous release whenever stored data is involved.
- Check both protocols when it matters; the simple query path and prepared statements can differ.
- Only stop processes you started.
- For numbers, report the minimum of at least two rounds with the hardware, the build and the power state of a laptop.
- Report what was run, on which binary, and the result beside the previous release. If something could not be run, say so; do not fill the gap with what should happen.
