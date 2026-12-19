# Adding a feature end to end

The order of work for a change that crosses layers, from the first test to the merged pull request.
Two worked paths follow: a SQL feature, which is the common case, and a storage feature, which
needs more care. The other guides hold the detail; this one strings them together.

## Before writing code

Check that the feature is not already there under another spelling, and whether it is on the
[Not accepted](../sql-reference.md#not-accepted) list, which means someone decided to refuse it
rather than half-build it. For anything that changes a format, the protocol, the treaty or the
locking model, open an issue first and agree on the approach; those are expensive to undo.

Decide the scope in writing, in the issue or the pull request: what the feature does, which
variants are refused with `0A000`, which limits apply, and how it behaves with transactions,
schemas, privileges, a restart and an upgrade. Most review comments on large changes are about
something the author did not decide explicitly.

## A SQL feature

1. Write the `.slt` file first ([testing](testing.md#the-slt-corpus)). Put the successful cases,
   the error cases with their messages, and the boundaries in it. Register it in
   `crates/nusadb-e2e/tests/sqllogictest.rs`. It fails, which is the point.
2. Parse it. Convert the `sqlparser` tree into the crate's own AST in `nusadb-sql/src/parser/`, and
   refuse variants you are not building with `0A000`. Add parser unit tests for the conversion and a
   negative test for each refusal.
3. Analyze it. Resolve names through the `search_path`, check types (no implicit conversion beyond
   the ones the SQL reference lists), and check privileges on every object the statement reaches
   ([SQL features](sql-features.md)).
4. Plan it. Produce physical operators; make `EXPLAIN` show something a user can read.
5. Execute it. If it loops over rows, add a cancel check point. If it holds rows, count them against
   `work_mem` and spill or refuse with `53200`. If it recurses, call the stack check. If it reads
   protected tables, let policies decide first. If the plan can take the vectorized path, make sure
   both paths agree and add a differential test.
6. If the engine has to do something new, prefer composing existing treaty methods. If you cannot,
   add a method with a default implementation to `StorageEngine` in `nusadb-core`, implement it in
   `nusadb-btree`, and follow the storage path below for its durability.
7. Check the wire. New command tags and SQLSTATE classes go into `docs/wire-protocol.md`; the
   docs-vs-code test fails until they do. The `.slt` file already runs over a connection; add a
   Rust test if the feature behaves differently on the extended protocol, with cursors, or across
   sessions.
8. Document it in the SQL reference with an example you ran, and in the error table if it introduces
   a code.

## A storage feature

1. Write down the invariant the feature must keep, and the crash points that could break it, before
   writing code ([storage internals](storage-internals.md)).
2. Write the tests first: a reopen test in a temporary directory, a crash test that drops the engine
   without a checkpoint, and for anything logged, a run of the prefix sweep. If the feature has a
   failure mode that should stop the process, add a fault point under the `dst-fault` feature and a
   child-process test.
3. Implement it in `nusadb-btree`. Keep the apply-then-log pair under one latch and in replay
   order; make replay apply only committed work; make rollback and `ROLLBACK TO SAVEPOINT` restore
   exactly what was there, with compensation records when the transaction later commits.
4. Carry it through the checkpoint image and back, and through an incremental checkpoint and a full
   rewrite.
5. If the on-disk format changes, raise the format version, write the upgrade step, keep a fixture
   written by the current release, and test that a newer format is refused.
6. Seal any new file when encryption is on, and make sure backup, restore, the archive and the standby
   still handle the database (the backup and point-in-time recovery tests in `nusadb-btree/tests`
   are the place to extend).
7. If it changes what the server does, wire it in `nusadb-server` and document new flags in
   [deployment](../deployment.md).

## Before asking for review

Run the Rust checks CI runs:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo test --workspace --no-fail-fast
```

If you changed recovery, locking or visibility, also run the long sweeps in release
(`cargo dst-invariants` and the history sweep alias next to it in `.cargo/config.toml`). Then review
your own diff with the [code review](code-review.md) checklist, as someone who wants it to fail.

In the pull request, say what changed and why, which layers and crates it touches, which decisions
you made about scope, and what you did not do. If the change made a guide in this directory wrong,
fix the guide in the same pull request.
