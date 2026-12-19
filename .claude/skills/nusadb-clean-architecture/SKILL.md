---
name: nusadb-clean-architecture
description: "Use when deciding where code belongs across NusaDB's layers or crates, changing the StorageEngine treaty in nusadb-core, adding a crate dependency, introducing async, or reading time, randomness or files in engine code. Triggers: layering, dependency direction, ports, treaty, StorageEngine, PageStore, Clock, Rng, composition root, async boundary, decision record. NOT for file and folder naming (use nusadb-project-structure), lint and style rules (use nusadb-code-standards), or storage engine internals (use nusadb-storage-internals)."
---

# Architecture and layering

The source of truth is [`docs/contributing/architecture.md`](../../../docs/contributing/architecture.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Read the dependency graph in the guide before adding a `[dependencies]` entry. An inner crate never imports an outer one, and there are no cycles.
- `nusadb-sql` must not depend on `nusadb-btree` outside dev-dependencies. If SQL code needs an engine capability, it goes through `&dyn StorageEngine`.
- Concrete wiring (which engine, which limits, which background workers) belongs in `nusadb-server`, the composition root.
- Do not build on `nusadb-storage`; it is not on the server's path.
- Grow the treaty by adding methods with default bodies. Changing a signature, or adding a variant to `nusadb_core::Error` (not non-exhaustive), breaks implementors and matches; handle that deliberately.
- A new `Error` variant needs a SQLSTATE that the error tables document.
- No `tokio` or async below the wire layer. Hand blocking work in the wire server to `spawn_blocking`.
- Do not add new direct uses of the system clock, randomness or file I/O to engine code; the guide lists the existing exceptions so they are not copied. Key material and nonces are the one exception: they come from `nusadb_wal::crypto::random_bytes`, never from `Rng`.
- `sqlparser` types stay inside `nusadb-sql/src/parser`.
- Record a decision that moves a boundary or a format in `ARCHITECTURE.md`.
