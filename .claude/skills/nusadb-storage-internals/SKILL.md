---
name: nusadb-storage-internals
description: "Use when working inside NusaDB's storage engine (nusadb-btree, nusadb-wal): clustered B-link trees, row ids, MVCC versions and read views, rollback and purge, secondary index pages, the redo log and recovery, checkpoint images and page segments, the PagedStore page cache and spill file, data format versions, the no-wait lock table, first-updater-wins, and SERIALIZABLE checks. Triggers: B-link, B+tree, node split, row id, Tid, xmin, xmax, undo, read view, purge, keytree, WAL, commit fsync, group commit, recovery, torn tail, checkpoint, btree.wal.ckpt, segments, PagedStore, eviction, spill, format version, lock table, 40001, SSI, phantom. NOT for SQL planning (use nusadb-sql-advanced) or Rust idioms (use nusadb-rust-patterns). There is no LSM engine."
---

# Storage internals

The source of truth is [`docs/contributing/storage-internals.md`](../../../docs/contributing/storage-internals.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- The B-tree engine is the only engine. `BtreeEngine::new()` is in memory; `BtreeEngine::open(path)` is durable.
- Rollback restores the exact previous leaf bytes, so aborted transactions leave no versions. Protect that property.
- A page change is applied first and logged right after, under the same latch and in replay order. That is safe only because pages become durable solely through a checkpoint taken with no transaction active. Any new write-back path must be log-before-apply.
- The commit fsync is the durability point; failure after the marker aborts the process.
- Recovery replays committed transactions only. A torn tail is truncated; damage in the middle of the log refuses open.
- Segments are immutable and the image is replaced by atomic rename. Spilled pages are never durable.
- Changing record kinds, the image, or page or row layouts changes the format: raise the version, add an upgrade step, keep an old-format fixture, refuse newer formats.
- Locks never wait. Conflicts are `40001` at every isolation level; no deadlock can form and the engine never raises `40P01`. `SERIALIZABLE` does not detect phantom inserts into an index range.
