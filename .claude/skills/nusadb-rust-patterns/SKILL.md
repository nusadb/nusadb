---
name: nusadb-rust-patterns
description: "Use when writing or reshaping NusaDB engine code in Rust: error types and propagation, when to fail-stop, integer conversions for on-disk and on-wire lengths, ownership of row bytes, latches, atomics, threads, async boundaries, and any unsafe or SIMD code. Triggers: Result, thiserror, unwrap, expect, panic, abort, overflow, try_from, Arc, SharedTuple, Mutex, RwLock, parking_lot, atomic ordering, spawn_blocking, unsafe, SAFETY comment, target_feature, AVX2. NOT for lint configuration (use nusadb-code-standards), finding a bug (use nusadb-debug), or storage design (use nusadb-storage-internals)."
---

# Rust patterns

The source of truth is [`docs/contributing/rust-patterns.md`](../../../docs/contributing/rust-patterns.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Return `Result` and use `?`. `unwrap` and `unimplemented!` are denied in production code; `expect`, `panic!`, `todo!` and indexing fail CI unless allowed with a reason.
- Cross-crate errors go through `nusadb_core::Error`; a poisoned lock becomes an error, not a panic.
- A user mistake never surfaces as `XX000`.
- When durable state is unknown (a commit fsync failed after the marker was written) the engine aborts the process; when memory may disagree with the log, it stops the database. Use `std::process::abort`, not `panic!`, because a panic in a blocking task is caught and the server keeps serving.
- Lengths written to disk or the wire use `try_from` and return an error; never a narrowing `as`.
- Scans hand out `SharedTuple` (`Arc<[u8]>`); do not copy it into a `Vec` per row, never mutate shared bytes.
- Follow the existing latch order, keep critical sections short, never hold a guard across `.await`, never block a reactor thread, and justify every atomic `Ordering`.
- No `unsafe` in the library code of `nusadb-core`, `nusadb-wal` or `nusadb-btree`. Elsewhere every new `unsafe` block needs a `// SAFETY:` comment, every new `unsafe fn` a `# Safety` section, `#[target_feature]` code a run-time check and a scalar fallback, and a bit-for-bit test against the scalar path.
