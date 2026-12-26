# Storage internals

How the B-tree engine in `nusadb-btree` stores rows, versions them, logs them, checkpoints them
and locks them. It is the only storage engine. Operator-facing detail (flags, memory limits,
backups, point-in-time recovery, standbys) is in [deployment](../deployment.md); the
encryption-at-rest design is in the decision record in [`ARCHITECTURE.md`](../../ARCHITECTURE.md).
The crate's module comments go deeper than this page; start with `src/lib.rs`, `src/engine.rs`,
`src/mvcc.rs`, `src/wal.rs` and `src/store.rs`.

## Two ways to open an engine

`BtreeEngine::new()` builds an in-memory engine over `MemPageStore`. It is what the `.slt` runner
and most unit tests use. `BtreeEngine::open(path)` opens a durable engine over a data directory: a
log, a checkpoint image and its page segments, served through the `PagedStore` page cache. The
server opens one durable engine per database under `<data-dir>/base/<db>/`, and keeps the cluster's
catalog of databases in `<data-dir>/global/`.

## Tables are clustered B-link trees

A table is a B+tree keyed by an internal row id that the engine hands out in increasing order.
Rows live in the leaves; there is no separate heap. A `Tid` is the row id, so it stays valid across
splits (table leaves are never merged), and appending at the rightmost leaf is the common insert
path. Each node is one
8 KiB page (`nusadb_core::PAGE_SIZE`); the node codec is in `src/node.rs`.

Concurrency follows the B-link design of Lehman and Yao. Every node carries a right link and a high
key. A split installs the new right sibling before it rewrites the node being split and before the
parent's separator is published, and a reader that finds its key at or beyond a node's high key
follows the right link. That is what lets readers descend without latches while a writer splits.
Writers to one table are serialized by a per-table latch.

A row too large for a leaf goes to a chain of overflow pages.

## MVCC

The newest version of a row lives in its leaf entry behind a fixed header: `xmin` (the creating
transaction), `xmax` (the deleting transaction, or none) and a pointer to the previous version.
`UPDATE` moves the old header and tuple into an undo arena and installs the new version in the
leaf; `DELETE` stamps `xmax` in place. A reader that cannot see the leaf version walks the chain
from newest to oldest and takes the first version its read view can see.

Read views are taken per statement under `READ COMMITTED` and pinned at `BEGIN` under
`REPEATABLE READ` and `SERIALIZABLE`. `READ UNCOMMITTED` is accepted and behaves as
`READ COMMITTED`; nothing ever reads uncommitted data.

`ROLLBACK` and `ROLLBACK TO SAVEPOINT` restore the exact previous bytes of each leaf entry they
touched. An aborted transaction therefore leaves no version behind, and any version present in a
chain was written by a transaction that committed or is still running. That is why visibility
needs only the read view's active set and no commit log. If you change rollback, this property is
the one to protect.

Purge (`BtreeEngine::purge`) reclaims, incrementally, what no current or future view can reach:
undo versions below a settled newest version, rows whose delete has settled, the stale index
entries of those rows, and the pages of dropped tables. Settled means the transaction ended and
every active view already sees that. A long `REPEATABLE READ` transaction holds back exactly the
history it may still read. Purge writes no log records (it changes no logical content), and the
server schedules it per database.

## Indexes

Secondary indexes, the primary key's included, are page-resident B+trees in `src/keytree.rs`,
ordered by `(key bytes, row id)`. Each entry carries its visibility range, and each index keeps a
map from row to key. Leaves are linked both ways, so a range scan walks either direction. An
index lookup is two hops: find the row id in the index, then resolve that row against the caller's
read view in the table, which filters stale entries naturally. An entry too large for an index page
(a key of roughly 2 KB or more) is kept in memory instead and counted against the memory bound.
Vector (HNSW) indexes are not here; the SQL layer holds them in memory.

## The log

The log is `btree.wal` in the database directory. Framing, the per-record CRC32, lz4 compression and
torn-tail detection come from `nusadb-wal`; the engine's records are logical redo records
(`src/wal.rs`).

The ordering is unusual and it matters. Each change is applied to its page first and its log
record appended right after, under the same per-object latch, so the two stay adjacent and in
replay order. This is safe only because a page reaches durable storage through a checkpoint image
and nowhere else, and a checkpoint is taken while no transaction is active, so every change in it
is already logged. Dirty pages that spill under memory pressure go to a scratch file that recovery
never reads. Any new path that writes pages back outside a checkpoint must first make the ordering
log-before-apply, or it opens a real durability hole.

