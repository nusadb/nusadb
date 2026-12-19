# Rust patterns

How engine code handles errors, failure, integers, threads and `unsafe`. The lint levels that back
some of this are in [code standards](code-standards.md); the reasons behind the layering are in
[architecture](architecture.md).

## Errors

`nusadb-core`, `nusadb-sql` and `nusadb-wire` each define their error enum with `thiserror` in
`error.rs`; the client library `nusadb-libnusa` writes its `Error` by hand in a file of the same
name. `nusadb-wal`, `nusadb-btree`, `nusadb-storage` and `nusadb-sim` have no error type of their
own and use `nusadb_core::Error` and `nusadb_core::Result` directly. Errors that cross a crate
boundary go through `nusadb_core::Error`: `nusadb-sql`'s `Error` has a `Core` variant with
`#[from]`, so `?` carries a storage error up into the SQL layer without a hand-written conversion.

Return `Result` and use `?`. `unwrap()` and `unimplemented!()` are denied outside tests;
`expect()`, `panic!()`, `todo!()` and slice indexing are warnings, which CI turns into errors.
When an `expect` is genuinely an invariant (a value just checked on the line above), the lint can
be allowed on that one expression with a reason, but first ask whether the type could make the
invariant impossible to break instead.

A few habits the code already follows:

- A poisoned lock becomes an error, not a panic. `nusadb-btree/src/store.rs` maps it to
  `Error::Io` with a message naming the store, because production code must not panic on another
  thread's failure.
