---
name: nusadb-upgrade-compat
description: "Use when a NusaDB change alters what is stored or how stored definitions are read back: the data format version, catalog rows and record encodings, work done once at the first open of an older directory, fixtures written by an earlier release, and whether an earlier release can still open the directory. Triggers: data format, FORMAT_VERSION, format bump, upgrade step, earlier release, older directory, downgrade, round trip, fixture, catalog row, new column, record kind, first open, upgrade notes. NOT for page and log internals (use nusadb-storage-internals) or test layout in general (use nusadb-testing)."
---

# Upgrade and compatibility

The format rules live in [`docs/contributing/storage-internals.md`](../../../docs/contributing/storage-internals.md)
and the test table in [`testing.md`](../../../docs/contributing/testing.md). The current numbers are
the constants in `crates/nusadb-btree/src/format.rs`; read them on your branch instead of relying on
a number from memory. This file is the list of rules that must not be missed.

Must follow:

- Decide first whether the previous release can still read what the change writes. If it cannot, raise the data format and add an upgrade step, so that the older release refuses the directory untouched. If it can, show it with a run of the previous release binary: new rows or keys it never matches, or trailing fields its decoder already tolerates, are the usual ways.
- Keep a fixture written by the previous release binary under `crates/nusadb-e2e/tests/fixtures/`, named for what it holds, and a test that opens it.
- Test the round trip: this release, then the previous one, then this one again. The second open must find nothing left to do.
- Kill the server before any checkpoint and check that log replay keeps the new records.
- Put a `CHECKPOINT` and a restart inside the test. Identifiers and anything not written into the checkpoint image can change across it; sequence ids are handed out again after a checkpoint, transaction ids are not.
- Work done once at the first open of an older directory is measured on a large one (thousands of objects) against the previous release, for the first and the second open. The first open may pay once; the second must stay close to the previous release.
- Never change silently what an object from an earlier release means. Keep its meaning, and log a warning naming any object an operator should review.
- Write down in `docs/deployment.md` what an earlier release can do to the data while it runs that this release cannot detect afterwards.
- Stored dependencies are recorded as identities when the object is created, from the analysed statement, not found later by matching the stored SQL text; text matching misses spellings.
