# Debugging

How to go from a symptom to the cause, and what a fix needs before it is done. The method is the
same everywhere: make the failure small and repeatable, find the layer it starts in, find the
invariant that broke, then fix the cause and pin it with a test.

## Make it repeatable

Start from the smallest script that shows the problem. Most SQL bugs reduce to a handful of
statements; write them as an `.slt` file (see [testing](testing.md#the-slt-corpus)) and run just that
file. If the bug needs two sessions, write a Rust test that steps two `TxnId`s by hand rather than
two threads and a sleep. If it needs a crash, use a durable engine in a temporary directory and drop
it without a checkpoint.

To poke at a running server:

```bash
cargo run -p nusadb-server -- --listen 127.0.0.1:5678 --data-dir ./data
cargo run -p nusadb-cli -- --host 127.0.0.1:5678
```

Logging goes through `tracing` and honours `RUST_LOG` (for example `RUST_LOG=debug`, or
`RUST_LOG=nusadb_btree=debug,info` to narrow it). Set `RUST_BACKTRACE=1` for panics; CI does.

When a change introduced the bug, `git bisect run` with the reduced test finds the commit faster
than reading history.

## Find the layer

Ask the questions that split the stack in half.

Does it reproduce in process? The `.slt` runner executes SQL without the wire. If the in-process
run is right and a client is wrong, the cause is in `nusadb-wire` (encoding, the extended protocol,
the streaming path) or in the client. The over-the-wire corpus runner exists for exactly this
comparison.

Does it reproduce with the simple protocol and the extended protocol, with and without a cursor?
Several paths build and run a statement: simple query, `Parse`/`Bind`/`Execute`, prepared
statements via `PREPARE`/`EXECUTE`, cursors, routines and triggers. A bug in one path is often
present in another; check them all once you know the cause.

Is the plan what you expect? `EXPLAIN` shows the plan and `EXPLAIN ANALYZE` runs it and reports
actual rows per node (see [reading a plan](../sql-reference.md#reading-a-plan-explain)). A wrong
result that appears only with an index, only after `ANALYZE`, or only on a large table usually
lives in the planner or in one physical operator.

Does a fast path disagree with the plain one? A single-table `SELECT` whose estimated scan reaches
50,000 rows can run on the vectorized batch path, and an aggregate over a scan of 100,000 or more,
grouped or not, may run on several threads (on the server only once the table has `ANALYZE`
statistics); so a bug that appears only on large tables often lives there (see
[performance](performance.md#where-time-usually-goes)). Set `NUSADB_DISABLE_SIMD=1` to force the
scalar kernels. Lower `work_mem` (a session setting) to make the operators that can spill do so;
raise it to keep them in memory. A result that changes between the two points at that operator.

Does it survive a restart? If the answer is right before a restart and wrong after, the problem
is in the log records, replay, or the checkpoint image, not in the executor.

## Symptoms and where to look

Wrong rows from a transaction. Check visibility first. `READ COMMITTED` takes a fresh read view for
every statement; `REPEATABLE READ` and `SERIALIZABLE` pin the view taken at `BEGIN`. Privileges,
role membership and ownership are read as last committed whatever the isolation level. Rolled-back
writes leave no versions behind, so a row from an aborted transaction appearing at all is an undo
bug, not a visibility bug. See [storage internals](storage-internals.md#mvcc).

More `40001` errors than expected. Locks never wait: any write over a row whose newest version is
from a transaction that is still active fails at once, at every isolation level. So does a write
over a row committed after the transaction began under `REPEATABLE READ` and `SERIALIZABLE`, or
after the statement began under `READ COMMITTED`. A single auto-commit statement, and a pipeline
group sent outside a transaction block whose statements are all queries or row changes, is retried
by the server (`max_autocommit_retries`, default 50), but not when the attempt took or released an
advisory lock, called `setval` or `nusadb_cancel_session`, or raised `40001` or `40P01` from a
routine, nor once a streaming `SELECT` has sent rows. A pipeline group is also retried only while
none of its replies has been sent and its messages stay within 8 MiB (see `nusadb-sql/src/retry.rs`
and `PipelineGroup` in
`nusadb-wire/src/server.rs`). An explicit transaction block is not retried. If a workload conflicts
more than it should, look for a hot row (a counter, a sequence-like table) and for `SERIALIZABLE`
transactions whose read sets include full scans, which conflict with any insert into the table.
See [transactions](../transactions.md).

A panic. A panic while the server runs a statement is caught with its blocking task, so the
server keeps running while that statement or connection fails. That is a safety net, not
acceptable behaviour; every panic is a bug. Get the backtrace, find which invariant the code assumed, and decide whether the
input was invalid (return an error) or the state was corrupt (find out how it got that way).

The process aborted. The engine aborts deliberately when the fsync of a commit, a `PREPARE
TRANSACTION` or the end of a prepared transaction fails after its record was written, and when an
internal lock is found poisoned after such a durable step or while tearing down an abort. The server
log or stderr has a `FATAL` line saying which. Restart and recovery will replay the committed data;
the root cause is usually the disk.

`XX000` with "the database stopped after a storage error interrupted a change". A page read or write
failed in the middle of a change, so the engine stopped that database rather than risk a
checkpoint of inconsistent memory. The message carries the underlying error. Fix the disk or
restore the damaged files, then restart. In a test, this is what `test_fail_stop.rs` expects.

The engine refuses to open. Read the message; each refusal names its reason. The common ones are
a data format newer than the binary reads (the `btree.wal.format` file), a damaged record in the
middle of the log (only a torn tail is truncated; a hole elsewhere is refused and the file left
untouched), a checkpoint image that names a segment that is missing, an encrypted database opened
without its key or with the wrong one, and another process holding the database lock.

`53200`, `53100`, `53400`. A memory limit, the disk, or a configured limit was reached. The message
says which; for a configured limit it names the flag or setting that raises it. Before raising it,
check whether the operator should have spilled; the list of what spills and what refuses is in
[deployment](../deployment.md#one-query-one-transaction-one-load).

A statement hangs. Check `nusadb_sessions` for the session's state. A checkpoint that needs a
moment with no transaction active can make new transactions wait up to `--checkpoint-max-pause`
seconds; an idle session inside `BEGIN` defeats the pause. `SELECT nusadb_cancel_session(pid)`
stops a running statement. Row, key and table locks never wait, so a real hang inside the engine
is most likely a latch bug: get a thread dump of the stuck process and look for two threads each
holding what the other wants.

## Fixing it

Write the failing test first, at the lowest layer that shows the bug, and confirm it fails for the
reason you think. Then fix the cause, not the symptom: if a value is wrong because a view was taken
at the wrong moment, move the view, do not filter the result.

Then look for the same mistake elsewhere. Bugs in this code base tend to come in families: the
same shortcut taken in the simple and the extended protocol, in `UPDATE` and `DELETE`, in the row
path and the vectorized path, in the in-memory and the spilling version of an operator. The fix is
not done until the siblings are checked.

Never make a test pass by weakening it. If an assertion was wrong, say why in the commit message.
If the bug touches durability, run the recovery sweep (`cargo dst-invariants`) before asking for
review.