- The error a user sees carries a SQLSTATE and a message a person can act on. When a statement
  hits a limit, the message names the limit and the flag that raises it (see the `53200` row of
  the [error codes](../sql-reference.md#error-codes)).
- A failure that is the user's to fix (a type that cannot be represented, a missing privilege)
  must never surface as `XX000`. `XX000` means a fault in the server.
- Decoders of anything read from a file or a socket must return an error on malformed input, not
  panic, and must check a length prefix against what is there before trusting it.

## When to stop instead of returning an error

Some failures leave the process unable to tell the truth, and returning an error would be a lie.
The engine handles these by stopping, and new code in the same situations must do the same.

If the fsync of a commit marker fails after the marker reached the file, the transaction may
still be on disk and come back as committed after a restart. Telling the client "commit failed"
would be false, and retrying the fsync is unsound because a second fsync can report success after
the data was lost. The engine calls `std::process::abort()`. It does not `panic!`: a panic inside
the server's `spawn_blocking` task is caught by the runtime and the server would keep serving.
`nusadb-btree/tests/test_commit_fsync_failstop.rs` pins this.

If reading or writing a page fails part way through a change (a row, an index entry, a rollback,
purge), memory may no longer match the log. The engine stops that database: every later statement
on it fails, and no checkpoint can make the inconsistent memory durable. A restart rebuilds it from
the log and the last image (`tests/test_fail_stop.rs`).

The test for which kind of failure you have: if the operation can be cleanly undone and the
durable state is known, return an error; if the durable state is unknown or memory may disagree
with it, stop.

## Integers and sizes

The release profile keeps `overflow-checks = true`, so an arithmetic overflow traps in production
too. Intentional wrapping uses `wrapping_*`; arithmetic that may legitimately overflow uses
`checked_*` and turns `None` into an error.

Never narrow a length with `as` when it is written to disk or to the wire. A `len() as u16` that
truncates produces a frame or record that decodes as something else. Use `u16::try_from(len)` and
return an error, as `nusadb-wire/src/messages.rs` does with `WireError::FieldTooLarge`. The
workspace allows `clippy::cast_possible_truncation`, so the compiler will not catch this for you;
reviewers look for it.

Ids are newtypes (`PageId`, `Lsn`, `TxnId`, `TableId`, `IndexId`, `SchemaId`, `SequenceId`), all
over `u64`. Keep them typed as far as you can and convert at the edge.

## Ownership of row data

The treaty takes tuples as `&[u8]` and returns them from scans as `SharedTuple`, an
`Arc<[u8]>`. A scan hands out a reference-counted share of bytes the engine owns once. Do not turn
that back into an owned `Vec<u8>` per row in a hot path, and never mutate shared bytes. When a
stage needs to build rows, reuse its buffers across a batch rather than allocating per row.

Key material is held in `zeroize` types so it is wiped on drop. Keep keys out of `Debug` output and
logs.

## Threads, locks and atomics

The engine is synchronous and multi-threaded. Its state is split so that unrelated work does not
serialize: per-table writer latches, latch-free B-link readers, a page store whose directory is
read-locked for lookups and whose pages each have their own lock, and short critical sections
around the transaction table and the lock table. `nusadb-btree/src/engine.rs` documents its
latching at the top of `BtreeEngine`; read it before adding a lock.

Rules that follow from that design:

- Take latches in the order the existing code takes them, and do not call out to another
  component (the log, the page store, the SQL layer) while holding a latch it might also need.
- Keep critical sections short and free of I/O where you can. Where I/O must happen under a latch
  (applying a change and appending its log record must stay adjacent, see
  [storage internals](storage-internals.md#the-log)), say so in a comment.
- In async code, never hold a `std` or `parking_lot` guard across an `.await`, and never block a
  reactor thread. Blocking work goes to `spawn_blocking`.
- Every `Ordering` on an atomic needs a reason. If you cannot say why `Relaxed` is enough, use
  `AcqRel`/`Acquire`/`Release`, and write the reason down.
- A data race that "cannot happen because of timing" will happen. Prove ordering with a latch, a
  channel or an atomic, and test it with a deterministic interleaving (see
  [testing](testing.md#concurrency)).

`std::sync` and `parking_lot` are both in use; follow the crate you are in. `parking_lot` locks do
not poison, so code that relies on poisoning to detect a failed writer must use `std::sync`.

## unsafe

The storage spine has no `unsafe` in its library code: `nusadb-core` forbids it outright, and the
`src/` trees of `nusadb-wal` and `nusadb-btree` contain none. Keep it that way. Outside two counting
allocators in a `nusadb-wal` benchmark and a `nusadb-sql` test, `unsafe` in this workspace exists
for a short list of reasons:

- SIMD kernels in `nusadb-sql/src/vectorized/simd.rs` and the vector distance functions in
  `nusadb-sql/src/vector.rs`, which call AVX2 intrinsics behind `#[target_feature]`;
- the counting global allocator wrapper in `nusadb-sql/src/memory.rs`;
- the per-thread execution context in `nusadb-sql/src/executor/eval.rs`, which keeps the running
  statement's engine as a raw pointer so a function body, or a built-in that needs the engine, can
  run against it;
- the C ABI in `nusadb-capi`;
- a few platform calls in `nusadb-server`.

Any new `unsafe` needs the following. Not all of the existing code has all of it (the private AVX2
kernels have no `# Safety` section, and the C ABI in `nusadb-capi` is necessarily
`pub unsafe extern "C"` with its contracts in prose), so follow this list rather than the nearest
example:

- a `// SAFETY:` comment on every `unsafe` block saying which invariant makes it sound, and an
  `# Safety` section on every `unsafe fn` saying what the caller must guarantee;
- a safe public function around it, so `unsafe` does not leak out of the module;
- for `#[target_feature]` code, a runtime feature check (`is_x86_feature_detected!`) before the
  call, and a scalar implementation used everywhere else;
- a test that compares the fast path with the scalar path bit for bit, over random input plus the
  edges (`MIN`, `MAX`, NaN where it applies, lengths that are not a multiple of the vector width).

`unsafe_op_in_unsafe_fn` is denied, so each unsafe operation inside an `unsafe fn` needs its own
`unsafe` block and its own `SAFETY` comment. Setting `NUSADB_DISABLE_SIMD` (any value) forces the
scalar paths at run time, so the whole suite can also be run on the scalar path on an AVX2 machine;
the kernels' own tests compare each AVX2 kernel with its scalar version directly.

## Types that prevent mistakes

Prefer an enum to a boolean flag when the meaning is not obvious at the call site
(`RowLockMode`, `ScanDirection`, `IsolationLevel` are examples in the treaty). Mark functions whose
result must not be ignored with `#[must_use]`. Where a value has been validated, give it a type
that says so rather than re-checking it at every use.
