# Transactions & Concurrency

NusaDB uses MVCC with optimistic concurrency control (OCC): readers never block writers and writers
never block readers. The trade-off is that under write contention the engine aborts one of the
conflicting transactions instead of blocking it, so your application must be prepared to retry.

## What your application will see

| Situation | NusaDB behaviour | SQLSTATE |
| --- | --- | --- |
| Two transactions write the same row/key | Second writer aborts immediately (no wait) | `40001` |
| Deadlock between transactions | Both abort (no hang) | `40P01` |
| SERIALIZABLE rw-antidependency cycle | One transaction aborts at COMMIT | `40001` |

Neither `40001` (`serialization_failure`) nor `40P01` (`deadlock_detected`) is an application bug.
Both are the engine asking you to run the transaction again, so retry on the class — any code
starting `40` — rather than on one value. The engine's own retry helper treats both as retryable.
Integrity is preserved either way: exactly one writer wins, and there are no lost updates.

## The retry loop (required discipline)

Wrap every write transaction in a bounded retry loop that re-runs the whole transaction on a
class-`40` error.
Never retry a single statement in isolation, because the aborted transaction's earlier reads may be
stale.

Python:

```python
import time, random

def with_retry(conn, work, attempts=5):
    for attempt in range(attempts):
        try:
            cur = conn.cursor()
            cur.execute("BEGIN")
            result = work(cur)
            cur.execute("COMMIT")
            return result
        except Exception as e:
            cur.execute("ROLLBACK")
            # Retry the whole class: `40001` and `40P01` are both "run it again".
            sqlstate = getattr(e, "sqlstate", None) or ""
            if not sqlstate.startswith("40") or attempt == attempts - 1:
                raise
            time.sleep(random.uniform(0, 0.05 * 2**attempt))  # jittered backoff
```

The same shape applies through any driver or ORM: catch class `40`, roll back, back off with
jitter, re-run. ORMs with a "retry on serialization failure" option (e.g. SQLAlchemy retrying
decorators) should enable it.

### Class `25` — the transaction is in the wrong state

Class `40` says *run it again*. Class `25` says *the transaction you are in cannot take this
statement*, which is a different instruction:

| Code | What happened | What to do |
| --- | --- | --- |
| `25P02` | a statement already failed (any error counts, one from `SET`, `RESET` or `SHOW` too, but not the `42601` of a query that holds no statement, unless over the extended protocol the server then skipped a message before `Sync` other than the `Describe`, `Execute` or `Close` of a statement or portal that holds nothing, for a `Describe` or `Execute` one that no `Close` sent before it in the same pipeline closed), so the transaction is aborted and every later statement is refused, `SET` and `SHOW` included | `ROLLBACK` (or roll back to a `SAVEPOINT` taken before the failure), then start again |
| `25P01` | `SAVEPOINT` / `RELEASE` / `ROLLBACK TO`, or `COMMIT AND CHAIN` / `ROLLBACK AND CHAIN`, outside a transaction block | open a transaction first; there is no savepoint scope without one |
| `25001` | `SET TRANSACTION ISOLATION LEVEL` or `SET TRANSACTION READ WRITE` after the transaction has already run a query, `SET TRANSACTION READ WRITE` inside a savepoint of a read-only transaction, or `COMMIT PREPARED` / `ROLLBACK PREPARED` inside a transaction block | issue it before the transaction's first statement, or outside the block |
| `25006` | a write in a read-only transaction (see [Read-only transactions](#read-only-transactions)) | run it in a read-write transaction |

Two things the server does **not** treat as errors, which a client should not code around:

- `ABORT` (with or without `WORK` or `TRANSACTION`) is `ROLLBACK` under another name.
- `COMMIT` and `ROLLBACK` outside a transaction block **succeed as no-ops** (their `AND CHAIN`
  forms are refused with `25P01`). A pool that ends a transaction defensively before returning a
  connection can do so unconditionally.
- A redundant `BEGIN` inside an open transaction is a **no-op**, not `25001`. Transactions do not
  nest; use `SAVEPOINT` for a nested scope.

`25P02` is the one worth handling explicitly. The loop above already does the right thing — its
handler rolls back before deciding whether to retry — but a handler that instead re-runs the
*statement* on a connection in this state will get `25P02` again for every attempt, because nothing
clears it but ending the transaction. Nothing in class `25` is retryable in place.

A statement that fails inside a transaction leaves nothing of itself behind. Whatever it wrote
before the failure — rows, index entries, trigger side effects, maintained view rows — is undone
as part of the refusal, so the transaction holds exactly the effects of its successful statements.
Over the wire the transaction is then aborted (`25P02`) as described above; an embedded session
keeps it open, and a `ROLLBACK TO SAVEPOINT` in either case lands on a state the failed statement
never touched.

## Isolation levels over the wire

The default is `READ COMMITTED`. All four standard levels are supported end-to-end, requested any
of these ways:

```sql
BEGIN ISOLATION LEVEL SERIALIZABLE;                                   -- this transaction
BEGIN; SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; ...           -- before its first query
SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE;  -- session default
SET default_transaction_isolation = 'serializable';                   -- session default (GUC)
```

`SET TRANSACTION ISOLATION LEVEL` after the transaction has already run a query is refused with
`25001`: it must be set before the transaction runs any query.

Higher isolation means more class-`40` aborts under contention, and the retry loop above is what
makes SERIALIZABLE practical.

### What SERIALIZABLE checks

`SERIALIZABLE` reads from the same snapshot as `REPEATABLE READ` and adds a check at `COMMIT`: the
transaction fails with `40001` when a transaction that committed (or prepared) after its snapshot
was taken wrote something it read. When two transactions each read what the other then writes, the
first to commit succeeds and the second fails. What counts as read depends on how the rows were
found.

A full scan of a table reads the whole table. Any row another transaction inserted, changed or
deleted in it is a conflict, whether or not the row matched the `WHERE`. A `TRUNCATE` or
`DROP TABLE` of a table read in full or through an index counts as deleting every row in it.

A read through an index reads the range of keys it covered, also when it found nothing there. That
holds for a lookup by key or primary key, a range, an `ORDER BY ... LIMIT` served from the index,
an `IN` list or `= ANY`, the inner side of a join that looks its keys up in an index, and a
correlated subquery that does. A row inserted with a key in the range is a conflict, as is an
update that moves a key into or out of the range and a change to or deletion of a row the read
returned.

A `LIMIT` narrows the range only when it is pushed into the index read, which `EXPLAIN` shows as an
`IndexScan` under the `Limit` with no `Sort` between them, as for `ORDER BY id LIMIT 3` on the
primary key. That read stops at the last row it returns and covers the keys up to that one, so a
key added past that point is not a conflict. When a `Sort (...) top-N` sits between them, as for
`WHERE k = 7 ORDER BY id LIMIT 3` over an index on `k`, the index read covers every key its range
holds, whatever the `LIMIT` keeps. Keys outside every range read never conflict: two transactions
that look up different keys of one index and then insert different keys both commit.

The check runs at `COMMIT` while other commits wait, and it is skipped for a table no transaction
has written since the snapshot. Where some other transaction commits writes to a table, every
`SERIALIZABLE` transaction that read that table through an index walks each of its ranges again at
`COMMIT` and looks up the rows the ranges hold, so commits of such transactions take longer the
more keys they read, and commit throughput under concurrent writers is lower than under
`REPEATABLE READ`.

So that this record stays small, a transaction that reads more than 4096 different ranges of one
table through its indexes, or ranges whose keys come to more than 1 MiB, has the table recorded as
read in full from then on, which turns any concurrent write to that table into a conflict.

`UNIQUE`, primary key and foreign key checks are not reads in this sense. They look at the latest
committed rows and hold a lock on the key until the transaction ends, so a concurrent change to
the same key fails with `40001` right away instead. `PREPARE TRANSACTION` runs the check; a
prepared transaction has passed it, so nothing committed afterwards can refuse its
`COMMIT PREPARED`, before or after a restart. `READ COMMITTED` and `REPEATABLE READ` record no
reads and never fail at `COMMIT` for what they read.

## Read-only transactions

A transaction is read-only when it is begun that way, when `SET TRANSACTION READ ONLY` makes it
so, or when the session's default says so:

```sql
BEGIN READ ONLY;                                       -- also START TRANSACTION READ ONLY
BEGIN ISOLATION LEVEL SERIALIZABLE, READ ONLY;
BEGIN; SET TRANSACTION READ ONLY; ...                  -- at any point of the transaction
SET transaction_read_only = on;                        -- the same, as a parameter
SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY;  -- session default
SET default_transaction_read_only = on;                -- session default (parameter)
SHOW transaction_read_only;                            -- on | off
```

A read-only transaction refuses with `25006` every statement that would write: `INSERT`,
`UPDATE`, `DELETE`, `MERGE` and `COPY FROM`, unless the table is a temporary one;
`SELECT ... FOR UPDATE` / `FOR SHARE` of a table that is not temporary; `nextval()` and
`setval()`; and every statement that defines or changes an object, a privilege or a role
(`CREATE`, `ALTER`, `DROP`, `COMMENT`, `GRANT`, `REVOKE`, `TRUNCATE`,
`REFRESH MATERIALIZED VIEW`, `CREATE DATABASE`), a temporary table's included. A write made by a
function, a procedure, a trigger or a `DO` block is refused the same way, and so is a
data-modifying `WITH`. Reads, `EXPLAIN`, `LOCK TABLE`, `ANALYZE`, `VACUUM`, `REINDEX`,
`CHECKPOINT`, `SET`, `SHOW`, cursors, `PREPARE` / `EXECUTE` of a statement that reads,
`LISTEN` / `NOTIFY`, `PREPARE TRANSACTION`, and `CALL` / `DO` of a body that only reads are allowed.
The check is made when a statement runs, so a statement prepared or planned while the transaction
(or the session) was writable is refused once it runs read-only.

`SET TRANSACTION READ WRITE` turns a read-only transaction writable again only before its first
query; after it, and inside a savepoint taken while the transaction was read-only, it is refused
with `25001`. The access mode set inside a savepoint ends with it: `ROLLBACK TO` or `RELEASE` of the
savepoint brings back the mode the savepoint was taken in. Outside a transaction block,
`SET transaction_read_only` has no transaction to set and does nothing; it cannot be `RESET`
(`0A000`). `DEFERRABLE` is not accepted (`42601`): the engine has no wait for a snapshot that is
safe from serialization failures, so a `SERIALIZABLE READ ONLY` transaction starts at once and can
still be refused with `40001`.

## Savepoints

A savepoint marks a point a transaction can roll back to without abandoning the whole transaction.
Transactions do not nest; a savepoint is the nested scope.

```sql
BEGIN;
INSERT INTO audit (event) VALUES ('import started');
SAVEPOINT before_rows;
INSERT INTO rows_in (payload) VALUES ('...');
ROLLBACK TO SAVEPOINT before_rows;   -- the audit row survives
RELEASE SAVEPOINT before_rows;       -- optional: forget the savepoint, keep the work
COMMIT;
```

`ROLLBACK TO SAVEPOINT` is also the way out of an aborted transaction (`25P02`) when the work before
the savepoint is worth keeping.

A savepoint may reuse the name of one still open. `ROLLBACK TO` and `RELEASE` then act on the newest
of that name, and once it is released the older one is reachable again.

The locks taken since the savepoint go with the work it undoes: rows locked with `FOR UPDATE`, keys
written, tables locked and names of objects created after the savepoint are free for other sessions
again. A lock the transaction already held when it took the savepoint stays until the transaction
ends, in the strongest mode it was taken in.

## Deferred constraint checks

A `DEFERRABLE` key, foreign key or exclusion constraint in deferred mode is checked when the
transaction commits instead of by each statement (declaring them and `SET CONSTRAINTS`:
[SQL reference](sql-reference.md#deferrable-constraints)). For an application that means:

- `COMMIT` (or `END`, or the end of an auto-committed statement) can fail with a constraint code:
  `23505`, `23503` or `23P01`. The transaction is then rolled back, exactly as for any failed
  `COMMIT`; nothing of it is kept. `PREPARE TRANSACTION` runs the same checks first, so a prepared
  transaction never fails one later, also not across a restart.
- `SET CONSTRAINTS ... IMMEDIATE` checks what is pending at that point. A violation there fails the
  transaction block like any failed statement: `ROLLBACK TO SAVEPOINT` to a savepoint taken before
  the offending writes recovers it.

```sql
BEGIN;
SAVEPOINT before_load;
INSERT INTO slot VALUES (1, 'clash');      -- deferred: accepted for now
SET CONSTRAINTS slot_n IMMEDIATE;          -- 23505: the block is failed
ROLLBACK TO SAVEPOINT before_load;         -- the insert, its pending check and the mode are undone
COMMIT;
```

- `ROLLBACK TO SAVEPOINT` drops the checks deferred after the savepoint, and restores the
  `SET CONSTRAINTS` mode it had.
- Deferring a check does not defer its locks. A deferred write takes the same key locks an
  immediate one does, when it writes, and holds them until the transaction ends, so the commit-time
  check cannot race another writer: a concurrent writer of the same key fails at once with
  `40001`, and one that committed earlier is seen by the check. A transaction holding a deferred
  child row also holds its parent key, so another transaction deleting that parent, or inserting
  it, fails with `40001` until the first one ends. As always, `40001` means retry (see the retry
  loop above); it can be the answer to `COMMIT` too.

## Row and table locks

Locks never wait, so `SELECT ... FOR UPDATE` on a row another transaction has locked fails at once
with `40001`. With `NOWAIT` it fails as fast but with `55P03` (lock not available), which is not a
serialization failure: a retry loop that retries on `40001` does not retry it, so handle it where
the application wants to give up on a busy row. `SKIP LOCKED` steps over such rows instead,
which is the usual shape for a job queue: each worker claims a different row and none of them
conflict.

`SET lock_timeout` is accepted and shown, and changes nothing: there is no lock wait for it to bound.
`SET idle_in_transaction_session_timeout` ends a session that waits inside a transaction block
longer than it (`25P03`), and the block is rolled back.

```sql
BEGIN;
SELECT * FROM jobs WHERE state = 'queued' ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED;
UPDATE jobs SET state = 'running' WHERE id = 42;
COMMIT;
```

`LOCK TABLE name IN ACCESS SHARE MODE` and `IN ACCESS EXCLUSIVE MODE` are available inside a
transaction; the other modes are refused.

A foreign key locks the parent key, not the parent row. A transaction that inserts or updates a
child row holds its parent's key shared until it ends, so a concurrent `DELETE` of that parent, or
an `UPDATE` that changes its referenced key, fails with `40001`. An `UPDATE` of the parent that
leaves its `PRIMARY KEY` and `UNIQUE` columns at the values they had commits beside the child
insert, also when the parent table has a `BEFORE UPDATE` trigger; a key the trigger changes counts
as changed.

`INSERT ... ON CONFLICT` never fails with a duplicate key (`23505`) on its own conflict target
because another session inserted the same new key at the same moment, whether the target is a key
constraint or a unique index (over columns, over an expression, or partial). Until that session commits,
the statement fails with `40001`, as for any other key another transaction is writing. Once it has
committed, a `DO NOTHING` under `READ COMMITTED` skips the row; a `DO UPDATE`, and any `ON
CONFLICT` in a `REPEATABLE READ` or `SERIALIZABLE` transaction whose snapshot does not show the
new row, fails with `40001`, and the retry then finds the row and takes the conflict action. With
`DO UPDATE`, a duplicate on a key other than the conflict target is still reported with `23505`.

## Schema changes inside a transaction

DDL is transactional, and until it commits only its own transaction sees it. Every other session
keeps resolving tables, columns and indexes as they were last committed, whatever its isolation
level:

- a table another transaction created is not there yet (`42P01`), and creating one with the same
  name fails with `40001` until that transaction ends;
- a schema another transaction is creating or dropping cannot be created in: a table, view,
  sequence or index created there fails with `40001` until that transaction ends, and `DROP SCHEMA`
  fails with `40001` while another transaction is creating something in the schema;
- a table another transaction altered keeps its committed columns, so `SELECT *` returns the
  committed shape and an `INSERT` without a column list counts the committed columns;
- a table another transaction renamed answers to its committed name only;
- a table another transaction dropped still exists, and reading or writing it fails with `40001`
  until the drop commits or rolls back;
- an index another transaction created is not used by the planner;
- constraints another transaction added or dropped (a `CHECK`, `UNIQUE`, primary key or foreign
  key) keep their committed state: `information_schema` lists the committed ones, and a foreign key
  still being added is not enforced against writes elsewhere.

`INSERT`, `UPDATE`, `DELETE`, `MERGE` and `COPY ... FROM` take the target table's shared lock before
they evaluate anything, so a write to a table another transaction is altering (a column, a
constraint, an index, a rename or a drop) fails at once with `40001`, even when no row matches,
rather than checking defaults or constraints against a definition that is not settled. The shared
lock is then held until the writing transaction ends, so DDL on that table from another session
fails with `40001` meanwhile (see [Two-phase commit](#two-phase-commit) for what the exclusive lock
covers). Dropping a foreign key also takes its referenced table exclusively.

Once the DDL commits, the next statement of every session sees it. Table definitions are not part
of a snapshot, so a transaction that began earlier still resolves the new definition. When the
change rewrote the table's rows (adding, dropping or retyping a column) or built an index on it, a
read of that table under a snapshot that does not see the change fails with `40001` instead of
returning rows of the wrong shape or an incomplete index result:

- a `REPEATABLE READ` or `SERIALIZABLE` transaction whose snapshot is older than such a change gets
  `40001` the next time it reads the table, and should be retried;
- a `READ COMMITTED` statement that resolved the table just before such a change committed and
  read it just after is retried automatically outside a transaction block, and reports `40001`
  inside one.

A rename, `SET NOT NULL`, `DROP NOT NULL` or a constraint change does not rewrite rows and does not
cause this.

## Cursors

A cursor reads a large result in pieces without holding it all on the client. Its rows are captured
when the cursor is declared. A cursor declared without `WITH HOLD` belongs to its transaction: it
can only be declared inside `BEGIN ... COMMIT` (`25P01` otherwise) and closes when the transaction
commits or rolls back. A `WITH HOLD` cursor stays open after its transaction commits, until `CLOSE`
or the end of the session, and is closed if that transaction rolls back. `ROLLBACK TO SAVEPOINT`
closes every cursor declared since the savepoint, held or not, along with the row locks a
`FOR UPDATE` cursor took; a cursor declared before the savepoint stays open where the last `FETCH`
left it, and its rows stay locked, since they were locked when it was declared. See
[the SQL reference](sql-reference.md#cursors) for `FETCH` and `MOVE`.

```sql
BEGIN;
DECLARE c CURSOR FOR SELECT id, email FROM customers ORDER BY id;
FETCH 100 FROM c;
FETCH NEXT FROM c;
CLOSE c;
COMMIT;
```

## Two-phase commit

`PREPARE TRANSACTION` is the first phase of a two-phase commit, for an external coordinator (an
XA transaction manager, a saga runner) that must make a transaction durable before it decides its
outcome. It ends the transaction on the connection without ending the transaction itself: the
writes are durable but invisible to everyone, the rows it changed or locked stay locked, and it
waits under its global identifier for the second phase, which any connection may run.

```sql
BEGIN;
UPDATE accounts SET balance = balance - 100 WHERE id = 7;
PREPARE TRANSACTION 'transfer-42';   -- the connection is idle again

-- later, from this or any other connection, after the coordinator decided
COMMIT PREPARED 'transfer-42';       -- or ROLLBACK PREPARED 'transfer-42'
```

A prepared transaction survives a crash and a restart: after recovery it is still prepared, its
writes still invisible and its locks held again, until it is finished. Checkpoints go on while it
waits, and the log is truncated as usual; the checkpoint image carries the transaction. A standby
applies it from the primary's log and shows it prepared; it is finished on the primary (or on the
standby once promoted).

`SELECT * FROM nusadb_prepared_xacts` lists the database's prepared transactions: `transaction`,
`gid`, `prepared` (when it was prepared), `owner` (the role that prepared it) and `database`. A
superuser sees every row, any other role its own.

| Situation | SQLSTATE |
| --- | --- |
| `PREPARE TRANSACTION` with no transaction open (an error, not a warning, so a coordinator never believes it prepared a branch that does not exist) | `25P01` |
| `PREPARE TRANSACTION` in a failed transaction: it is rolled back and the tag is `ROLLBACK` | none |
| a deferred constraint is violated: it is rolled back (see [Deferred constraint checks](#deferred-constraint-checks)) | `23505` / `23503` / `23P01` |
| an identifier longer than 200 bytes | `22023` |
| an identifier already in use | `42710` |
| the transaction changed the schema, a sequence or statistics, wrote a temporary table, ran `LISTEN` / `UNLISTEN` / `NOTIFY`, or declared a cursor `WITH HOLD` | `0A000` |
| `--max-prepared-transactions` reached | `53400` |
| prepared transactions disabled (`--max-prepared-transactions 0`) | `55000` |
| `COMMIT PREPARED` / `ROLLBACK PREPARED` of an unknown identifier | `42704` |
| `COMMIT PREPARED` / `ROLLBACK PREPARED` inside a transaction block (the block is then failed) | `25001` |
| finishing another role's prepared transaction without being a superuser | `42501` |
| `DROP TABLE`, `TRUNCATE`, `ALTER TABLE` (adding a `CHECK`, `UNIQUE`, primary key or foreign key, or attaching or detaching a partition included), `CREATE INDEX`, `DROP INDEX`, `LOCK TABLE ... ACCESS EXCLUSIVE` or `DROP SCHEMA ... CASCADE` on a table a prepared transaction wrote; a foreign key added over existing rows also when it wrote the referenced table | `55006` |
| `DROP DATABASE` of a database with a prepared transaction waiting in it | `55006` |

A refused `PREPARE TRANSACTION` rolls the transaction back, whatever the reason. While a prepared
transaction waits, the tables it wrote cannot be dropped, truncated, altered or (re)indexed, and its
database cannot be dropped: such a statement fails at once with `55006` (object in use) rather than
waiting, and succeeds after `COMMIT PREPARED` or `ROLLBACK PREPARED`. The same DDL next to an
ordinary transaction that has written the table but not ended fails with the usual no-wait `40001`,
because a statement that drops, reshapes, re-indexes or validates a table takes it exclusively. Once
it holds the table, such a statement reads the latest committed rows (plus its own transaction's),
not the snapshot its transaction or statement began with, whatever the isolation level: a writer
that committed just before the lock was taken is therefore included when a constraint is validated
(`ADD CHECK`, `SET NOT NULL`, `ADD UNIQUE`, `ADD FOREIGN KEY`, `ATTACH PARTITION`), when rows are
rewritten (`ADD COLUMN ... DEFAULT`, a type change), and when an index is built. A
DDL statement run outside a transaction block is retried like any other autocommit conflict
(`max_autocommit_retries` attempts, 50 by default, with a growing back-off capped at 5 ms, so
about a quarter of a second in all) and goes through if the writer ends meanwhile; past that, or
inside a transaction block, the `40001` is reported for you to retry. The statements of an
extended-query pipeline between two `Sync` messages run as one implicit transaction, and the server
retries that whole group on a conflict only while the client has received none of its replies,
every statement in it is a query or a row change, and its failed attempt did nothing a rollback
does not undo, such as taking an advisory lock; a cancel request or `statement_timeout` ends the
retries with `57014`. The exact rule is in the SQL reference, under
"Serialization conflicts and the auto-commit retry". Otherwise the client gets the `40001`, nothing
of the group was applied, and the client retries the group. A prepared
transaction is not a long transaction to leave lying around: it keeps its locks and holds back the
reclamation of old row versions until it is finished, so a coordinator should finish what it
prepared, and an operator can list the leftovers in `nusadb_prepared_xacts` and roll them back.

## Timeouts and cancellation

- `SET statement_timeout = '30s'` bounds any single statement on this session; the server flag
  `--statement-timeout` sets a default for every session. A cancelled statement reports `57014`.
- `SELECT nusadb_terminate_session(pid)` ends another session: its client gets `57P01` and the
  connection closes, and a transaction it held open rolls back, releasing its locks. The privilege
  rule is that of `nusadb_cancel_session(pid)`, which stops a statement and keeps the session.
- A connection cap (`--max-connections`) queues excess connections by default;
  `--reject-excess-connections` refuses them immediately with `53300` so a pool can back off.
- `CHECKPOINT` refuses while any transaction is open, including one on the connection issuing it;
  run it from a connection in autocommit.