`COMMIT` appends a commit marker and fsyncs. That fsync is the durability point, shared between
concurrent committers by group commit. If it fails after the marker was written, the engine aborts
the process (see [Rust patterns](rust-patterns.md#when-to-stop-instead-of-returning-an-error)).
Each commit marker carries the wall-clock time so point-in-time recovery can stop at a moment.

Recovery loads the last checkpoint image, then reads the log in two passes: the first collects the
transactions whose commit marker is in the durable prefix, the second re-applies the operations of
those transactions only, in log order. Uncommitted work is never replayed, so it needs no undo. A
`ROLLBACK TO SAVEPOINT` inside a transaction that later commits is logged as compensating
operations, so replay arrives at the state after the rollback.

A damaged record at the end of the log is a torn write from a crash: recovery truncates the file
to the last good record. A damaged record with good records after it is not a crash, and
truncating there would silently drop committed transactions, so open refuses and leaves the file
alone. Keep that distinction in any change to the reader.

## Checkpoints and the page cache

A checkpoint folds the engine's state into a new image beside the log and truncates the log.
Log positions keep counting across the truncation, so records written later still sort after the
image. The image (`btree.wal.ckpt`) holds a header, the names of the page segments it reads from, a
directory saying where each live page sits (segment, slot and CRC, 20 bytes per page), and then the
logical records that replay on top of those pages: catalog, table roots, free list, the index
entries kept in memory, constraints, statistics, sequences, prepared transactions. The pages
themselves are in segment files in `btree.wal.pages/`. A segment is complete before an image names
it and is never rewritten; the image is replaced by an atomic rename.

Checkpoints are incremental: only pages changed since the previous image go into a new segment, and
the new image names older segments for the rest. When the segments an image names would hold more
than twice the live pages plus 1024, or after `request_full_rewrite` (what `VACUUM FULL` calls), the
checkpoint writes every live page into one fresh segment instead, which keeps dead space on disk
bounded. When there would be more than 32 segments, the live pages of the segments holding the
fewest go into the new segment until the image names 24 (`merge_smallest_segments`).

A checkpoint needs a moment with no transaction active. The engine takes one at open when the log is
past 8 MiB. The background policy lives in `src/checkpoint_policy.rs`: `checkpoint_tick` checkpoints
when the log passes its threshold, when changed pages fill half the page cache, or while a full
rewrite is due, and `CheckpointScheduler` pauses new transactions for at most the pause budget after
three busy ticks in a row, doubling the ticks it waits after each pause a transaction outlives.
`spawn_checkpoint_worker` runs it on a thread; the server runs one per database under
`--checkpoint-threshold-bytes`, `--checkpoint-interval` and `--checkpoint-max-pause`, and an
application embedding the engine calls the same function. A prepared transaction does not block a
checkpoint; it is carried in the image.

`PagedStore` (`src/store.rs`) is the page cache over the image. A page is loaded from its segment on
first use. A clean page (unchanged since the image) can be evicted by the clock rule; a dirty page
stays until the next checkpoint writes it, or spills to `btree.wal.spill` when memory is short.
The spill file is scratch space: never durable, never read by recovery, emptied at open. The cache
never refuses a page in the middle of a tree operation, because a split that stops half way would
corrupt the tree; instead the engine refuses the next write at an operation boundary once the
memory that cannot be evicted reaches `--max-resident-bytes`. Table scans read a batch at a time, so
a scan of a table larger than memory stays within the cache.

## Data format

Each database directory records its format in `btree.wal.format`. An unencrypted directory is format
2 and an encrypted one format 3. The first time an index takes a name that an index of another
schema already holds, the directory is raised to format 4 (5 when encrypted), before the index is
made, and stays there; a release that reads only format 2 or 3 refuses it. A directory that holds a
durable table with a `json` column is raised to format 6 (7 when encrypted), before such a table is
created or given such a column and at the first open of a directory an earlier release wrote with
one, because a `json` value may then be kept as its input text in a row slot an earlier release
would misread; formats 6 and 7 also cover what 4 and 5 allow. A directory that holds the table
`nusadb_schema_type_names` is raised to format 8 (9 when encrypted), before that table is created
and at the first open of a directory that holds it. The SQL layer creates the table, empty, before
its catalogs first file a type, a domain or a materialized view outside `public`, which an earlier
release would read as a `public` object; formats 8 and 9 also cover what 6 and 7 allow. The sealed
checkpoint image is image version 4. An engine reads the format file before anything else and
refuses a directory written in a newer format untouched, so a newer record kind is never mistaken
for a torn tail. An older format is brought up to date by the release's upgrade steps before it
opens. Checkpoint archives record their format too.

If your change alters the log's record kinds, the image, the segments, or the page or row layouts
in a way an older release cannot read, it changes the format. That needs: a raised format version in
`src/format.rs`, an upgrade step for directories in the old format, a test that opens data written
by the previous release (kept as a fixture), a test that a newer format is refused, and a note in
the upgrade section of [deployment](../deployment.md#upgrades). With encryption on, any new file
that holds row values, names or keys must be sealed and bound to its place, as the decision record
describes.

## Locks and conflicts

The lock table holds row, key and table locks in separate namespaces, each shared or exclusive.
Nothing waits. A request that conflicts with a lock another transaction holds fails at once with
`SerializationConflict`, which the client sees as `40001`. Locks are held until the transaction
ends; `ROLLBACK TO SAVEPOINT` releases the ones first taken after that savepoint, together with the
work they guarded.

Writes follow first-updater-wins. Writing over a row whose newest version belongs to a
transaction that is still active, or that committed after this transaction's snapshot was taken,
fails with `40001` instead of blocking or overwriting. The snapshot is taken at `BEGIN` under
`REPEATABLE READ` and `SERIALIZABLE`, and at the start of each statement under `READ COMMITTED`.
Write admission uses the same snapshot as the reads, so a `v = v + 1` whose read predates a
concurrent commit aborts instead of losing the other update.

`REPEATABLE READ` is snapshot isolation and permits write skew by design. `SERIALIZABLE` adds a
commit-time check. It records the rows a full table scan read together with the table as a whole,
and for an index scan the key range the scan covered (`[lo, hi]`, or up to the key a capped scan
stopped at), empty or not. At commit it aborts with `40001` if a transaction that committed after
its snapshot did any of these: created, changed or deleted a row of a table it scanned in full;
created or dead-stamped an entry inside a range it read (a key added, or moved into or out of the
range); changed or deleted a row whose entry in such a range its snapshot sees. Every chain is
walked from the newest version down, so an in-flight write on top of a committed one does not hide
it. Past 4096 ranges (or 1 MiB of range keys) in one table the table is recorded as read in full
instead, and a range over an index dropped since is checked as the whole table. Unique, primary key
and foreign key probes read the latest committed state under key locks and are not recorded.
Per-table write versions let the check skip tables nobody wrote. A read table that is gone from the
catalog at commit was dropped after the read (`TRUNCATE` drops and recreates its table), and the
drop stamps no row and moves no write version, so it conflicts unless this transaction created the
table (and lost it again to a savepoint rollback or its own drop), dropped it itself, or the drop is
still in flight. Each transaction keeps the tables it created, which a savepoint rollback does not
shrink, and the tables it dropped with the position of each undo entry, which a savepoint rollback
trims, so telling these cases apart looks up one set per running transaction.

Because no lock waits, no wait cycle can form, and the engine never raises a deadlock error.
`nusadb_core::Error::Deadlock` and its SQLSTATE `40P01` exist so that clients retrying on class `40`
already handle one; nothing constructs it today. Locks that wait would be a large change to the
treaty, the lock table and the retry model, and it is not built.

The SQL layer retries a single auto-commit statement that fails with `40001` or `40P01`. The wire
server also retries a whole extended-protocol pipeline group, the statements between two `Sync`
messages that run as one implicit transaction, but only while none of the group's replies has been
sent, its messages stay within 8 MiB and every statement in it is a query or a row change. An
attempt that took or released an advisory lock, called `setval` or `nusadb_cancel_session`, or
raised `40001` or `40P01` from a routine is not run again; its conflict goes to the client. See
`nusadb-sql/src/retry.rs` and [transactions](../transactions.md). Inside an explicit transaction
block the application owns the retry.
