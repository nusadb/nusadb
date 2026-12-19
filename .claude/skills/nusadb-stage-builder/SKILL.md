---
name: nusadb-stage-builder
description: "Use when building a NusaDB feature that crosses layers, end to end: scoping it, the order of work from the first failing test through parser, analyzer, planner, executor, engine, wire and docs, or the storage path with recovery, checkpoint, format and encryption. Triggers: implement, add feature, build, new statement end to end, new engine capability, treaty method, where do I start, order of work, scope. NOT for reviewing a finished change (use nusadb-code-review), debugging (use nusadb-debug), or a single-layer question (use that layer's skill)."
---

# Adding a feature end to end

The source of truth is [`docs/contributing/adding-a-feature.md`](../../../docs/contributing/adding-a-feature.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Check the Not accepted list and existing features first. Open an issue before changing a format, the protocol, the treaty or the locking model.
- Write the scope down: what it does, what is refused with `0A000`, which limits apply, behaviour with transactions, schemas, privileges, restart and upgrade.
- SQL path: `.slt` first, then parser, analyzer, planner, executor, wire documentation, SQL reference.
- Prefer existing treaty methods. A new one gets a default body in `nusadb-core` and an implementation in `nusadb-btree`.
- Storage path: write the invariant and crash points down, then the reopen and crash tests, then the code; carry the change through checkpoints; handle format, encryption, backup and standby.
- Before review, run the CI checks for what you touched, the long sweeps if recovery, locking or visibility changed, and the code review checklist on your own diff.
- Fix any guide your change made wrong in the same pull request.
