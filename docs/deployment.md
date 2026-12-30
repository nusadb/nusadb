# Deploying NusaDB

NusaDB ships as a single server binary (`nusadb-server`) plus an interactive client (`nusadb-cli`).
The server is configured entirely by command-line flags; there is no configuration file. The
durable state is the write-ahead log under `--data-dir`: back that path up and you have backed up
the database.

- [Server flags](#server-flags)
- [Authentication and users](#authentication-and-users)
- [Memory limits and capacity](#memory-limits-and-capacity)
- [Running the container image](#running-the-container-image)
- [Running on a Linux VM with systemd](#running-on-a-linux-vm-with-systemd)
- [TLS](#tls)
- [Encryption at rest](#encryption-at-rest)
- [Metrics](#metrics)
- [Checkpoints, backup and restore](#checkpoints-backup-and-restore)
- [Upgrades](#upgrades)

---

## Server flags

| Flag | Default | Purpose |
| --- | --- | --- |
| `--listen` | `0.0.0.0:5678` | TCP listen address for the wire protocol. |
| `--data-dir` | `./data` | Durable data directory: the write-ahead log, checkpoint image and page segments of every database, under `base/<name>/`. Created if absent. One server at a time: a second server started on a directory in use exits at once, saying so. |
| `--auth-user USER:PASSWORD` | none | Require SCRAM-SHA-256 for this user. Repeatable. Once **any** is set, every connection must authenticate; with none, the server trusts every client and logs a warning. |
| `NUSADB_USER` + `NUSADB_PASSWORD` (environment) | none | The same as one `--auth-user`, for containers. Setting only one of the pair is a start-up error. |
| `--tls-cert` / `--tls-key` | none | PEM certificate chain and private key; TLS is on when both are set, on the same port. |
| `--tls-client-ca` | none | PEM CA for mutual TLS: every client must present a certificate signed by it. |
| `--max-connections` | `25` | Cap on concurrent connections; excess connections wait for a slot. `0` is unlimited. |
| `--reject-excess-connections` | off | Refuse a connection past the cap at once with SQLSTATE `53300` instead of queueing it, so a pool can back off. |
| `--idle-timeout` | `0` | Close a connection idle this many seconds. `0` is no limit. |
| `--handshake-timeout` | `60` | Drop a connection that has not finished the start-up and authentication exchange within this many seconds, so a stalled client cannot hold a slot. |
| `--statement-timeout` | `0` | Cancel any statement running longer than this many seconds (`57014`). Sessions can lower it with `SET statement_timeout`. |
| `--drain-timeout` | `30` | On Ctrl-C or SIGTERM (the signal `docker stop` and Kubernetes send), wait this long for in-flight connections to finish before aborting them, then exit cleanly. `0` waits indefinitely. |
| `--mem-budget` | `0` | Total memory budget in bytes. `0` detects it: on Linux the smaller of host RAM and the cgroup limit, so a container limit is honoured; on macOS and Windows the physical memory. On a platform where it cannot be read, `0` means no budget. The budget derives the limits below, and the server logs it with the values it derived at start-up. |
| `--max-resident-bytes` | derived | Bound on each database's page cache: clean pages are evicted and changed pages spill past it, and an insert or update is refused only once what cannot leave memory reaches it (see [Table data](#table-data-a-page-cache-over-the-checkpoint-image)). Derived from the memory budget (floor 256 MiB); unlimited when no budget is known. |
| `--work-mem` | `0` | Memory of one executor stage: a sort, an aggregate, a join's build side, a CTE's rows. Past it the stage spills to the spill directory, or, where it cannot, is refused with `53200` and a message naming the limit. `0` derives it from the budget (a tenth of it: about 2.4 GiB on a 24 GiB host, about 205 MiB in a 2 GiB container), or uses 32 MiB when there is none. The stages of one statement together hold at most the statement share (the work memory), those of every running statement together at most the stages share (15% of the budget as they count it, which takes about 40% of it in heap), and with the aggregates that collect their result at most the server share (40% of the budget); past a share a stage spills, or, where it cannot, is refused with `53200`. |
| `--spill-dir` | `<data-dir>/tmp` | Directory for transient spill files, created at start-up readable by the server's user only. Sorts, `DISTINCT`, `DISTINCT ON`, `GROUP BY` (grouping sets included), `DISTINCT` aggregates, window functions, set operations, hash joins, `UNION ALL` recursive CTEs and CTEs computed once spill to it past `--work-mem`. Each statement removes its files when it ends, however it ends; files left by a crash are removed at the next start. |
| `--max-spill-bytes` | `0` | What the spill files of every running statement may hold on disk together. A statement whose spill would grow past it is refused with `53400`, and its files are deleted. `0` derives it: a quarter of the space free on the spill directory's filesystem at start-up (no limit where the platform does not report free space). |
| `--maintenance-work-mem` | `0` | Bytes of index entries a `CREATE INDEX` buffers before flushing a sorted batch. `0` uses a built-in bound. |
| `--statement-stack-size` | `0` | Bytes of stack each statement runs on; every thread that runs statements is started with it. A statement nesting or recursing deeper than it holds is refused with `54001` (stack depth limit exceeded). `0` uses 16 MiB; any other value must lie between 2 MiB and 1 GiB, and one outside that range stops the server at start-up with an argument error. The stack is memory too: a statement that recurses deep enough uses up to this much of it, on each session that runs one. |
| `--max-txn-write-bytes` | `0` | Ceiling on the uncommitted writes one transaction may buffer; past it the transaction fails with `53200` instead of growing until the host kills the process. `0` derives 25% of the budget (floor 128 MiB). |
| `--copy-max-bytes` | derived | Ceiling on one `COPY ... FROM STDIN`. Derived as about 20% of the budget, capped at 1 GiB; `0` is unbounded. |
| `--autoanalyze-interval` | `60` | Seconds between sweeps of the background worker that re-analyzes tables whose statistics went stale. `0` disables it. |
| `--autoanalyze-scale` / `--autoanalyze-threshold` | `0.1` / `50` | A table is re-analyzed once its writes since the last analyze exceed `threshold + scale * rows`. |
| `--checkpoint-threshold-bytes` | `67108864` (64 MiB) | Log length past which the background checkpoint worker folds a database's log into a fresh image and truncates it. `0` disables the worker. |
| `--checkpoint-interval` | `5` | Seconds between the checkpoint worker's checks of each database's log. `0` disables the worker. |
| `--wal-archive-dir` | none | Archive every checkpoint's log segment and image under this directory, one subdirectory per database, for point-in-time recovery. |
| `--wal-archive-retain` | `0` | Prune the archive hourly to what a restore to any moment in the last this many seconds needs (see [Point-in-time recovery](#point-in-time-recovery)). `0` keeps everything. |
| `--backup-dir` | none | Take a backup of every database into this directory on a schedule (see [Scheduled backups](#scheduled-backups)). |
| `--backup-interval` | `86400` | Seconds between scheduled backups; the first is taken one interval after start-up. |
| `--backup-keep` | `7` | How many complete scheduled backups to keep; older ones are removed after each new one. |
| `--restore-database` / `--restore-to-time` / `--restore-to-lsn` / `--restore-live-log` | none | Offline: rebuild one database from its archive as of a moment or a log position, then exit. See [Point-in-time recovery](#point-in-time-recovery). |
| `--max-prepared-transactions` | `64` | How many prepared transactions (`PREPARE TRANSACTION`) may wait at once in each database; one more is refused with `53400`. `0` disables two-phase commit (`55000`). A prepared transaction holds its locks and holds back version reclamation until it is finished, so the cap bounds what forgotten ones can pin. |
| `--checkpoint-max-pause` | `2` | Once the log is past its threshold and three checks in a row found transactions active, hold new transactions for at most this many seconds (capped at 60) so the checkpoint can run. `0` never pauses. |
| `--metrics-listen` | none | Serve Prometheus metrics on this address, for example `127.0.0.1:9100`. |
| `--encryption-key-file` | none | Encrypt every database at rest under the master key in this file (see [Encryption at rest](#encryption-at-rest)). The file must not be readable by others nor writable by group or others. |
| `NUSADB_ENCRYPTION_KEY_FILE` / `NUSADB_ENCRYPTION_KEY` (environment) | none | The same as `--encryption-key-file`, or the key itself as 64 hex digits. Give the key in one place only. Prefer the file: a key in the environment stays readable for the life of the process to anyone who can read its environment. |
| `--generate-encryption-key PATH` | none | Write a new random master key to `PATH`, readable by its owner only, and exit. An existing file is never overwritten. |
| `--rotate-encryption-key PATH` | none | Offline: seal every database's data key under the key in `PATH` instead of the current one, in the data directory, `--wal-archive-dir` and `--backup-dir`, then exit. |
| `--encrypt-from DIR` / `--encrypt-from-key-file` | none | Offline: copy every database of the data directory `DIR` into `--data-dir`, encrypted, then exit. |
| `--skip-upgrade-checks` | off | Skip, for this run, the steps that check the routines, triggers and policies an earlier release left as each database opens. Only superusers may connect while it is set; any other role is refused with `57P03`. Only for getting at the data of a database whose checks keep failing: see [Upgrades](#upgrades). |
| `--storage-engine` | `btree` | The only value. A data directory written by the removed `lsm` engine is refused with a migration hint. |

`RUST_LOG` sets log verbosity (`tracing` filter syntax, for example `RUST_LOG=info` or
`RUST_LOG=nusadb_wire=debug`). `NUSADB_DISABLE_SIMD=1` forces the portable executor path on a host
where the AVX2 path is suspect; results are identical either way. On a CPU without AVX2 the
fallback is automatic.

> **Production checklist.** Set at least one `--auth-user` (or the environment pair); terminate TLS
> with `--tls-cert` / `--tls-key`; keep `--data-dir` on a persistent, backed-up volume; keep the
> metrics port private; and read [Memory limits and capacity](#memory-limits-and-capacity) before
> loading a large dataset.

---

## Authentication and users

Authentication and authorization are two separate lists.

- **Who may connect** is the `--auth-user` list (or `NUSADB_USER` / `NUSADB_PASSWORD`). Each entry
  is a user name and a password verified with SCRAM-SHA-256; the password never crosses the wire.
  A wrong password and an unknown user return the same `authentication failed`, so the error does
  not reveal which names exist. Changing a password means restarting the server with the new
  `--auth-user` value.
- **What a connected user may do** is decided by SQL roles and grants inside each database. Create a
  role with the same name as the `--auth-user` entry and grant it what it needs; `PASSWORD` in
  `CREATE ROLE` is refused because it would never be checked. A user with no matching role reads
  nothing it was not granted, and creates in `public` only as its owner or with a grant (below).
  Renaming a role with `ALTER ROLE ... RENAME TO` does not rename its login: give the new name an
  `--auth-user` entry and restart, or the role cannot be logged in as. A role that owns a database
  is not renamed, and no role is renamed to the name of one, until the database has another owner
  (`ALTER DATABASE ... OWNER TO`).

```bash
nusadb-server --data-dir /var/lib/nusadb \
  --auth-user nusadb-root:ROOT_SECRET \
  --auth-user app:APP_SECRET
```

```sql
-- as nusadb-root
CREATE ROLE app LOGIN;
GRANT SELECT, INSERT, UPDATE, DELETE ON orders TO app;
```

```bash
NUSADB_PASSWORD=APP_SECRET nusadb-cli --user app
```

`nusadb-root` is the bootstrap superuser and bypasses every grant; list it in `--auth-user` with a
strong password, since with authentication on it cannot connect otherwise. Without any
`--auth-user` the server runs trust-on-startup: any name is accepted with no password. That is fine
on a laptop and wrong for anything reachable by others; the start-up log says so in capitals.

Databases are created by a superuser or by a role with `CREATEDB` in the database the session is
connected to, and the role that creates one owns it. Only that owner or a superuser may drop it or
run `ALTER DATABASE` on it (renaming also needs `CREATEDB`), and only a superuser gives it to
another role with `ALTER DATABASE ... OWNER TO`. A login with no role of its own can do none of
this. To let an application user create its databases:

```sql
-- as nusadb-root
CREATE ROLE app LOGIN CREATEDB;
```

`CHECKPOINT` is a superuser's too. The full rules are in the
[SQL reference](sql-reference.md#views-sequences-domains-schemas-databases).

**Creating in `public`.** A server with authentication on creates each database with `CREATE` on the
`public` schema held only by the owner of `public` (superusers bypass the check). In the default
database, created when the server first starts on an empty data directory, that owner is the
application user: `NUSADB_USER` when it is set and is not `nusadb-root`, otherwise the one
`--auth-user` other than `nusadb-root` when there is exactly one (the database itself stays owned by
`nusadb-root`). So the container started with `NUSADB_USER=app`, or a server started with
`--auth-user nusadb-root:... --auth-user app:...`, lets `app` create its tables, and `app` grants
the right on with `GRANT CREATE ON SCHEMA public TO analyst`. With several application users and no
`NUSADB_USER`, none of them is chosen: list `nusadb-root` too and grant `CREATE` from there. A
database made by `CREATE DATABASE` has the role that created it, which owns the database, as the
owner of `public` too. A server started trust-on-startup creates its databases with `CREATE` on
`public` for every role, as before. Whoever owns `public` is recorded once, when the database is
created; changing `--auth-user` or `NUSADB_USER` later does not move it (`ALTER SCHEMA public OWNER
TO` does).

---

## Memory limits and capacity

NusaDB defaults small and scales up explicitly: a fresh install stays healthy on a host with about
2 GB of RAM and one or two cores, and a larger machine raises the limits on purpose.

### Table data: a page cache over the checkpoint image

Table pages live in a page cache backed by the last checkpoint image. The image
(`btree.wal.ckpt`) names every page of the database and where it lies in the page segments of
the pages directory beside it (`btree.wal.pages/`); a page is read from there on first use, so a
restart does not load the whole database before serving, and a page that has not changed since
the last checkpoint (a clean page) can leave the cache again when memory is needed. A page changed since the last checkpoint (a
dirty page) is not in the image yet. When the cache holds nothing clean to evict, a dirty page is
written to a scratch file beside the log (`btree.wal.spill`) and leaves memory; it is read back
from there when needed. The scratch file is not a durable copy: recovery never reads it, and it is
emptied at open (on Linux and macOS it is unlinked as soon as it is created, so it does not appear
in the directory). The write-ahead log and the image remain the only durable copies of the data,
and the next checkpoint writes every changed page into the new image and empties the scratch file.

`--max-resident-bytes` (derived from the memory budget when unset) bounds the cache. Clean pages
are evicted first, then dirty pages spill, so the pages changed between checkpoints are bounded
by disk rather than memory. The scratch file grows to at most the pages changed since the last
checkpoint, which the checkpoint threshold keeps in proportion to the log. What still counts
against the bound is the few index entries too large for an index page, and notes of index
entries awaiting purge (see below); once they reach it, the next insert or update is refused before it starts (a write already under way
always completes) with an error that names the limit and the bytes held:

```text
ERROR 53200: out of memory: the engine reached its resident-memory limit of 858993440 bytes
(859001088 bytes held by index entries); free rows (DELETE/TRUNCATE), drop indexes that are not
needed, raise the limit, or use a larger host
```

Reads keep working at the bound: a page loaded for a read may briefly overshoot it and is the first
to leave again. If the scratch file cannot be written (a full disk), the page stays in memory and
the cache grows past the bound until the next checkpoint instead of failing the write.

`DELETE`, `TRUNCATE`, `CREATE INDEX` and the background purge are not refused at the bound, so
space can always be freed; a large `DELETE` is still capped per transaction by
`--max-txn-write-bytes`.

A table scan reads the table a batch of rows at a time rather than loading it whole, so a
full scan of a table larger than memory stays within the cache. A scan still open when its
transaction commits or rolls back (a cursor left open) is read to its end at that moment.

B-tree index entries, the primary key's included, live in pages too: each index is a tree of
pages ordered by key, plus a map from row to key, both in the page cache and carried by the
image like table pages, so a restart does not rebuild them. An entry too large for an index page
(a key of roughly 2 KB or more) is kept in memory instead, carried by the image as a record, and
counts against the bound. So does a small note per index entry an `UPDATE` moved to a new key,
kept until the background purge removes the old entry; a long-running transaction delays that
purge, so heavy key-changing updates under one can grow it. Writing through an index costs a little more than it did when indexes
lived in memory: a bulk load into a table with a primary key and one more index runs about a
fifth slower, while lookups are as fast. Vector indexes (`USING hnsw`) are held in memory by the
SQL layer whatever the bound, and reloaded from their saved graphs at open.

A row goes into its table leaf in place: an insert moves only the rows after it in that page, and a
leaf is rebuilt only when it splits. A statement adds its index entries in runs of 256, each run
under one hold of the index and with one trip to the transaction table and one to the log, so
concurrent writers spend little time queued on those. A run needs the catalog only to look its index
up, so DDL, `ANALYZE` and other sessions' statements get in between the runs of a large statement
(an index build, a `COPY` or an `INSERT ... SELECT` into an indexed table) instead of waiting for
all of its entries. A `jsonb` document keeps an integer that is already in canonical form (digits
with no leading zero, fitting 64 bits, not `-0`) as written instead of normalizing it, so storing a
document of small integers costs about a third of what it did; the stored text is the same as
before. A `json` value is only validated on the way in, whatever it holds.

A checkpoint writes only the pages changed since the one before it, into a new segment, and a
new image that names the older segments for every other page. Its cost grows with the changes,
plus the image's directory of pages (20 bytes per page). Once the segments
an image still names would hold more than twice the live pages (plus a fixed slack of 1024
pages), the checkpoint writes every page afresh into one segment instead, so dead pages on disk
stay bounded. An image names at most 32 segments: a checkpoint that would name more also writes
the live pages of the segments holding the fewest live pages into its new segment, until the
image names 24. Such a merge costs what the merged segments hold, which on a table that only
grows is a few checkpoints' worth of changes rather than the whole database, and it needs free
disk for that much only.

Deleting rows frees pages for reuse and lowers the count the next image carries; page memory
within a running process is recycled through the cache rather than returned to the OS.

Disk space comes back on its own only in two ways: a segment none of whose pages are live any more
is removed, and the rule above rewrites everything once dead pages pass the live ones plus 1024
pages. Until then a large `DROP TABLE`, `TRUNCATE` or `DELETE` leaves its pages in segments that
still hold live pages of other tables, up to the size of the live data plus 8 MiB. To get that space
back sooner, a superuser runs `VACUUM FULL`. It reclaims row versions as `VACUUM` does and asks the
next checkpoint to write every live page into one new segment. The segments that checkpoint replaces
stay on disk one more checkpoint, as every replaced segment does, so the space returns at the second
checkpoint after `VACUUM FULL`: run `CHECKPOINT` twice, or let the background worker take both. The
worker takes them whatever the length of the log, but each one needs a moment with no transaction
running, as every checkpoint does (see [Checkpoints](#checkpoints-backup-and-restore)): on an idle
database that is the next two checks, while under a steady load each needs three busy checks and a
pause first, so the space can take several `--checkpoint-interval` periods to come back.
`CHECKPOINT` is refused while any transaction runs, so under several writers it can be refused again
and again (for more than ten seconds with four writers in a test); retry it, or leave the work to
the worker. The rewrite needs free disk for the live data once more while it runs, and it holds
transactions for as long as writing the live data takes, as a full rewrite always has. The request
is kept in memory: a restart before the checkpoint forgets it, and `VACUUM FULL` is run again. To
see which tables and indexes hold the space, a superuser reads `nusadb_relation_sizes` (see
[catalogs](sql-reference.md#introspection)): after a full rewrite the segments hold the pages it
counts and no others. A `VACUUM FULL` by any other role reclaims row versions only and says so in a
warning.

### Memory above the cache bound

`--max-resident-bytes` bounds the page cache, not the process. Each cached page is held in a
buffer of exactly 8 KiB plus about 50 bytes of bookkeeping, and a page loaded into a full cache
reuses the buffer of the page it evicts, so the cache itself stays within about 1% of the bound
and does not allocate per page once it is full. A few hundred spare buffers (at most 2 MiB) are
kept for that reuse.

What lives outside the bound:

- The undo list of every open transaction: 64 bytes per row and per index entry it has written,
  plus the previous version of each row it updated or deleted, held until it commits or rolls
  back. A single `INSERT` of 3,000,000 rows into a table with no index holds about 190 MB of
  undo until it commits; with one index, a little more than twice that (an index entry's undo
  also keeps a copy of its key). `--max-txn-write-bytes` caps one
  transaction. The list grows in chunks of 32 KiB, so it is never copied as it grows and its
  memory is reused by the next transaction.
- Index entries too large for an index page (keys of about 2 KB or more) and the notes of
  entries awaiting purge. They count against the bound and are refused at it (see above), but
  sit on top of the cache, so a cache already at the bound is exceeded by them.
- Vector indexes (`USING hnsw`), held whole by the SQL layer.
- What each statement's executor holds (see the work memory and shares below), and the
  connection buffers of each session.
- `ANALYZE`, the background one included, which holds every row of the table it reads, decoded,
  while it computes the statistics. On the server measured below, once the background `ANALYZE`
  read the 1,600,000-row table the RSS rose from 70 MiB to about 650 MiB at the 32 MiB bound.
- Memory the allocator keeps after it is freed, to hand out again. The process seldom returns
  its peak to the operating system, so size for the peak, not the average.

Measured on a release build (Apple M5 Pro, 24 GB, macOS system allocator, on AC power): a fresh
server loading 1,600,000 rows of about 200 bytes into a table with one index, in statements of
100,000 rows, and idle afterwards:

| `--max-resident-bytes` | peak RSS | peak physical footprint |
| --- | --- | --- |
| 32 MiB | 70 MiB | 64 MB |
| 128 MiB | 167 MiB | 166 MB |
| 512 MiB | 553 MiB | 570 MB |

As a rule of thumb, give the process the bound plus about 64 MiB, plus 64 bytes per row and per
index entry of the largest transactions that run at the same time (and the previous versions of the
rows they update or delete), plus the executor memory derived from the memory budget, plus the
decoded rows of the largest table `ANALYZE` reads, plus any vector indexes. Other allocators (the
one of a Linux distribution, for instance) round and retain differently, so measure under your own
load before setting a tight container limit.

### Row size

A row is stored inline in its 8 KB B-tree leaf while it fits (about 8 KB encoded); a larger row
is spread over a chain of overflow pages and the leaf keeps a small stub, so a large `text`,
`json`, `bytea` or array value is stored whole. Reading such a row reassembles it from its chain,
which costs one page read per 8 KB of the value, and a version-only rewrite (a delete stamp, a
purge pass) touches the stub alone. A row's encoded size is capped at 32 MiB; a larger one is
refused with an error naming both sizes, never truncated:

```text
ERROR XX000: tuple of 40000000 bytes exceeds the maximum row size of 33554432 bytes
```

Overflow pages count toward the resident-memory ceiling like any other page.

### One query, one transaction, one load

The other three limits bound what a single client can do to the server:

| Limit | Flag | Past it |
| --- | --- | --- |
| one executor stage (sort, aggregate, join, CTE) | `--work-mem` | spills to the spill directory for sorts, `DISTINCT`, `DISTINCT ON`, `GROUP BY` (grouping sets included), `DISTINCT` aggregates, window functions, set operations, hash joins, `UNION ALL` recursive CTEs and CTEs computed once; otherwise (the inner side of a nested-loop or lateral join, an `IN` / `ANY` / `ALL` subquery's set, a `UNION` recursive CTE, the rows one round of a recursive CTE makes) fails with `53200` and a message naming the limit and the flag |
| one value a statement makes, or one aggregate collects | derived from `--mem-budget` | fails with `54000` (see below) |
| the large values one statement holds, and every running statement together | derived from `--mem-budget` | fails with `53200` (see below) |
| one transaction's uncommitted writes | `--max-txn-write-bytes` | the transaction fails with `53200` |
| one `COPY ... FROM STDIN` | `--copy-max-bytes` | the load is aborted; split it or raise the flag |

A `SERIALIZABLE` transaction also keeps a record of what it read, for the check at `COMMIT`: one
entry per row a full table scan returned, and one per key range an index read covered. Past 4096
ranges, or 1 MiB of range keys, in one table it records that table as read in full instead, which
bounds the record but makes any concurrent write to the table a conflict
([transactions](transactions.md#what-serializable-checks)).

A spilled sort, `DISTINCT` or `GROUP BY` streams its result to the client straight from the merge of
its spill files, so a result larger than `--work-mem` is fine. Window functions spill too: each
partition is evaluated in memory when it fits and from its spill file when it does not. What has to
fit is one frame in a few cases: a `RANGE` / `GROUPS` frame with an offset, an aggregate over a
`ROWS` frame that uses `EXCLUDE` or has no exact running form (a floating-point `sum` or `avg`,
`array_agg`, `string_agg`, statistics), and a `min` or `max` whose values keep rising (or falling)
across a wide frame. One that holds more rows than the budget fails at the budget; split such a
partition with `PARTITION BY`. `count`, `sum`, `avg`, `min` and `max` over any other `ROWS` frame
add the row entering the frame and drop the row leaving it, so a frame of any width costs the
same per row. `lag`, `lead`, `first_value`, `last_value` and
`nth_value` read the row they need from disk over a `ROWS` frame, the default frame, or a `RANGE` /
`GROUPS` frame bounded by `UNBOUNDED` and `CURRENT ROW`, so neither the frame's width nor an offset
or position that changes per row is limited. `DISTINCT ON` and `ROLLUP` / `CUBE` / `GROUPING SETS`
spill as well. `CREATE TABLE AS`, `CREATE MATERIALIZED VIEW` and `INSERT ... SELECT` stream the query's rows
into the table as they come, so a large result does not have to fit either (`INSERT ... SELECT`
falls back to holding the result when the query reads the target table, has a subquery, or the
target has triggers, foreign keys or incrementally maintained views). `REFRESH MATERIALIZED VIEW`
keeps the new rows in a spill file until the old ones are replaced. A cursor over a `SELECT` whose
result is larger than `--work-mem` keeps its rows in a spill file, which `FETCH` reads by position
in any direction and `CLOSE`, or the end of the cursor's transaction, removes. `UPDATE`, `DELETE` and `MERGE` read their target table as a
stream, and the source of an `UPDATE ... FROM`, `DELETE ... USING` or `MERGE` that outgrows
`--work-mem` is spilled:
split by the join's equality key into partitions joined one at a time, or read from disk for each
target row when the condition has no equality. Such a statement still holds the rows it changes
until it applies them (as every write does until commit), and an `UPDATE` or `MERGE` that sets a
`UNIQUE` or primary-key column holds the table's new image to check it. A failed query leaves the
server responsive, which is the point. A session's `SET work_mem` moves both the budget and the
point where spilling starts.

A join whose condition no hash join can take runs as a nested loop that passes each joined row on as
it makes it. It holds one of its inputs, within `--work-mem`, and never their product, so a count, a
filter or a `LIMIT` over the cross join of two large inputs needs the memory of one of them only. A
lateral join over a table function that reads the left row holds the rows one call returns; a
function in `FROM` that reads no earlier item and calls nothing volatile joins like a table, so an
equality join over it is a hash join.

All of these derive from `--mem-budget`, which is detected with no flags: on Linux from the host's
memory and the container's limit (`/proc/meminfo` and the cgroup files), so a container with a
memory limit gets sensible ceilings; on macOS from the physical memory (`hw.memsize`); on Windows
from the physical memory `GlobalMemoryStatusEx` reports. The server logs the budget and what it
derived (`RAM-aware auto-tuning applied`). Where the memory cannot be read, each executor stage
keeps the default 32 MiB of work memory and spills to `<data-dir>/tmp`, and the other ceilings are
unlimited unless their flags set them. There is no switch that turns spilling off; `--spill-dir`
moves it, and `--work-mem` moves the point where it starts. The stages share keeps what the stages
of many sessions running large statements at once hold together at 15% of the budget as the stages
count it: what they count runs two to three times larger in heap (the allocator's rounding, and the
blocks it keeps as a stage spills and fills again), so that is about 40% of the budget. Once it is
in use, their stages spill early, and the stages that cannot spill are refused with `53200` until
memory is given back. One statement on an idle server still has its whole work memory, a tenth of
the budget. The aggregates that collect their result answer to the server share, 40% of the
budget, with the stages.

The work memory counts what a stage holds: the bytes of its values and the room their allocations
were made with, what holding each row costs, a fixed size for each key a sort evaluates beside its
rows, and the hash table or index an in-memory `DISTINCT`, window or hash join builds over them.
What a statement holds beyond its share at its peak is the allocator's own overhead, the buffers it
reads and writes spill files with, the rows passing between its stages, its large values (below),
and the bytes of the evaluated keys and function-built values that are not counted yet (see the end
of this section). Every stage counts every value with the bytes it holds, byte
strings, full-text values, XML, arrays and vectors as text is. What does not spill is refused with `53200` as soon as it passes the work memory, or the statement share or the stages share: the
inner side of a nested-loop or lateral join, the set of an `IN`, `ANY` or `ALL` subquery, and the
result of a `UNION` (not `UNION ALL`) recursive CTE. An aggregate whose result is what it collects
(`array_agg`, `json_agg`, `string_agg`, `json_object_agg`, the ordered-set aggregates) makes one
value: that value may be as large as the size limit of one value, counted by what its values hold
(the bytes of a text or a byte string) and 8 bytes for each of them, and past it the aggregate is
refused with `54000`; the memory such aggregates of every running statement hold together, with the
room the vectors collecting their values grow by, answers to the server share, past which they are
refused with `53200`. A stage holding a single row
(an aggregate's result, or a value a statement returns) may hold that much too, within the share of
large values below. A statement
holds the work memory of the stages it runs at once within its statement share, so a chain of
hash joins holds its build sides together within the share and spills the ones past it. The spill
files of every running statement together hold at most `--max-spill-bytes`, so a statement whose
spill keeps growing is refused with `53400`, and its files deleted, while the disk still has room
for the data directory. A spill file the disk has no room for fails the statement with `53100`.
One value a statement makes (text by `||`, `concat`, `repeat`, `lpad` or `rpad`, a byte string, an
array or a JSON document by `||`, an array by `array_cat`, a row value, a JSON document by
`json_build_array` or `json_build_object`) is at most a
quarter of the budget, between 64 MiB and 1 GiB (1 GiB without a budget): 128 MiB with a 512 MiB
budget, 256 MiB with 1 GiB, 512 MiB with 2 GiB, 1 GiB from 4 GiB. A value that would be larger is
refused with `54000` before it is made. The values other functions build (an array built
from a value given to them, the text of a large array) are not held to that limit yet, and neither
are the keys a sort, a window, a `GROUP BY` or a hash join computes from an expression rather than
reading a column: these are counted against the work memory and the shares at a fixed size per
value, not at the bytes they hold. A JSON document read whole is read into a tree of small blocks,
far larger than its text for small members (an array of objects of two small members takes about 60
times its text): by `||`, by the JSON builders, `to_json`, `row_to_json` and the JSON aggregates, by
`jsonb_set` and `jsonb_insert`, by the operators and functions that read a document, by a cast of
text to JSON. Its tree is counted against the share of large values below while it is held, at its
size found from the text before it is read, and a document whose tree would take the statement past
the share is refused with `53200`, except by the readers that need only part of it: `->` and `->>`
by key or index, `?` with one key, `@>` and `<@`, `jsonb_array_length`, `jsonb_typeof`,
`jsonb_array_elements`, `jsonb_each` and `jsonb_object_keys` (and their `_text` forms) read such a
document one outer element or member at a time, each counted as it is read. The builders and aggregates write their document one value at a
time, so they hold the tree of one value at once. To make a larger value, raise the budget, which the
limit is a quarter of: `--mem-budget`, or the memory limit of the container it is derived from.

Each heap block of a megabyte or more that a statement allocates counts against the large values it
holds until the block is freed or the statement ends: the values it makes, the copies and operands
they are made from, the rows of its stages that hold such values, the rows it reads back from a
spill file or a cursor, the variables of the routines it runs, the write buffers of its
transaction; and so do the trees of the JSON documents it reads, above. One statement, and every running
statement together, hold at most half of the budget so, and at least two values of the size limit:
256 MiB with a 512 MiB budget, 512 MiB with 1 GiB, 1 GiB with 2 GiB, 2 GiB with 4 GiB. A value that
would take a statement past it is refused with `53200` before it is made, and a statement that holds
more than its half through copies is refused with `53200` at its next stage; the message names the
memory held in such large blocks. A statement that changes very many rows holds its transaction's
write buffers in large blocks too, and can be refused by the share before `--max-txn-write-bytes`. In all, one statement
holds at most that half of the budget in large values, plus its work memory in each stage (a tenth
of the budget) within its statement share (a tenth), its share of the spill directory, and the
overhead above. Each round of a recursive CTE holds the rows it makes whole, so they answer to the
work memory too, one wide row as much as many: a recursion whose rounds make more is refused with
`53200`. The budget is logged at start-up with what it sets (`large_value_share`).

### CPU compatibility

The executor uses AVX2 where the CPU has it and falls back to a portable path otherwise (older x86,
some budget VPS, ARM). The engine never emits an illegal instruction; only throughput differs.

---

## Running the container image

The image on Docker Hub, `nusadb/nusadb`, carries both `nusadb-server` and `nusadb-cli`. Use
`latest` for the newest release, or pin a version tag (`0.1.0-beta.19`, for example). The durable
state lives in `/var/lib/nusadb`; mount a volume there or the database dies with the container.

The release workflow builds the image from the repository's `Dockerfile` for linux/amd64 and
linux/arm64 when a version is tagged on a commit of master, smoke-tests each architecture (including
opening a data directory written by the previous release), pushes it without a tag, pulls it back
and smoke-tests it again, and checks the multi-arch manifest, and only then sets the tags. Every
release gets its version tag; a pre-release (`X.Y.Z-beta.N`) also gets `latest`, and a stable
release (`X.Y.Z`) also gets `X.Y` and `latest`. `latest` is not set when a newer version is already
tagged, nor `X.Y` when a newer stable release of that series is, so neither ever moves back, and
`X.Y` does not exist before the series' first stable release. Releases run one at a time.
`docker build -t nusadb:local .` in the repository root builds the same image locally. The server
runs as the unprivileged user `nusadb` (uid 10001).

```bash
docker run -d --name nusadb \
  -p 5678:5678 \
  -v nusadb-data:/var/lib/nusadb \
  -e NUSADB_USER=app \
  -e NUSADB_PASSWORD=change-me \
  -e RUST_LOG=info \
  nusadb/nusadb:latest
```

- Server flags go after the image name and replace the default
  `--listen 0.0.0.0:5678 --data-dir /var/lib/nusadb`, so repeat those two when you add others:
  `... nusadb/nusadb:latest --listen 0.0.0.0:5678 --data-dir /var/lib/nusadb --metrics-listen 0.0.0.0:9100`.
- `.sql` files mounted into `/docker-entrypoint-initdb.d` run once, in name order, on the first
  start against an empty data directory: the place for `CREATE ROLE`, `GRANT` and schema.
- The container honours its memory limit (`--memory=2g`) through the auto-detected budget.
- Connect from inside: `docker exec -it nusadb nusadb-cli --user app`. The password is read from
  `NUSADB_PASSWORD`, which the container already has.
- The image exposes `5678` and `9100`; publish `9100` only on a private interface.
- For [encryption at rest](#encryption-at-rest), mount the key file read-only outside the data
  volume and point `NUSADB_ENCRYPTION_KEY_FILE` at it. The server reads the variable itself, so the
  first-start initialisation runs encrypted too. The file inside the container must belong to
  the server's user (uid 10001) or its group and must not be readable by others (`chmod 600` or
  `640`):

  ```bash
  docker run -d --name nusadb -p 5678:5678 \
    -v nusadb-data:/var/lib/nusadb \
    -v /etc/nusadb/master.key:/run/secrets/nusadb_master_key:ro \
    -e NUSADB_ENCRYPTION_KEY_FILE=/run/secrets/nusadb_master_key \
    -e NUSADB_USER=app -e NUSADB_PASSWORD=change-me \
    nusadb/nusadb:latest
  ```

```bash
docker run -d --name nusadb \
  -p 5678:5678 \
  -v nusadb-data:/var/lib/nusadb \
  -v ./init:/docker-entrypoint-initdb.d:ro \
  -e NUSADB_USER=nusadb-root \
  -e NUSADB_PASSWORD=change-me \
  --memory=2g \
  nusadb/nusadb:latest
```

---

## Running on a Linux VM with systemd

### 1. Get the binary

Build from source on the VM (the toolchain pinned in `rust-toolchain.toml` is installed by
`rustup` automatically), or download a release tarball for your platform when one is published for
the version you want.

```bash
cargo build --release --locked -p nusadb-server -p nusadb-cli
sudo install -m 0755 target/release/nusadb-server /usr/local/bin/
sudo install -m 0755 target/release/nusadb-cli    /usr/local/bin/
```

### 2. Create a service user and data directory

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin nusadb
sudo mkdir -p /var/lib/nusadb /etc/nusadb
sudo chown -R nusadb:nusadb /var/lib/nusadb
# Place server.crt / server.key under /etc/nusadb (root-owned, readable by nusadb).
sudo chown root:nusadb /etc/nusadb/server.* && sudo chmod 0640 /etc/nusadb/server.*
```

Put the credentials in an environment file readable only by root rather than in the unit:

```bash
sudo tee /etc/nusadb/nusadb.env >/dev/null <<'EOF'
NUSADB_USER=nusadb-root
NUSADB_PASSWORD=STRONG_PASSWORD
RUST_LOG=info
EOF
sudo chmod 0600 /etc/nusadb/nusadb.env
```

### 3. systemd unit

Create `/etc/systemd/system/nusadb.service`:

```ini
[Unit]
Description=NusaDB server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=nusadb
Group=nusadb
EnvironmentFile=/etc/nusadb/nusadb.env
ExecStart=/usr/local/bin/nusadb-server \
  --listen 0.0.0.0:5678 \
  --data-dir /var/lib/nusadb \
  --tls-cert /etc/nusadb/server.crt \
  --tls-key /etc/nusadb/server.key \
  --spill-dir /var/lib/nusadb/spill \
  --metrics-listen 127.0.0.1:9100 \
  --max-connections 100
Restart=on-failure
RestartSec=2

# The server only needs its data directory writable.
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/var/lib/nusadb

[Install]
WantedBy=multi-user.target
```

### 4. Start and verify

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now nusadb
sudo systemctl status nusadb
journalctl -u nusadb -f          # follow logs

# From a client host, after opening the VM firewall to 5678:
NUSADB_PASSWORD=STRONG_PASSWORD nusadb-cli --host VM_HOST:5678 --user nusadb-root \
  --tls --tls-ca /path/to/ca.crt
```

### 5. Firewall

Expose the wire port to your clients; keep metrics on localhost.

```bash
sudo ufw allow 5678/tcp
```

---

## TLS

TLS runs on the same port: when `--tls-cert` and `--tls-key` are set the server offers TLS and a
plaintext client is refused. Clients are told what to trust, because no system trust store is
consulted:

```bash
nusadb-cli --host db.internal:5678 --user app --tls --tls-ca /etc/nusadb/ca.crt
nusadb-cli --host 10.0.0.5:5678 --tls --tls-ca ca.crt --tls-domain db.internal   # name to verify
```

A certificate generated with the usual self-signed one-liner is marked as a certificate authority,
and presenting it as a server certificate is rejected. Either create a small private CA and sign a
server certificate with it, or generate a leaf certificate that is not marked as a CA. Host-name
verification is applied and a mismatch reports which names the certificate covers.

For mutual TLS add `--tls-client-ca`; every client must then present a certificate signed by that
CA, in addition to SCRAM authentication.

---

## Encryption at rest

With `--encryption-key-file`, everything the server writes that holds row values, names or keys
is encrypted with AES-256-GCM-SIV: each database's log, checkpoint image and page segments, the
scratch file for changed pages under `--max-resident-bytes`, the spill files of large sorts and
joins, and every copy of them (the `--wal-archive-dir` archive, `--backup-dir` backups, a
standby's copy). Encryption is checked as well as applied: a page or log record that was altered,
moved to another place, or written under another key is refused, never read as data.

**Keys.** The key file holds the master key, 32 random bytes as 64 hex digits. Generate one:

```bash
nusadb-server --generate-encryption-key /etc/nusadb/master.key
```

It is created with mode `600` and its fingerprint is printed. The server refuses a key file that
others can read or that group or others can write (`640` is accepted, to let a service group read
it). Keep a copy of the key somewhere safe and apart from the data: without it the data cannot be
read by anyone, and there is no recovery path.

The master key never touches the data directory. Each database gets its own random data key when
it is created; that key encrypts the database's files and is stored beside them, sealed under the
master key, in `base/<db>/btree.wal.key`. The archive and every backup carry a copy of it
(`<archive>/<db>/key`, `<backup>/base/<db>/btree.wal.key`), so they open with the same master key.

**Starting.** Encryption is a property of the whole data directory and is decided when a database
is created:

```bash
nusadb-server --data-dir /var/lib/nusadb --encryption-key-file /etc/nusadb/master.key
```

A fresh data directory starts encrypted, and every database created later is encrypted. At
start-up the server checks every database against the key before it reads or writes anything, and
refuses to start, naming the database, when

- a database is encrypted and no key was given, or the key is not the one it was encrypted with
  (the message shows the fingerprint of the key given);
- a key was given and a database holds data that is not encrypted (it would stay readable on disk
  while the server claims encryption);
- a key file (`btree.wal.key`) lies beside data that is not encrypted, for example one copied in
  from another database: it does not belong there, and the database opens again once it is
  removed;
- a database is an `--encrypt-from` copy that never finished (it has a `btree.wal.incomplete`
  file): run the copy again.

Nothing in the data directory changes on a refused start. A database directory that lost its
`btree.wal.key` cannot be opened at all; restore the file from a backup.

**Encrypting an existing data directory.** An unencrypted database is never converted in place.
Copy it into a new data directory instead, with no server running on the old one:

```bash
nusadb-server --data-dir /var/lib/nusadb-encrypted --encryption-key-file /etc/nusadb/master.key \
  --encrypt-from /var/lib/nusadb
```

Every database of the old directory is opened (recovering it), checkpointed, and written into the
new directory with its pages and records encrypted; the command then exits. The old directory keeps
working unencrypted, so it can be checked against the new one before it is removed. Start the
server on the new directory, start a new `--wal-archive-dir` (the old archive is unencrypted and
is refused), take a fresh backup, and then destroy the old directory, its archive and its backups:
they hold the data in the clear.

The source must be an existing data directory, and the target a new one: its catalog may name
no database the source does not have, and each directory under `base/` must be empty (a server
started once on a new directory leaves an empty lock file there, which is accepted). Anything
else is refused with nothing changed. The command first writes `global/encrypt-copy` in the
target, naming the source, a check value of the key (never the key itself) and each database it
is about to create, then marks each database with a `btree.wal.incomplete` file before
registering it. Once every database is written, the target lists exactly the source's databases
and no marker is left, the file is removed and the command exits with success. A server started
on a directory where a copy stopped part way refuses to start and names these files. Run the same
command again, with the same source path and the same key: it copies every database again from
the start, since the source may have changed in the meantime, and removes from the target a
database it created that the source no longer has. It never removes anything it did not create,
nor a directory holding files that are not a database's: it stops instead, names them, and keeps
its journal, so the command can be run again once they are moved out. A rerun from another
source path or under another key is refused, as is a run into a directory holding a finished
copy: copy into an empty directory, or remove it first. A source path containing a line break is
refused. Do not edit `global/encrypt-copy`: every database it lists as created is treated as the
copy's own, and a rerun may remove it. A database directory under `base/` that is a link, or a
`base/` or `global/` that is one, is refused rather than followed, and so is a link at one of a
database's file names; scratch files, markers and the journal are always written as new files,
never through a link. Nothing else may change the target while the command runs: a link put
there during the run is outside what it guards against. The same command with
`--encrypt-from-key-file OLD_KEY` copies an encrypted directory under new data keys.

**Rotating the master key.** With the server stopped:

```bash
nusadb-server --generate-encryption-key /etc/nusadb/master-2.key
nusadb-server --data-dir /var/lib/nusadb --wal-archive-dir /srv/nusadb-archive \
  --backup-dir /srv/nusadb-backups \
  --encryption-key-file /etc/nusadb/master.key --rotate-encryption-key /etc/nusadb/master-2.key
```

It seals each data key found in the data directory, the archive and the backups under the new
master key, replacing each `key` file atomically, and reports how many it changed. The data is not
rewritten, so it takes milliseconds. If it stops part way, run it again with the same two keys: it
finishes the rest. Then start the server with the new key. Copies kept elsewhere (an off-site
backup) still need the old key; keep it until they age out. Rotating the master key does not
change the data keys; to replace those, copy the data directory with `--encrypt-from` and
`--encrypt-from-key-file`.

**Backups, restore and standby.** Copy `btree.wal.key` together with the image and its segments
(see [Backup](#checkpoints-backup-and-restore)); scheduled backups and the archive include it.
`--restore-database` and `--standby-from` need the same `--encryption-key-file` as the primary.
An encrypted archive is refused without the key, and an unencrypted archive is refused with one.

**Cost.** Each page read from disk and each log record is decrypted and checked, and each written
is encrypted: a sealed page takes 8,220 bytes on disk instead of 8,192, a log record 28 more bytes.
Pages in the cache are held decrypted, so a query over cached data costs the same.

The spill files of large sorts and joins are sealed under a key drawn when the server starts and
never written anywhere, so a spill file left by a crash cannot be read by anyone. Their records
are not bound to a position within the file; they are scratch, read only by the query that wrote
them.

**What it does not protect.**

- Memory. Pages in the cache, rows being processed and the keys are in the server's memory in the
  clear, as is anything in a core dump.
- A key file kept on the same disk as the data. Keep it on a separate mount or a secrets volume
  (`/run/secrets` in a container), or anyone who copies the disk has both.
- Which copy a page belongs to, between a database, a database restored from its archive and its
  standbys: they share one data key, so the files of one can be put in place of another's.
- Metadata: file names and sizes, database names (they are directory names and are listed in
  `global/databases`), how much was written and when, and the log positions in file names.
- The order and completeness of the log. Each record and page is authenticated where it lies, but
  someone who can write the files can cut the end off the log (as a crash would) or put back an
  older complete copy of a database.
- The network: use [TLS](#tls) for that. The server log does not hold row values unless a
  statement or an error message includes them.

---

## Metrics

With `--metrics-listen` set, the server answers Prometheus scrapes in the text exposition format.
The endpoint is unauthenticated, so bind it to a private address.

| Metric | Type | Meaning |
| --- | --- | --- |
| `nusadb_connections_total` | counter | connections accepted since start |
| `nusadb_connections_active` | gauge | connections currently open |
| `nusadb_queries_total` | counter | statements executed, over the simple and the extended protocol: each statement of a query string, `LISTEN`, `NOTIFY` and `COPY` included, and an extended-protocol statement once however many `Execute` messages fetch its rows |
| `nusadb_query_errors_total` | counter | those of them that returned an error, one refused when its portal is described included |
| `nusadb_start_time_seconds` | gauge | when the server process started, in seconds since the Unix epoch, to the millisecond |
| `nusadb_database_stopped{database="..."}` | gauge | `1` once that database has stopped after a storage error, `0` while it serves; listed for each database opened since start |
| `nusadb_backup_last_success_timestamp_seconds` | gauge | when the last scheduled backup completed (`0` before the first) |
| `nusadb_backup_last_duration_seconds` | gauge | how long the last completed backup took |
| `nusadb_backup_failures_total` | counter | scheduled backups that failed |
| `nusadb_archive_prune_failures_total` | counter | archive prunes that failed |

With scheduled backups on, alert when `time() - nusadb_backup_last_success_timestamp_seconds`
exceeds about twice `--backup-interval`. `time() - nusadb_start_time_seconds` is the server's
uptime, and a change of `nusadb_start_time_seconds` is a restart. Alert on `nusadb_database_stopped == 1`: a stopped database refuses every statement until the
server restarts (see "When a storage error interrupts a change" under
[Checkpoints, backup and restore](#checkpoints-backup-and-restore)).
The rest is enough to see whether the server is up and busy, and not enough for latency analysis:
there are no duration histograms, per-database query counters, or other storage metrics yet, and
no serialization-conflict counter, so track `40001` retries from the application side.

---

## Checkpoints, backup and restore

The write-ahead log is the durable copy of the data. A checkpoint folds the in-memory state into an
image file beside the log and truncates the log, so the data directory holds live data plus the
write history since the last checkpoint, and recovery replays only that tail. A checkpoint is taken
automatically when a database is opened with a log past a few megabytes.

While the server runs, a background worker per database checks the log every `--checkpoint-interval`
seconds and, once it is longer than `--checkpoint-threshold-bytes` (64 MiB by default), takes the
same checkpoint `CHECKPOINT` would. That checkpoint needs a moment with no transaction active. With
a single writer or a bursty load such moments are frequent and the worker simply waits for one.
Under continuously overlapping transactions from many connections they can be rare, so after three
consecutive refusals the worker makes one: it holds new transactions for at most
`--checkpoint-max-pause` seconds (2 by default), lets the running ones end, checkpoints, and
resumes. Clients never get an error from this, but they do wait: every checkpoint, the worker's,
`CHECKPOINT`'s or one with a pause, holds every new transaction and autocommit statement of the
database until it has written the changed pages and the new image, and a pause adds the time the
running transactions take to end. The checkpoint cannot let transactions run while it writes, since
the image must hold exactly the state the truncated log described. How long the wait is grows with
how much changed since the last checkpoint, and with the size of the database too: every checkpoint
writes the image's page directory, which has an entry for every page, and now and then a merge of
small segments or the full rewrite described under [Memory
limits](#table-data-a-page-cache-over-the-checkpoint-image). Measured on an Apple M5 Pro (15 cores,
24 GB, internal SSD, on AC power) with one client appending 1000-row batches (rows of about 200
bytes) every 20 ms, `--checkpoint-threshold-bytes 16777216` and `--checkpoint-interval 1`, the
background `ANALYZE` at its defaults unless noted, each line run two to seven times (the ranges
are over the runs, not the best of them):

| database and release | longest statement | 99th percentile | statements over 1 s |
| --- | --- | --- | --- |
| 1.8 GB, this release | 78 to 830 ms | 17 to 42 ms | none |
| 1.8 GB, this release, `--autoanalyze-interval 0` | 83 to 171 ms | 16 to 21 ms | none |
| 1.8 GB, release 0.1.0-beta.28 | 1993 to 2014 ms | 17 to 19 ms | 1 to 3 per run |
| 3.6 GB, this release | about 0.4 to 1.4 s | 17 to 45 ms | one, in one of five runs |
| 3.6 GB, release 0.1.0-beta.28 | 2028 to 10232 ms | 19 to 37 ms | 9 per run |

Up to release 0.1.0-beta.28 the 3.6 GB database also rewrote every page once it reached 32
segments, which held statements for 1.9 to 2.4 seconds in most runs (one run measured 18.8
seconds); this release merges the smallest segments instead (377 to 479 ms per merge). With the
default 64 MiB threshold each checkpoint has about four times as much to write and the wait grows
with it; a lower threshold trades more frequent, shorter waits for a longer one.

A transaction held open longer than the pause budget makes the clients wait the whole budget for
nothing. The background `ANALYZE` keeps out of the way: it reads a table in one short transaction,
computes the statistics with none open and stores them in a second, and a read under way when a
checkpoint starts holding transactions stops and is retried at the next sweep. After three sweeps in
a row that stopped on one table, its next read runs to its end, so a table too large to read between
two checkpoints still gets statistics; that read can still outlive one pause, so such a table can
make clients wait the whole budget at most once every four sweeps. Up to release 0.1.0-beta.28 it
held one transaction for the whole of its work, about 5 seconds for a table of 1.5 million rows, and
in the test above it defeated the pause about once a minute, each time making the statements that
arrived meanwhile take 2 seconds. Since the statistics are now computed while statements and
checkpoints run, the 99th percentile and the longest statement can be higher than with the
background `ANALYZE` off, as in one of the three 1.8 GB runs above (830 ms with no pause involved);
the 2 second waits are gone. An idle client inside `BEGIN` still defeats the pause. When a
transaction defeats it, the worker logs a warning with the active count, doubles the number of busy
checks it waits before pausing again (up to about sixteen minutes between attempts), and the log
keeps growing until that transaction ends. A superuser finds the sessions holding a transaction open
the longest with `SELECT pid, user_name, database, client_addr, xact_start, state, query FROM
nusadb_sessions WHERE xact_start IS NOT NULL ORDER BY xact_start`: `client_addr` and `query` point
at the client to fix. A session listed `active` is running a statement, which `SELECT
nusadb_cancel_session(pid)` stops while the session stays connected: a statement that ran on its own
ends with its transaction, while one stopped inside a transaction block fails the block, and the
transaction stays open until the client rolls it back. A session listed `idle in transaction` has no
statement to stop: its transaction ends when its client commits, rolls back or closes the connection
(which rolls it back), when `SELECT nusadb_terminate_session(pid)` ends the session (its client gets
`57P01` and the transaction rolls back, whether it was running or waiting), and `--idle-timeout`
closes any connection that waits on its client longer than that, inside a transaction block too,
while a session's own `SET idle_in_transaction_session_timeout` ends it with `25P03` (rolling the
block back) once it waits inside a block longer than that. The pause is capped at 60 seconds. A
prepared transaction (two-phase commit, see [transactions](transactions.md#two-phase-commit)) does
not count as running here: it may wait on its coordinator indefinitely, so the checkpoint carries it
into the new image instead of waiting for it, and the log is truncated as usual. An application that
embeds the engine instead of running the server gets the same worker from
`nusadb_btree::spawn_checkpoint_worker` with a `CheckpointPolicy` (`CheckpointPolicy::from_flags`
takes the three flag values), or calls `CheckpointScheduler::tick` from its own scheduler. Each
checkpoint writes the pages changed since the last one and the image's page directory while the
engine is paused, and now and then every page (see the page cache section above); on a large
database, raise the threshold so the pause is paid less often. Watch the server log at `info` for
`runtime checkpoint folded the log` and at `debug` for the busy retries. Set either flag to `0` to
turn the worker off and instead issue `CHECKPOINT` from a cron job over an otherwise idle
connection, as a superuser (any other role is refused with `42501`):

```bash
NUSADB_PASSWORD=... nusadb-cli --user nusadb-root -c "CHECKPOINT"
```

It requires a quiesced engine: it refuses, naming how many transactions are still active, while any
transaction is open, including one on the connection issuing it. Run it from a connection in
autocommit at a quiet moment; a load with continuously overlapping transactions may need a retry.

**When a storage error interrupts a change.** If reading or writing a page fails while a row,
an index entry, a rollback or the background purge is changing it (a damaged page on disk, an
unreadable page of the scratch file), or the log cannot take the records a `ROLLBACK TO
SAVEPOINT` must write (a full disk), the database stops: from then on every statement against it,
new transactions included, fails with

```text
ERROR XX000: i/o error: nusadb-btree: the database stopped after a storage error interrupted a
change (<the error>); restart it to recover from its log
```

and the server log holds the same error at `ERROR`; the metrics endpoint reports it as
`nusadb_database_stopped{database="<name>"} 1`. Memory may then disagree with the log, so
the stopped database never checkpoints: its image stays exactly as the last good checkpoint left
it. Other databases on the same server keep running. Fix the cause (check the disk, restore the
damaged files from a backup), then restart the server: the database is rebuilt from its last
image and its log, with every committed transaction and nothing of the interrupted one. An error
while a statement only reads a page fails that statement alone and stops nothing; the background
purge, though, walks every table and changes rows as it goes, so a damaged page it meets stops
the database within one purge interval even if no statement touches that page.

**One server per data directory.** A running server holds an exclusive lock on
`global/cluster.lock`, and each open database one on `base/<db>/btree.wal.lock` (on a data
directory of the older single-database layout, `nusadb.wal.lock` at its root). A second server
started on the same directory exits at once with a message naming the lock; a restore or a
standby seed into a database that is open is refused, and so is `DROP DATABASE` of a database
another process has open. The operating system releases the locks when the holder ends, even
when it is killed, so there is never a stale lock to remove by hand. The lock files themselves
stay; they are empty and harmless. Keep the data directory on a local file system: on some
network file systems these locks are not enforced across machines.

**Backup.** A checkpoint image together with the page segments it names is a complete copy of
one database as of its checkpoint. The engine only ever replaces the image by an atomic rename
and never rewrites a segment, so a copy of both is a consistent point-in-time backup even while
the server keeps writing. Take the image first, then the pages directory. The segments of an
image stay on disk until the checkpoint after the one that replaces it (a restart removes them
sooner: at open only the published image's segments are kept), so the safe way is a hard-link
snapshot on the same file system, which takes milliseconds, and then a copy of the snapshot
wherever it should go. Per database:

```bash
NUSADB_PASSWORD=... nusadb-cli --user nusadb-root -d shop -c "CHECKPOINT"
snap=/data/snapshots/shop-$(date +%F)       # on the same file system as $DATA_DIR
mkdir -p "$snap/btree.wal.pages"
ln "$DATA_DIR/base/shop/btree.wal.format" "$snap/btree.wal.format"
# an encrypted database: its data key, sealed under the master key
[ -e "$DATA_DIR/base/shop/btree.wal.key" ] && ln "$DATA_DIR/base/shop/btree.wal.key" "$snap/btree.wal.key"
ln "$DATA_DIR/base/shop/btree.wal.ckpt" "$snap/btree.wal.ckpt"
ln "$DATA_DIR/base/shop/btree.wal.pages/"*.seg "$snap/btree.wal.pages/"
cp -r "$snap" /backups/                     # then copy it anywhere
```

A copy that misses a segment its image names is refused when opened, naming the segment, never
read with pages missing. `btree.wal.format` records the data format the copy is in (see
[Upgrades](#upgrades)), so a release too old for it refuses it instead of misreading it; the
server writes it the first time it opens a database, so it exists for any database opened since
the upgrade to a release that records formats.

The backup holds every transaction committed before the `CHECKPOINT`; what commits afterwards is
in the log tail only. The background checkpoint worker refreshes the image on its own as the log
grows, so a copy taken without an explicit `CHECKPOINT` is still consistent, just older.

**Restore.** The database must be registered in the cluster (it is, if it was created there; in a
fresh data directory run `CREATE DATABASE shop` first), and its directory must hold no log
(`btree.wal`): with the server stopped, remove that database's log if one exists, place the copy,
and start the server. It opens the image with an empty log tail. The database keeps the owner
recorded where it is restored (`base/shop/owner` is not part of the copy); in a fresh data
directory it belongs to the role that ran `CREATE DATABASE`, and a superuser can give it to
another with `ALTER DATABASE shop OWNER TO role`.

```bash
rm -rf "$DATA_DIR/base/shop/btree.wal" "$DATA_DIR/base/shop/btree.wal.ckpt" \
  "$DATA_DIR/base/shop/btree.wal.pages" "$DATA_DIR/base/shop/btree.wal.format" \
  "$DATA_DIR/base/shop/btree.wal.key"
cp -r /backups/shop-2026-09-26/btree.wal.pages "$DATA_DIR/base/shop/"
cp /backups/shop-2026-09-26/btree.wal.ckpt "$DATA_DIR/base/shop/btree.wal.ckpt"
cp /backups/shop-2026-09-26/btree.wal.format "$DATA_DIR/base/shop/btree.wal.format"
# an encrypted database: copy its key file too, and start with the same --encryption-key-file
[ -e /backups/shop-2026-09-26/btree.wal.key ] && \
  cp /backups/shop-2026-09-26/btree.wal.key "$DATA_DIR/base/shop/btree.wal.key"
nusadb-server --data-dir "$DATA_DIR"
```

A `btree.wal` left in place would be replayed on top of the image, which is not a restore. For a
whole-cluster copy with the server stopped, archive the `--data-dir` tree and extract it in place.
Logical export with `COPY table TO STDOUT` and reload with `COPY table FROM STDIN` remains
available.

### Scheduled backups

With `--backup-dir DIR`, the server backs up every database every `--backup-interval` seconds
and keeps the newest `--backup-keep`. Each backup is a directory named for its moment in UTC,
laid out like a data directory:

```text
DIR/20261007T020000Z/
  BACKUP                      manifest: release, moment, and per database its log position and image time
  global/databases            the cluster catalog
  global/format               the cluster format
  base/<db>/btree.wal.ckpt    each database's checkpoint image,
  base/<db>/btree.wal.pages/  the page segments it reads from,
  base/<db>/btree.wal.format  and its data format
  base/<db>/btree.wal.key     an encrypted database's data key, sealed under the master key
  base/<db>/owner             the role that owns the database, when one is recorded
```

For each database the server first takes a checkpoint, holding new transactions for at most
`--checkpoint-max-pause` seconds so the running ones end, and then copies the image it just
published, so the backup holds everything committed up to that moment. If a transaction stays
open past the pause, the backup copies the last image instead and the log says how old it is.
Taking a backup does not stop the server or block queries: page segments are hard-linked where
`DIR` is on the same file system as the data directory (milliseconds, and no extra space until
the database changes) and copied otherwise, and a checkpoint that runs meanwhile leaves the
segments being copied in place. Databases are copied one after another, so each is consistent on
its own, not as of one moment across databases.

A backup is built under `DIR/.partial-<moment>` and renamed to its final name only once complete,
so a directory with a moment name always holds a whole backup; a backup that fails (logged, and
counted in `nusadb_backup_failures_total`) leaves nothing behind and is tried again at the next
interval. The names sort in the order the backups were taken, which is what the retention keeps
the newest by: a backup taken while the clock has not moved past the newest backup's name (two
backups within one second, or a clock set back) is named one second after that name, and after a
clock jump ahead the names keep counting from the newest until the clock catches up. The
manifest's `taken` line is the name; its `taken at` line is the clock when the backup was taken.
Only complete backups count: a stray file or directory in `DIR` named like a backup sets no name.
Names end at `99991231T235959Z`; a backup that would be named past it fails, with the name of the
backup to move out of the way in the log. Nothing else in `DIR` is touched, so `DIR` can be
synchronised elsewhere as it is. A
backup opens every database it copies (a database is otherwise opened by its first connection),
and `DROP DATABASE` of a database being copied waits for the copy and reports it is in use if
it does not finish in time.

**Restoring a scheduled backup.** Stop the server and copy the backup into an empty data
directory, then start the server on it:

```bash
cp -a "$BACKUP_DIR/20261007T020000Z" /data/nusadb-restored
rm /data/nusadb-restored/BACKUP
nusadb-server --data-dir /data/nusadb-restored
```

To restore one database only, place its `base/<db>/` files as under [Restore](#checkpoints-backup-and-restore)
above. A backup holds what was committed when it was taken; with `--wal-archive-dir` as well, a
point-in-time restore reaches any later moment the archive covers.

### Point-in-time recovery

With `--wal-archive-dir DIR`, every checkpoint keeps two files under `DIR/<database>/` before it
truncates the log: `<lsn>.log`, the log segment it folded (every record up to log position
`<lsn>`), and `<lsn>.ckpt`, the image it published, with the page segments that image names
under `DIR/<database>/pages/` and their names, one per line, in `<lsn>.segments`; files are
linked rather than copied where the file system allows. The archive therefore holds a base image
plus an unbroken chain of log segments, and every commit record carries the moment it committed.
With `--wal-archive-retain SECONDS`, the server prunes the archive at start-up and then every
hour to what a restore to any moment in that window needs: for each database it keeps the newest
image archived before the window and everything after it, and removes the older images, the log
segments that image covers, the page segments no remaining image reads from, the `superseded-*`
histories set aside before the window, and the archives of databases dropped before it. An
image's moment is when it was archived. A standby following the archive must stay within the
window: if it has not applied a segment that is pruned, it stops and has to be seeded again.

Without the flag the archive keeps everything. To prune by hand, remove old images (with their
`.segments` lists) and the log segments before them once you no longer need to restore that far
back; keep the newest image and everything after it. Then remove a page segment only when no
`.segments` list left in `DIR/<database>/` names it:

```bash
set -e
cd /archive/shop
ls pages/*.seg > /tmp/segments            # list the segments first,
ls ./*.segments > /dev/null                # (stop if there is no list at all)
cat ./*.segments | sort -u > /tmp/keep     # then read the lists
while read -r f; do
  grep -qxF "$(basename "$f" .seg)" /tmp/keep || rm "$f"
done < /tmp/segments
```

The order matters while the server runs: an image's list is written before any segment it names
reaches `pages/`, so a segment present when the listing was taken is already named by a list
read after it.

A restore moves the images of the history it cuts away into a `superseded-*` directory together
with their lists; their page segments stay in `pages/`, where the rule above removes them once no
kept list names them.

To restore, stop the server if the target database is live, make sure its directory holds no
log or image (a fresh `CREATE DATABASE`, or remove `btree.wal`, `btree.wal.ckpt` and
`btree.wal.pages` from `base/<db>/`), and run the server in restore mode:

```bash
nusadb-server --data-dir "$DATA_DIR" --wal-archive-dir /archive \
  --restore-database shop --restore-to-time 2026-09-26T10:30:00Z
```

The moment is RFC 3339 in UTC or milliseconds since the Unix epoch; `--restore-to-lsn N`
restores to a log position instead, and neither restores to the newest archived point. Every
commit at or before the target is kept, in commit order: the first commit stamped later ends the
replay, and a transaction without its commit inside that prefix never happened. The result is
sealed into a fresh image in the database directory; start the server normally to serve it.

The archive ends at the last checkpoint. To restore to a moment after it, pass the database's
current log as well (`--restore-live-log "$DATA_DIR/base/shop/btree.wal"`, copied from the
source first); the tail of that file is replayed after the archived segments. Issuing
`CHECKPOINT` before taking a copy of the archive gives it the freshest point.

The segments must join up: if one in the middle was pruned, or one is corrupt in the middle,
the restore refuses rather than replay across it, and so does a chain that ends before an
image that proves the history went on. A target log position the archive never reaches is
refused too; a target moment past the end of the archive succeeds with everything the archive
holds, and the log says where the history actually ended.

A restore also forks the archive at its target. The segments and images after that point
(including the segment that spans it) move into a `superseded-<moment>/` directory under the
archive, and the sealed image, numbered past everything the archive names, takes their place.
Serving the restored database with the same archive then continues one consistent history, and a
later restore into the part that was cut is refused because those records no longer exist on
this line. Points between the last image before the cut and the cut itself are on that moved
segment too, so they are refused after a fork; issue `CHECKPOINT` before a restore whose target
lies far behind the last checkpoint if you may want the moments just before it later. The
restored directory is built under a scratch name and renamed into place only after the fork,
and the fork itself is journaled in a `fork.pending` marker that the next restore or server
start finishes or discards, so an interrupted restore leaves nothing that could be served and
no half-forked archive; run it again and it lands on the same state. Every fork is also
recorded in the archive's `forks` file.

An archive belongs to one history. An engine refuses to open against an archive that already
names a position past its own log, which is what a database dropped and created again under the
same name would meet; `DROP DATABASE` therefore moves the database's archive aside as
`<name>.dropped-<moment>/` under the archive root (and `CREATE DATABASE` does the same with one
a partial drop left behind). To restore a dropped database, copy that directory under a separate
root where it is named after the database again, for example `/tmp/archive/shop/`, create the
database, and restore into its empty directory with `--wal-archive-dir /tmp/archive`. Then keep
serving it with that root as its archive, or move the server root's `<root>/shop/` aside before
switching back, so the recreated database's short history never mixes with the restored one.

Restore from a copy of the archive, or from one no server is writing into: a restore tidies the
archive it reads (scratch copies, unfinished forks), which would trip a checkpoint running into
it at the same moment. That checkpoint fails safely, leaving the image and the full log, but the
restore should not race it.

The whole chain of segments after the base image is read into memory during a restore, so keep
images frequent enough (the checkpoint worker's threshold) that the chain between them stays a
few hundred megabytes at most.

---

### Standby (log shipping)

A second server can follow a primary through the primary's checkpoint archive:

```bash
# primary
nusadb-server --data-dir /var/lib/nusadb --wal-archive-dir /srv/nusadb-archive \
  --checkpoint-threshold-bytes 16777216 --checkpoint-interval 5
# standby (a different data directory; the archive root is shared or replicated to it)
nusadb-server --data-dir /var/lib/nusadb-standby --standby-from /srv/nusadb-archive --listen 0.0.0.0:5679
```

On start the standby registers every database the primary archives, seeds each empty database
directory from the newest archived image, and from then on applies every log segment the
primary's checkpoints archive, in order, once. It serves reads on every database. A write
statement is refused with SQLSTATE `25006`, sequences do not advance, and `CREATE DATABASE` and
`DROP DATABASE` are refused. Between polls (`--standby-poll`, default 5 seconds) new
transactions are held for at most `--standby-max-pause` seconds so the running ones end before
a segment is applied; a transaction held open longer defers the segment to the next poll.

The standby lags the primary by the primary's checkpoint cadence: a segment reaches the archive
only when the primary checkpoints, so set `--checkpoint-threshold-bytes` and
`--checkpoint-interval` on the primary to the lag you can accept. The standby keeps what it has
applied in its own log under the primary's positions, so it survives a restart and continues
from where it was. If the primary is restored to an earlier point (which forks its archive) or
segments are pruned, the standby logs that the archive has moved past it and stops applying;
empty its database directories and start it again to seed afresh.

A standby's own log holds the primary's records at the primary's positions and nothing else, so
`--standby-from` cannot be combined with `--wal-archive-dir`. When the archive root is replicated to
the standby's host rather than shared, each segment must land atomically (copied under a scratch
name and renamed into place): a segment whose copy is still in progress is left alone until it is
complete. A transaction the primary's crash cut off, whose records its recovery kept without an
ending, is skipped by the standby the way the primary's own recovery skipped it.

To promote the standby, stop it and start it again without `--standby-from` (add a
`--wal-archive-dir` of its own if it should archive): it opens every database writable and
continues the primary's history from the last applied position. Point the old primary's
clients at it, and do not start the old primary against the same archive root again without
moving that archive aside, or the two histories would meet in one archive.

## Upgrades

**Upgrading.** Stop the server, back up the data directory (see
[Backup](#checkpoints-backup-and-restore)), replace the binary (or pull a newer image tag) and start
the server again. Recovery replays the log, so a clean restart keeps every committed transaction.

**Rows lost by an `UPDATE` that grew a row of a small table.** Earlier releases could lose rows
when an `UPDATE` grew one row of a table that still fit in one page to close to the page size: the
page split into three, and the rows of the first of them dropped out of every scan and lookup. This
release splits such a page correctly, but it does not repair a table in place, and what the first
start of the new release does with rows lost that way depends on the log. If a checkpoint has run
since the loss, the checkpoint image holds the table without those rows, and they stay lost;
restore them from a backup or from the application. If no checkpoint has run since, recovery
replays the logged writes with the corrected split and the rows come back. A row that comes back
is restored as it was, even when a row with the same key was inserted after the loss: the lost row
was not visible then, so no uniqueness check saw it, and a primary key or unique constraint can now
hold two rows with that key without anything reporting it. After the upgrade, check tables whose
rows grew to close to 8 KB for duplicate keys, for example
`SELECT id, count(*) FROM t GROUP BY id HAVING count(*) > 1`, and delete or merge the duplicates.

**`CREATE` on `public` in an existing database.** A database keeps the grants it was created with:
one an earlier release created, or that a trust-on-startup server created, lets every role create in
`public`, also after an upgrade and when the server now authenticates its users. Its `public` is
owned by `nusadb-root`, so the application user creates there only through that grant to every
role. To give such a database the rule a new one starts with, run as `nusadb-root` in each
database:

```sql
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
CREATE ROLE app LOGIN;                 -- unless app has a role in this database already
GRANT CREATE ON SCHEMA public TO app;  -- each role that creates tables there
```

`GRANT CREATE ON SCHEMA public TO PUBLIC` undoes the revoke. A database whose directory an earlier
release registered but that no session ever opened holds nothing yet, and is set up as a new one
when it is first opened.

**Views made by an earlier release.** A view now reads its body with its owner's privileges and
row-level security policies unless it is made `WITH (security_invoker = true)`, and reading any view
needs `SELECT` on the view. A view an earlier release made keeps reading with the role that reads it,
so an upgrade shows no reader more rows than before, but a role that read such a view only through
its grants on the tables now needs `SELECT` on the view as well (`GRANT SELECT ON v TO role`). To
move such a view to its owner's privileges, run `ALTER VIEW v RESET (security_invoker)` as its owner
(see [Views and privileges](sql-reference.md#views-and-privileges)).

**Column defaults that call `nextval`.** A column default that calls `nextval('s')`, also written
`nextval('s'::regclass)`, now gives each row that takes it a value of its own (see
[Column defaults that draw from a sequence](sql-reference.md#column-defaults-that-draw-from-a-sequence)).
Before, such a table was created, but every row that left the column out was refused with `0A000`.
A default declared from this release on is bound to its sequence when it is declared and stored
schema-qualified (`nextval('public.s')`), still as text, so the data format stays as it was;
`information_schema.columns.column_default` shows that qualified form. A table an earlier release
created with such a default takes rows after the upgrade with nothing to change. Its stored text
keeps the name as written: a qualified name is that schema's sequence, an unqualified one is the
sequence of that name in the table's own schema, else in `public`, and never one the writing
session's `search_path` or temporary schema finds. If that is not the sequence you meant, declare
the default again with `ALTER COLUMN ... SET DEFAULT`, which stores it bound. A role that leaves
the column out needs `USAGE` or `UPDATE` on the sequence, as for a `SERIAL` column. Statements that
were accepted and are now refused: declaring such a default when the sequence does not exist
(`42704`), declaring one whose sequence name is not a plain quoted string literal right inside the
call (optionally cast to `regclass`), one that names a temporary sequence from a table that is not
temporary, or one that also calls an advisory-lock function (`0A000`), and `DROP
SEQUENCE` on a sequence such a default is bound to (`2BP01`; `DROP SEQUENCE ... CASCADE` drops the
default instead, and is now accepted). `DROP SCHEMA ... CASCADE` now also drops a default of a
table outside the schema that is bound to one of the schema's sequences, instead of leaving a
default no row can take; a default bound to a sequence of another schema is left alone.

**Embedding the engine crates.** Code that links the Rust crates directly (rather than talking to
the server) should note two changes in the release that adds two-phase commit. The
`nusadb_core::Error` enum gains the variant `ObjectInUse` (SQLSTATE `55006`); the enum is not
marked non-exhaustive, so a `match` over it with no wildcard arm stops compiling until it handles
the new variant. The `StorageEngine` trait gains `prepare_transaction`, `commit_prepared`,
`rollback_prepared` and `list_prepared`, all with default implementations, so an implementation
of the trait keeps compiling unchanged.

Code that analyzes statements itself and runs them in a transaction should call
`StorageEngine::begin_statement` before analyzing each statement, as the server does. The engine
uses it to tell one statement's table lookups from the previous statement's; without it, a
`READ COMMITTED` transaction can get one extra `40001` on its first read of a table after another
session commits a change that rewrote the table or built an index on it. The trait also gains
`list_indexes_as_of`, `list_constraints_as_of`, `list_foreign_keys_as_of` and
`lookup_table_by_id_as_of`, with default implementations.

**Data format.** The files of a data directory are written in a numbered data format, and every
directory records which one:

| File | Holds |
| --- | --- |
| `global/format` | the cluster format: the `global/` and `base/<db>/` layout and the database catalog |
| `base/<db>/btree.wal.format` | the data format of that database: its log, checkpoint image, page segments, and page and row layouts (format 3 for an encrypted database; 4, or 5 when encrypted, once index names repeat across schemas; 6, or 7 when encrypted, once the database holds a table with a `json` column; 8, or 9 when encrypted, once it holds a type, a domain or a materialized view in a schema other than `public`) |
| `<archive>/<db>/format` | the data format of a `--wal-archive-dir` archive |

Each file also names the release that last wrote it, for example:

```text
nusadb data format 2
written by nusadb 0.1.0
```

On start-up the server checks the cluster format and the data format of every database before it
opens any database or records anything, and the engine checks again when a database opens. What
happens depends on how the recorded format compares with the one the release writes:

- **The same format.** The directory opens normally.
- **An older format.** The release upgrades it in place, one format at a time, when the database
  opens, and records each step as it completes, so an upgrade that is interrupted resumes where it
  stopped. Back up first: an upgraded directory cannot be opened by the older release again.
- **A newer format** (an older binary started on data a newer one wrote). The server refuses to
  start, names the format and the release that wrote it, and changes nothing. Start it with that
  release or a newer one. Downgrades are not supported; to go back, restore the backup taken before
  the upgrade.

A directory written before formats were recorded has no format files; it is format 1 and is stamped
the first time a release that records formats opens it.

Format 2 adds the log and checkpoint-image records of prepared transactions (two-phase commit).
**The first time a release that writes format 2 opens a database, it records format 2 in that
database's directory, whether or not two-phase commit is ever used. From then on a release that
reads only format 1 refuses the directory: there is no downgrade.** Back up the data directory
before the first start of such a release if you may need to go back. Nothing else on disk changes
in the upgrade.

Format 3 is format 2 with every file of the database encrypted (see
[Encryption at rest](#encryption-at-rest)). Only an encrypted database is recorded as format 3, and
a database is encrypted only when it is created, so an unencrypted database stays in format 2 and a
release that reads format 2 keeps opening it. A release that reads only format 2 refuses an
encrypted database by its format number, with nothing changed.

Formats 4 and 5 are formats 2 and 3 in a database where two schemas have held indexes of one name
(see **Index names per schema** below). Nothing in the files changes; the number keeps a
release that reads one list of index names per database from opening it.

Formats 6 and 7 are formats 4 and 5 in a database that holds a table with a `json` column. Such a
column may hold a value as the text it was given, in a form a release that reads only formats up to
5 would misread, so that release refuses the database by its number instead. A database is raised
to format 6 or 7 when a table with a `json` column is created in it or given one, and **the first
time this release opens a database that already holds such a table, before anything is written to
it**. A database without a `json` column keeps its format, and older releases keep opening it.

Nothing is rewritten in that upgrade. A `json` value written by an earlier release was stored
parsed, and reads back as it did before (keys sorted, white space normalized); a value written from
this release on reads back as the text it was given. `jsonb` columns do not change. To move a
database raised to format 6 or 7 back to an earlier release, export its tables with this release
(`COPY table TO STDOUT`) and load them into a fresh `--data-dir` started with the earlier release;
the `json` values then take that release's parsed form. An earlier release started on the raised
directory refuses it, naming the format, and changes nothing.

Formats 8 and 9 are formats 6 and 7 in a database that holds a type, a domain or a materialized view
in a schema other than `public`. The catalogs then file those objects by schema, and views,
policies, routines and triggers record the schema of each type they name. A release that reads only
formats up to 7 would read those catalogs as naming `public` objects only, and would resolve the
type names of views and policies, and with them their table names, through the search path of
whoever reads them; it refuses the database by its number instead. A database is raised to format 8
or 9 **before the first such object is created in it** (`CREATE TYPE app.mood`, `CREATE DOMAIN
app.pos`, `CREATE MATERIALIZED VIEW app.mv`, or an unqualified one whose current schema is not
`public`), and stays there even if that transaction rolls back. The raise is marked by an empty
catalog table, `nusadb_schema_type_names`, so a standby, a restored archive and an encrypted copy
take the same format. A database whose types, domains and materialized views are all in `public`
keeps its format, and older releases keep opening it. Nothing is rewritten. To move a database
raised to format 8 or 9 back to an earlier release, export its tables with this release (`COPY table
TO STDOUT`), create its schema in a fresh `--data-dir` started with the earlier release with those
types, domains and materialized views in `public`, and load the tables there. An earlier release
started on the raised directory refuses it, naming the format, and changes nothing.

**When the format changes.** A release that changes how anything on disk is written, in a way an
older release cannot read, raises the format number, and its release notes say so. Patch releases
(`0.1.x`, and `1.x.y` after 1.0) never change the format. Before 1.0 a minor release (`0.2.0`)
may; after 1.0 only a major release does. A new release always reads the formats of the releases
before it, upgrading them in place, unless its release notes name a format it no longer reads; such
a directory is then refused with a message saying so, and is moved by exporting it with a release
that reads it (`COPY table TO STDOUT`) and loading it into a fresh `--data-dir`.

**A role's own schema on the search path.** `"$user"` in `search_path`, which the default path
starts with, names the schema named after the current role, when one exists (see Session settings
in [the SQL reference](sql-reference.md#session-settings)). In a database that has a schema named
after a role, that role's unqualified names resolve in that schema first, and its unqualified
`CREATE` puts objects there, unless its session sets `search_path`. Before upgrading, compare the
schemas `information_schema.schemata` lists with your role names, and qualify such names, or set
`search_path`, where they should keep meaning `public`.

**Names in `DO` blocks and sequence calls.** A `DO` block resolves its unqualified names through
the `search_path` of the session that runs it, and its temporary tables first; so does an
unqualified sequence name in `nextval`, `currval` and `setval` in a statement. `public` is searched
last whatever the path names, so a name found in `public` keeps being found under the default path,
under any path that lists `public`, and under a path that leaves it out. What changes is where a
schema the session's path names ahead of `public` holds an object of the same name, or the session
has a temporary table of the name: the statement uses that object.

**Names in function and procedure bodies.** The body of a function or a procedure (a trigger
function's included) now resolves its unqualified names as they were when the routine was made,
never through the `search_path` or the temporary tables of the session that calls it, directly or
through a view, a policy, a materialized view or a trigger (see Routines and triggers in [the SQL
reference](sql-reference.md#routines-and-triggers)). A routine an earlier release made keeps no
record of its names: it resolves them as if made under the default path, `"$user", public`, with the
routine's owner as `"$user"`. Such a body keeps reading what it read when called under the default
path by its owner. What changes is a call from a role whose path, or whose own schema, reaches an
object of the same name ahead of the one the owner's path reaches, or that has a temporary table of
the name: the body no longer uses that object. A routine that relied on its caller's path, say to
read the table of each tenant's schema, can no longer do so, and a body cannot build a statement
from a schema name it is given either. Make one routine per tenant schema, each made under that
schema's path (`SET search_path = tenant_7`, then `CREATE FUNCTION tenant_7.report()`); or give each
tenant a view over its own tables; or run the work as a plain statement or a `DO` block, which is
the session's own text and still resolves through the session's path. `ALTER FUNCTION ... OWNER TO`
also gives a routine a record, through the default path read for its new owner.

A routine an earlier release made whose objects live in neither the owner's schema nor `public` (one
made under `app, public` that reads `appflags`, say) finds nothing under that name in its default
path when the database is first opened by this release. Each call then looks the name up in that
path again and fails with `42P01` while nothing answers it; a table another role makes in `public`
under the name is refused with `42501`, and only one that the routine's owner or a superuser owns is
read. One whose unqualified name resolves at that open to an object that neither its owner nor a
superuser owns keeps reading it and is listed in `information_schema.nusadb_routine_foreign_reads`
(see below). Re-create with `CREATE OR REPLACE`, under the path it is meant to use, every routine
and trigger in either case, and take the right to create in `public` away where the application
allows (`REVOKE CREATE ON SCHEMA public FROM PUBLIC`).

In that default path, `"$user"` is the owner's schema only when the owner, or a superuser, owns
it. A role with `CREATEDB` may make a schema of any free name, `nusadb-root` included, so a schema
called after a routine's owner that another role made is passed over, and the body reads what the
default schema holds. A routine made now keeps such a schema out of its record too. A NusaScript
body and a procedure's statements now bind the tables they read when the routine is made, as a SQL
function's body does, so a routine replaced or given a new owner on this release fails once such
a table is dropped, rather than reading a table of the name in another schema of its path. A
temporary table is never bound. The type names of a body and of a trigger's action are bound the
same way: a cast to `lvl` keeps meaning the `lvl` it meant when the routine or the trigger was made,
not one a caller's path, or a schema ahead of it on the kept path, holds since.

The record is kept in a column of the routine's catalog row that the release before this one does
not read, so the data format does not change and that release opens the directory unchanged. A
record that binds a type outside `public` raises the database to format 8 or 9 before it is written,
as a view or a policy naming such a type does; the type it names had raised it already. The release
before this one resolves every routine's names as it always did, through the caller's path. A
routine it makes or replaces has no record, and this release then resolves its names through the
default path read for its owner.

**Names in trigger actions.** A trigger's action statement (one that is not `EXECUTE FUNCTION`) now
resolves its unqualified names as they were when the trigger was made, never through the
`search_path` or the temporary tables of the session whose write fires it. A trigger an earlier
release made keeps no record: its action resolves its names as if made under the default path,
`"$user", public`, with the owner of the trigger's table as `"$user"` when that owner, or a
superuser, owns the schema of its name, as for routines. A writer whose own schema or temporary
table held a table of the name the action writes, `audit` say, used to have the action
write that table; it now writes the table the default path finds for the table's owner. A trigger
whose action relied on the writer's path should qualify its names, or be made again under the path
it needs (`CREATE OR REPLACE TRIGGER`). As for routines, the record is kept after the columns the
release before this one reads, so the data format does not change; a trigger that release makes,
replaces or renames loses the record and resolves through the default path read for its table's
owner.

**Names that hold a dot.** Owner and grant records name an object `schema.name` (a view, function
or procedure of `public` by its name alone), so this release refuses a dot in a new schema name and
in the name of a new plain view, function or procedure of `public` (`42602`). A database an
earlier release made may hold such names. Each open of the database reads them once, logs each at
`WARN`, and treats as a superuser's alone every object under a record one of them can share: an
object of a schema whose name holds a dot, a view, function or procedure of `public` whose name
holds one, and any object whose record names the same key (the table `"app.w"` of `public` and
`w` of a schema `"public.app"`; the view `"public.t"` and the table `t` of `public`; the function
`"app.f"()` of `public` and `f()` of a schema `app`). Other roles hold no privilege on them and
own none of them (`42501`: no read or write of such a table, no call of such a routine, no `ALTER`,
`DROP`, `GRANT` or `COMMENT` on any of them), see none of them in `information_schema`, and cannot
create an object under such a record. Nothing on disk changes, so the release before this one
opens the directory unchanged. To list them, as `nusadb-root` in each database:

```sql
SELECT 'schema' AS kind, schema_name AS name FROM information_schema.schemata
 WHERE schema_name LIKE '%.%'
UNION ALL SELECT 'view', name FROM nusadb_views WHERE name LIKE '%.%'
UNION ALL SELECT 'routine', routine_name FROM information_schema.routines
 WHERE routine_schema = 'public' AND routine_name LIKE '%.%';
```

A view outside `public` is stored as `schema.view`, so `nusadb_views` lists it too; it is not
affected unless the part after its schema's name holds a dot. The server log names each affected
object exactly when it opens the database.

To end it, a superuser moves the objects out (`CREATE TABLE app_w AS SELECT * FROM
"public.app".w`, then `DROP SCHEMA "public.app" CASCADE`; `ALTER VIEW "app.v" RENAME TO app_v`;
`DROP VIEW "public.t"`; a function made again under another name and the dotted one dropped),
restarts the server, and gives each object back to its owner, whose records were not carried over
(`ALTER TABLE "app.w" OWNER TO bob`, then the grants again). An object renamed out of such a record
reads as `nusadb-root`'s until then.

**Column defaults outside `public`.** Earlier releases stored the default of a column
added with `ALTER TABLE schema.table ADD COLUMN ... DEFAULT ...` under the bare table name, so an
insert into `schema.table` left the column `NULL`, and a table of the same name in `public` with a
column of that name used the default instead. The first time a newer release opens such a
database, it moves each of these defaults to its table, in one transaction, and logs each move at
`WARN`: the stored entry names no schema, so a default left behind by a `schema.table` that was
later dropped and re-created is attached to the new table too, and the log line says how to check
and remove it. When `public` holds a table of that name with that column too, or several schemas
do, the entry may be either table's, so it is left in place and logged at `WARN` with the default
and the candidate schemas. Decide which table owns it, then run, for example:

```sql
ALTER TABLE app.e ALTER COLUMN flag SET DEFAULT 99;   -- on the table that owns it
ALTER TABLE public.e ALTER COLUMN flag DROP DEFAULT;  -- if public.e should not have it
```

The repair runs once per database; `information_schema.columns` shows the defaults each table has.
The server prints log lines only for the levels `RUST_LOG` enables, so start it with, for example,
`RUST_LOG=info` (or `RUST_LOG=warn`) to see these messages.

**Database owners.** This release records who owns each database: the role that ran
`CREATE DATABASE`, kept in the file `owner` in the database's directory and listed by
`SELECT name, owner FROM nusadb_databases`. A database that an earlier release created, the default
database of a data directory an earlier release made among them, has no recorded owner (`owner` is
NULL). Only a superuser may drop such a database or run `ALTER DATABASE` on it, until a superuser
gives it an owner; the role must be a role of the database the session is connected to:

```sql
-- as nusadb-root, connected to any database where the role app exists
ALTER DATABASE shop OWNER TO app;
SELECT name, owner FROM nusadb_databases WHERE owner IS NULL;   -- the ones still without one
```

Scripts and tools that create or drop databases as a role that is not a superuser now need that
role to hold `CREATEDB` (`CREATE ROLE app LOGIN CREATEDB`, or `ALTER ROLE app CREATEDB`) and, to
drop or alter a database, to own it; until then they are refused with `42501`. The same holds for
first-start scripts in `/docker-entrypoint-initdb.d`, which run as `NUSADB_USER`: a container whose
`NUSADB_USER` has no role stops at a script that creates a database or runs `CHECKPOINT`, so
provision it with `NUSADB_USER=nusadb-root` and create the application's role in the script.
`CHECKPOINT` is refused to a role that is not a superuser. A backup taken by `--backup-dir` and a copy made by
`--encrypt-from` keep each database's owner. A data directory written by this release opens with
the release before it, which ignores the `owner` files; a database dropped there loses its file
with its directory, and one created there has none, so back on this release it has no owner until
a superuser gives it one.

**Superuser memberships.** Only a superuser may now grant, revoke, alter or drop a superuser role,
the bootstrap superuser `nusadb-root` included, or a role that belongs to one. A membership in such
a role that a non-superuser granted under an earlier release stays, with what it gives its member.
Roles are kept per database, so connect to each database in turn as a superuser, list every
membership through which a role reaches a superuser role, and revoke the ones that are not meant:

```sql
WITH RECURSIVE reach(name) AS (
    SELECT name FROM nusadb_roles WHERE superuser
    UNION
    SELECT m.member FROM nusadb_role_members m JOIN reach r ON m.role = r.name
)
SELECT role, member, admin FROM nusadb_role_members
WHERE role IN (SELECT name FROM reach)
ORDER BY role, member;

REVOKE "nusadb-root" FROM app;   -- for each row that should not be there
```

A role that owns a database can no longer be dropped (`2BP01`); give the database to another role
with `ALTER DATABASE ... OWNER TO` first.

**Privileges and policies of dropped roles.** `DROP ROLE` is now refused (`2BP01`) while the role
holds or has granted a privilege, on a table or a column or any other object, or a row-level security
policy names it; the message lists them, and the
[SQL reference](sql-reference.md#access-control) shows the `REVOKE` and `ALTER POLICY`
statements that clear them. Earlier releases removed a dropped role's table-wide grants and kept
its column grants and its place in policies, and could keep a grant or an owner given to a role
while it was being dropped. Rows that name a role no longer there are listed, connected to each
database in turn, by:

```sql
SELECT role, what, target FROM (
    SELECT grantee AS role, 'holds' AS what, kind || ' ' || object AS target FROM nusadb_privileges
    UNION ALL SELECT grantor, 'granted', kind || ' ' || object FROM nusadb_privileges
    UNION ALL SELECT grantee, 'holds', 'COLUMN ' || object || '.' || "column"
        FROM nusadb_column_privileges
    UNION ALL SELECT grantor, 'granted', 'COLUMN ' || object || '.' || "column"
        FROM nusadb_column_privileges
    UNION ALL SELECT owner, 'owns', kind || ' ' || object FROM nusadb_owners
    UNION ALL SELECT unnest(string_to_array(roles, ',')), 'policy',
        name || ' ON ' || schema || '.' || "table" FROM nusadb_policies
) AS named
WHERE role NOT IN (SELECT name FROM nusadb_roles) AND role NOT IN ('public', 'nusadb-root')
ORDER BY role, what, target;
```

Rows that `holds` (grants still held under the name) are removed when a role of that name is
created, or renamed to that name, so a new role starts without them. The others stay: grants made
under the name (`granted`), objects owned under it (`owns`) and policies naming it (`policy`). A
login with no role of its own owns what it creates and is the grantor of what it grants, under its
login name, so those rows can belong to a login still in use, and a role created later under that
name with `CREATE ROLE` takes them over; that is how an application login is given a role of its
own. `ALTER ROLE ... RENAME TO` that name is refused (`2BP01`, for a superuser too) while such a
row names it on an object that exists, so renaming an existing role never takes them over. For a
name that is no such login, give the objects to another role with `ALTER ... OWNER TO`, revoke the
grants it made from the roles that hold them, and take the name out of the policies with `ALTER
POLICY ... TO` (or drop the policy) before a role of that name is created or another role is
renamed to it. The `policy` part of the query splits each list at its commas; a role an earlier
release created with a comma in its name is listed in parts.

**Object owners from earlier releases.** Releases before owner records for views, materialized
views, sequences, functions, procedures, types and domains created those objects without an owner;
tables and schemas always had one. Such an object reads as owned by the bootstrap superuser, so the
role that created it can no longer replace, alter or drop it. A superuser gives it back:

```sql
ALTER VIEW v OWNER TO app;
ALTER FUNCTION f OWNER TO app;
ALTER SEQUENCE s OWNER TO app;
ALTER TABLE t OWNER TO app;      -- the table's owner may run this too; it takes the table's
                                 -- SERIAL and identity sequences along
```

An earlier release also let a default-schema view whose own name holds a dot (`"app.v"`) exist next
to the table `v` of schema `app`. Both are filed under one owner key, which belongs to the table, so
such a view has no owner of its own and reads as the bootstrap superuser's: only a superuser may
replace it, comment on it or drop it, its drop leaves the table's owner and grants alone, and its
owner cannot be changed (`0A000`). The grants under that key still reach both, so a role granted
`SELECT` on the table reads the view too. Drop the view and create it again under a name of its own.

**Grants passed on through a role's grant option.** This release records such a grant as given by
the role whose option was used, so revoking that role's option with `CASCADE` removes the grant and
`RESTRICT` refuses while it exists. Earlier releases recorded the member who made the grant as its
grantor instead. Those rows are kept as they are, and a `REVOKE` of a role's privilege or of its
grant option (`GRANT OPTION FOR`) also reaches every grant on the object whose recorded grantor
belongs to that role (every role belongs to `PUBLIC`) and is left with no right to grant: it is
neither the object's owner, a role inheriting the owner's role nor a superuser, and holds no grant
option for the privilege on that object that rests on anything but the revoked one (see
[Privileges](sql-reference.md) for the rule). `CASCADE` then removes those grants and `RESTRICT`
refuses, as for a grant this release recorded. A grantor that belongs to several roles holding the
option counts as dependent on each of them, so revoking any one of those options with `CASCADE`
removes its grant when the grantor has no other option left to rest on; this can only take away
more than the grantor's own role would have, never less. To see such rows, list the grants in
`nusadb_privileges` whose grantor is not the owner and holds no grantable row of its own for the
same object and privilege.

**Incrementally maintained materialized views.** Earlier releases recorded the table such a view
follows by its bare name, so a write to any table of that name, in another schema or a session's
temporary one, changed the view. This release records the table itself. The first time it opens a
database it records each view the earlier release made, when its definition names the table with
its schema or a single table carries the name, and logs each at `INFO`. A view whose name is carried
by tables in several schemas, or whose table is gone, is no longer maintained: the log names it at
`WARN`, it keeps its rows, `REFRESH MATERIALIZED VIEW` brings it up to date, and creating it again
`WITH (incremental = true)` maintains it again. Opened again with the earlier release, a view keeps
being maintained there as that release maintains it, except one this release created over a table
outside the default schema and one this release stopped maintaining, which wait for `REFRESH`.

**Refreshing materialized views.** `REFRESH MATERIALIZED VIEW` now runs the view's body on behalf
of its owner: `CURRENT_USER` in the body, and in the policies of a table with row-level security
the body reads, is the owner, where earlier releases used the role that ran `REFRESH`. A view this
release creates records the tables and views its body named, and its `REFRESH` reads those only;
once one of them is dropped, `REFRESH` is refused (`42P01`) where earlier releases read whatever
relation then carried the name. Earlier releases recorded neither these relations nor the
`search_path` a view was created under, and resolved the body again through the default schema at
each `REFRESH`, so a view created over a table of another schema could not be refreshed. As this
release opens a database, before any session, it records the relations of each view an earlier
release made that has no record yet, resolving its body as that release's `REFRESH` did, through the
default schema. A relation found there, or named in the body with its schema, is the view's when it
is a view, or a table created before the view, and when no other relation that existed as the view
was made carries the name in another schema. Each view recorded this way is logged at `INFO`. From
then on its `REFRESH` reads those relations and no other, whatever is created later. A view whose
body names a relation the default schema does not hold (a table of another schema the creator
reached through its `search_path`, say, which that release could not refresh either), a table
created after the view, or a name that relations of several schemas carry, keeps its rows but is not
refreshed (`55000`); the log names it at `WARN` with the name in question. Drop it and create it
again, with the `search_path` it was meant to read through, to refresh it.

**Dropping what a materialized view reads.** Earlier releases let a table, view or materialized
view be dropped while a materialized view read it; the next `REFRESH` then failed, or read whatever
relation took the name later. Now such a drop is refused (`2BP01`, naming the materialized views)
unless it says `CASCADE`, which drops those materialized views too, and the ones that read them in
turn. `DROP SCHEMA ... CASCADE` drops the materialized views that read the schema's relations, and
`DROP TABLE` of a partitioned table is refused when a materialized view reads one of its partitions,
at any depth. A drop and the creation of a materialized view over what it drops, or over any of the
materialized views it drops with `CASCADE`, never both commit: while one of them runs, the other is
refused with `40001` and can be retried, and so are two drops that would drop the same materialized
view. This holds for the views an earlier release made once the database has recorded what they
read as it opens. An application that drops and creates again a table under a materialized view (a reload,
say) drops the view first, or uses `CASCADE` and creates the view again afterwards.
`ALTER MATERIALIZED VIEW ... RENAME TO` is new; a materialized view renamed with `ALTER TABLE ...
RENAME TO`, which earlier releases accepted but left unable to refresh, now keeps refreshing under
its new name. `CREATE OR REPLACE MATERIALIZED VIEW` now refuses a body that reads the view itself,
directly or through other views (`42P17`); earlier releases accepted one through another
materialized view. A pair an earlier release made that way is recorded as the database opens with
the view replaced last reading the other, which is not refreshed (`55000`); `DROP MATERIALIZED VIEW
... CASCADE` of that other one drops both.

`DROP TABLE` on a materialized view is now refused (`42809`, naming `DROP MATERIALIZED VIEW`).
Earlier releases dropped its backing table and left its definition under the name, which then could
be neither created again (`42P07`) nor dropped. A name left so, also by an earlier release's `ALTER
TABLE ... RENAME TO` of a materialized view, is freed with `DROP MATERIALIZED VIEW name`, run by a
superuser; a backing table an earlier release renamed stays, as a table of its new name with the
view's rows.

**Incremental maintenance that is no longer exact.** Earlier releases kept maintaining an
incrementally maintained view after row-level security was enabled on its base table, without
applying the policies, and after another table came to inherit from its base table, without the
rows written to that table. Now the view is no longer maintained in either case: it keeps its rows,
a `WARNING` names it, writes go on, and `REFRESH MATERIALIZED VIEW` brings it up to date. A view an
earlier release left in that state is no longer maintained either: one whose base table has a child
from the first open (named in a `WARN` line), one under row-level security from the first write to
its base table. `CREATE MATERIALIZED VIEW ... WITH (incremental = true)` over a table whose
row-level security applies to the creator is now refused (`0A000`), also when every policy reads
only the row; create it without `incremental` and refresh it.

**Function bodies in incremental maintenance.** As an incrementally maintained view is kept up to
date, the body of a function its definition calls now resolves its names through the `search_path`
the view was made under, not through the path of the session writing the base table, so it holds
what its owner's `REFRESH` gives under that path. (From the release that keeps each routine's names
with it, the body resolves them as they were when the function was made instead; see **Names in
function and procedure bodies**.) A view whose maintenance depended on the writer's
path may hold rows written before the upgrade that differ from that; `REFRESH MATERIALIZED VIEW`
brings them in line. The data directory is unchanged, and an earlier release opening it again
maintains such a view as it did before.

**What `information_schema` lists to a role.** The `information_schema` views now list an object
to a role that is not a superuser only when it owns the object (itself or through a role it is a
member of) or holds a privilege on it, a grant to `PUBLIC` included: `tables`, `columns`, `views`,
`routines`, `schemata`, `statistics`, the constraint views and `nusadb_comments` listed every
object to every role before. A view's query, a routine's body and a table's CHECK clauses are shown
to the owner only, and `schemata.schema_owner` names each schema's owner where it named
`nusadb-root`. [Introspection](sql-reference.md#introspection) gives the rule of each view. Nothing
needs to be run on upgrade; a tool that reads these views as a role other than the owner of the
objects it looks for needs a privilege on them, or a superuser login.

**Indexes of constraints.** `DROP INDEX` now refuses the index of a primary key, unique, foreign
key or exclusion constraint with `2BP01`, naming the constraint to drop instead. Releases up to
0.1.0-beta.20 dropped such an index and kept the constraint, and `DROP TABLE` of that table then
failed with `XX000`. This release opens such a data directory, keeps enforcing those constraints,
and drops those tables and constraints. [Constraints without their
index](sql-reference.md#constraints-without-their-index) gives the query that lists them, the
`REINDEX` that builds their indexes again and reports the ones the query cannot list, and how to
remove a key two rows hold; a directory repaired that way still opens with 0.1.0-beta.20.

**Index names per schema.** An index now takes its name in the schema of its table, so two schemas
may each hold an index of one name; earlier releases kept one list of index names for the whole
database and refused the second. A data directory of an earlier release opens unchanged, and one
this release wrote opens with the release before it as long as no index name repeats across
schemas. The first time an index takes a name another schema's index holds (`CREATE INDEX ix ON
app.t` beside `public.ix`, or two tables of one name in two schemas each given an index of the
default name), the database's data format goes from 2 to 4 (from 3 to 5 when it is encrypted),
before the index is made. An index on a temporary table does not count, in either order: the
column list and the indexes of a temporary table are never logged, so no other release ever reads
them. Its other catalog rows are logged and checkpointed like those of any table: its owner and
grants, its comment, its column defaults (which carry the column's name), its policies and
triggers, and the sequence of a `SERIAL` column. They are removed when the session ends, or, after
a crash, when the database next opens. Its rows and index entries can be copied into checkpoint
segments, the WAL archive, backups and restored directories, and those copies stay there after the
table is gone, where nothing reads them. Do not rely on temporary tables to keep data or names out
of backups. An earlier release reads one list of index names and would reach a table
through the other schema's index, so it refuses a database in format 4 or 5 by its number, with
nothing changed. The format stays raised after the indexes are dropped. To keep the option of going
back, back up the data directory first, or keep index names apart across schemas; this query, run
as `nusadb-root` in each database, lists names that repeat among the indexes that count:

```sql
SELECT name, count(*) FROM nusadb_indexes
WHERE schema NOT LIKE 'nusadb_temp_%'
GROUP BY name HAVING count(*) > 1;
```

**Vector indexes outside the default schema.** Earlier releases recorded a `USING hnsw` index by the
bare name of its table, so an index on `app.docs` was taken for one on `public.docs`. This release
records the schema too. An index recorded by an earlier release is read as an index on the table of
that name in the default schema. Opened again with the earlier release, an
index this release made on a table of another schema is not used there (searches scan exactly, with
the same results) and is not dropped with its table; drop it by name with `DROP INDEX`.

A sequence from such a release stays usable by every role, so tables drawing from it keep
accepting rows: `USAGE`, `SELECT` and `UPDATE` are granted to `PUBLIC` until revoked. The first time
this release opens a database it records which sequences those are, every sequence the database
holds without an owner (standalone sequences of releases before 0.1.0-beta.11 included), and logs
how many at `WARN`; a sequence created afterwards starts with no grants. Should the record fail to
be written, the server logs an `ERROR`, keeps every sequence without an owner to superusers, and
tries again on the next session. To close one, run `REVOKE USAGE, SELECT, UPDATE
ON SEQUENCE s FROM PUBLIC` and grant what each role needs. Once its table or the sequence itself
has an owner (`ALTER ... OWNER TO` above), the `PUBLIC` grants stay as ordinary grants that the
owner may revoke; until then only a superuser may. A role inserting into a `SERIAL` column needs
`USAGE` on its sequence once `PUBLIC` no longer has it, while a `GENERATED ... AS IDENTITY` column
created by this release needs none. A data directory written by this release opens with the release
before it. That release does not know the owner rows of views, materialized views, sequences,
functions, procedures, types and domains, so dropping one of those there leaves its owner and grants
behind: an object created under the same name on that release reads, back on this one, as owned by
the dropped object's owner and carries its grants. After such a round trip, a superuser gives each
re-created object its owner with `ALTER ... OWNER TO` and checks its grants in `nusadb_privileges`.
A sequence created on that release under a new name has no owner either. When this release opens
the database again it records it with the earlier release's sequences and logs it at `WARN`, so
every role keeps using it as it could there, provided that release lists its sequences in the
sequence catalog (0.1.0-beta.11 and later) or a `SERIAL` or identity column draws from it. A
standalone sequence created by a release before 0.1.0-beta.11 is not in any catalog. This release
keeps it with its value, usable by superusers only, and names it at `WARN` each time the database
opens, also one whose name starts like a temporary schema's (`"nusadb_temp_5.s"`). There is one
exception: when this release stopped while a session was creating a sequence in its temporary
schema, and a release before 0.1.0-beta.11, run on the database before this one opened it again,
created a standalone sequence under exactly that sequence's name
(`nusadb_temp_<n>.<table>_<column>_seq`), the next open of this release drops it as the leftover of
that creation (see the temporary tables below). A view,
function, procedure, type or domain created there reads as the bootstrap superuser's. A superuser
gives each its owner, which for a sequence is also how its creator gets it back:

```sql
ALTER SEQUENCE made_on_old OWNER TO app;
REVOKE USAGE, SELECT, UPDATE ON SEQUENCE made_on_old FROM PUBLIC;   -- then grant what is needed
```

A sequence whose `CREATE SEQUENCE` (or `CREATE TABLE` with a `SERIAL` or identity column) had not
committed when the server stopped can come back after the restart, because the engine logs a
sequence's creation outside its transaction. One a session was creating in its temporary schema is
dropped as the database opens (see the temporary tables below). Any other has no owner and no
catalog lists it, so it is handled like the standalone sequences above: it is never dropped
automatically, it is usable by superusers only, the log names it at `WARN` each time the database
opens, and its name stays taken.
A `SERIAL` or identity column created later picks a free name of its own, while `CREATE SEQUENCE`
under that name reports that it exists. A superuser who knows the sequence is not wanted removes
it, or gives it an owner if it is:

```sql
DROP SEQUENCE leftover_seq;
ALTER SEQUENCE leftover_seq OWNER TO app;
```

**Policies `TO PUBLIC`.** Up to 0.1.0-beta.25 a row-level security policy written `TO PUBLIC`
was stored with `public` in its role list and matched no role. From 0.1.0-beta.26 such a policy
applies to every role, as a policy without `TO` does: a permissive one now grants its rows to
every role that may read the table, and a restrictive one narrows what every role sees. To list
them before upgrading, so a policy meant for one role can be given that role first:

```sql
SELECT schema, "table", name, roles FROM nusadb_policies WHERE roles LIKE '%public%';
ALTER POLICY p ON t TO app;
```

**Grant options held by `PUBLIC`.** Earlier releases accepted `GRANT ... TO PUBLIC WITH GRANT
OPTION`; this release refuses it (`0LP01`) but keeps the rows such a grant left. Every role belongs
to `PUBLIC`, so while such an option stands every role may grant the privilege on. When the owner (or
a superuser) gave it, it rests on the owner's right, and a role whose own option is revoked keeps the
grants it made through it. When another role gave it, it rests on that role's own option, like any
grant that role made: revoking that option with `CASCADE` removes the option of `PUBLIC` and every
grant that rested on it, and `RESTRICT` refuses while there is one. To see these rows and remove one
that is not wanted:

```sql
SELECT object, privilege, grantor FROM nusadb_privileges
 WHERE grantee = 'public' AND grantable;
REVOKE GRANT OPTION FOR SELECT ON t FROM PUBLIC CASCADE;  -- PUBLIC keeps SELECT itself
```

**Schemas named under `nusadb_`.** Earlier releases let a role allowed to create schemas name one
`nusadb_temp_<n>`, like the schema a session keeps its temporary tables in, or give it any other
name starting with `nusadb_`. Such a name is now kept for the system (`42939`). An existing schema
of that kind is left as it is, with its tables and rows, and the server names it in a `WARN` line
each time the database opens. One named like a temporary schema is never used as a session's
temporary schema (a session whose number would give it that name takes another), and no object can
be created in it any more, though its tables stay readable and writable; move them to a schema of
another name and drop it:

```sql
CREATE SCHEMA app_scratch;
CREATE TABLE app_scratch.orders AS SELECT * FROM nusadb_temp_7.orders;
DROP SCHEMA nusadb_temp_7 CASCADE;
```

Do not open a directory that still holds such a schema with 0.1.0-beta.17 or an earlier release
again. When a session of those releases ends, it drops the schema named `nusadb_temp_<n>` after its
own session number, with everything in it, whether a session made that schema or a user did. Move
the tables out first, as above, if the directory may ever go back to an earlier release.

**Sequences named under `nusadb_`.** Earlier releases let any role allowed to create in a schema
create a sequence named `nusadb_...`. Only a superuser may now (`42501` for any other role), as for
a table or a view. A sequence that exists keeps working for every role granted it, and
`CREATE SEQUENCE IF NOT EXISTS` of its name is skipped with a notice, as for any existing name.

**Temporary tables of other sessions.** Earlier releases let a second session of the same role, or a
superuser, read and change another session's temporary tables by naming its `nusadb_temp_<n>`
schema. This release refuses that; a superuser may still drop or rename them, grant or comment on
them, as on any object (see the temporary tables part of the SQL reference). It also
refuses two things earlier releases accepted: a foreign key from a temporary table to a permanent
one (`42P16`), and a temporary partition of a permanent table (`42809`). Temporary tables do not
outlive their session, so nothing on disk changes; an application that made either of these must
use a permanent table, or temporary tables on both sides.

When the server stops without ending its sessions (a crash, `SIGKILL`), the catalog entries kept
for their temporary tables (owners and grants, comments, column defaults and the sequences of their
`SERIAL` columns, vector index declarations, triggers and the like) are cleared the next time the
database opens, and each temporary schema cleared is logged at `INFO`. A session records its
temporary schema when it makes it, and only the entries of that schema's own objects are cleared.
Those of a table, view or sequence that exists in another schema stay, even when its schema's name
starts like the temporary one (earlier releases accepted a schema named `nusadb_temp_<n>.x`).

Before a session creates a sequence in its temporary schema (the sequence of a `SERIAL` or identity
column, say), it notes the schema and the sequence in the catalog `nusadb_temp_sequences`, in a
transaction of its own that commits first. When the server stopped before the creation committed,
the next open drops the sequence a note names, provided no catalog shows that anything committed
it since: an owner, a schema it is filed in, a row in `nusadb_sequences`, a column default drawing
from it. It is dropped also when the rest of its schema's entries are kept (see below), and each
one dropped without a schema it went with is logged at `INFO`. A note names the sequence by its
schema and name alone, and every open of this release deletes the notes it read, so a sequence is
dropped only under a name a note gives. That name is the noted creation's own unless, before this
release opened the database again, a release before 0.1.0-beta.11 (which records no sequence in any
catalog) created a standalone sequence under exactly it: that sequence is dropped in its place. A
sequence under any other name is never dropped as the database opens. Apart from these, a restart
removes no object,
nor its owner, grants, column defaults, or inheritance and partition links. Two cases are left as
they are, and no later session is given the schema's name, so none finds what is left there:

- A table, view or sequence of the default schema is named like an object of that temporary schema
  (`"nusadb_temp_5.s"`), or a view or sequence with no record of its schema, which no session
  noted creating there, is: one that an earlier release made (a release before 0.1.0-beta.11
  records no sequence anywhere, so one it creates under that schema's name after the server
  stopped is such a sequence, unless it takes exactly the name a note gives, as above). The server
  logs a `WARN` naming the schema and those objects, and they keep working as before.
- The entries carry no record of their schema being a session's temporary one, because a build
  before this one, which recorded none, left them. The server logs an `INFO` line naming the schema
  each time the database opens.

**Sequences and schemas.** `information_schema.sequences` and `information_schema.views` report
each object under the schema it was created in and its name there; earlier releases reported every
one under `public`, with a sequence of another schema named `schema.name`. The sequence of a
`SERIAL` or identity column that an earlier release made for a table outside the default schema is
the exception: that release recorded no schema for it, so it is still listed under `public` with
its key as its name (`public | app.t_id_seq` for `app.t`), even after `ALTER SEQUENCE`. It works as
before; only the listing differs. `DROP SEQUENCE` of the
sequence a `SERIAL` or identity column draws from is refused with `2BP01`, where earlier releases
dropped it and left the column failing every insert; the sequence goes with its table. A
`CREATE SCHEMA` of a schema another transaction has not finished creating fails with `40001`
instead of `42P06`.

**Function catalogs from 0.1.0-beta.28.** `nusadb_functions` gains the columns `volatility` and
`strict`, and `information_schema.routines` the columns `is_deterministic`, `is_null_call` and
`security_type`; a function an earlier release made shows the attributes it was stored with. A
function declared `RETURNS trigger` is now stored with the return type `TRIGGER`, which an earlier
release reads as the `TEXT` it stored before, so a data directory stays readable by it. One an
earlier release made is listed as `TRIGGER` when a trigger runs it or its body returns `NEW` or
`OLD`. `nusadb_dependencies` names a view, materialized view or domain by its schema and its bare
name; rows an earlier release wrote are shown that way without being rewritten, and the release
before this one reads the new rows (it records a view outside `public` again as the database
opens).

**Privileges, policies, sessions and settings from 0.1.0-beta.28.**
`information_schema.table_privileges` and `column_privileges` now list the privileges an owner
holds on its tables and views without a grant (grantor and grantee the owner, `is_grantable`
`YES`), to the owner, a role that inherits its privileges and a superuser; a tool that read an
empty list for an owner as "no privileges" sees them now. `CREATE POLICY` and `ALTER POLICY ... TO`
refuse a role that does not exist with `42704`, as `GRANT` does; earlier releases stored the name,
and such a policy keeps opening and working as before (the name matches no session), so nothing
needs doing before the upgrade, though `ALTER POLICY ... TO` with existing roles tidies it. A
schema script that recreates such a policy, for example one a tool wrote out from
`nusadb_policies` before the upgrade, still names the missing role, and its `CREATE POLICY` now
fails with `42704` when the script is run: create the role first, or change the script to name
roles that exist. A script that ran `CREATE POLICY ... TO current_user` is refused now: earlier
releases stored the word, which matched no role. `SET client_encoding`,
`SET DateStyle` and `SET standard_conforming_strings` to a value the engine does not carry out
(`LATIN1`, `German`, `off`) are now refused with `0A000` where earlier releases stored and echoed
the value while behaving as before; the values the engine does use (`UTF8`, `ISO, MDY`, `on`) are
accepted in any spelling. `SHOW IntervalStyle`, `bytea_output` and `max_identifier_length` answer
instead of `42704`. `nusadb_terminate_session(pid)` is new. None of the changes in this paragraph
changes the data format.

**Constraint names from 0.1.0-beta.28.** A `PRIMARY KEY` or `UNIQUE` constraint made without a name
in a schema other than `public` is now named after the bare table name (`orders_pkey` in schema
`app`, where earlier releases named it `app.orders_pkey`). Constraints made by earlier releases keep
their names and keep working under them; nothing is renamed. Because the name is an index name, a
table in another schema with the same name as a table in `public` now gives its key the same index
name, and the first time that happens the data format is raised from 2 to 4 (3 to 5 when encrypted)
as described in **Index names per schema** above. 0.1.0-beta.25 and later read those formats;
releases before it refuse the directory.

**`json` columns from 0.1.0-beta.28.** A `json` column keeps the text it is given, and a database
that holds a table with a `json` column is raised to data format 6 (7 when encrypted) the first
time this release opens it, before anything is written to it (see **Data format** above). Back up
the data directory first if you may need to go back: earlier releases refuse the raised directory,
and the way back is `COPY ... TO` with this release and a load into a fresh directory of the
earlier one. A server that stops during that first open, before the format is raised, has written
nothing an earlier release would misread, and the next open raises it. Nothing is rewritten:
values written before the upgrade keep reading back as they did.

**Dropping what policies, triggers and routines read.** Earlier releases let a table, view,
sequence, type, function or schema be dropped while a row-level security policy of another table, a
trigger or a routine still read it by name, and an object made later under that name, by any role
allowed to make it, was then what the definition read. This release refuses such a drop (`2BP01`)
or, for policies and triggers under `CASCADE`, drops them with it (see [Policies, triggers and
routines that read what is
dropped](sql-reference.md#policies-triggers-and-routines-that-read-what-is-dropped)). A routine is
never dropped by `CASCADE`, so a migration script that drops and re-creates a table a function reads
now fails at the drop: drop the function first and create it again after the table, or use `CREATE
OR REPLACE FUNCTION` with a body that no longer reads the table. A script that creates objects in
the order they depend on each other (tables first, then the routines, views and policies over them)
and drops them in the reverse order is not affected. The refusal names what holds up a drop. To look
ahead, run as a superuser (the columns are `NULL` for an object another role owns) and search
`routine_definition` of `information_schema.routines`, `action_statement` and `action_condition` of
`information_schema.triggers`, and the expressions of `information_schema.nusadb_policies` for the
name.

A function that a row-level security policy, a view or a trigger calls no longer reads the
temporary tables of the session it runs for, unless that session runs as the function's owner or as
a superuser: it reads only a temporary table the same call made (see Routines and triggers in [the
SQL reference](sql-reference.md#routines-and-triggers)). A function the session calls directly, a
procedure, and a routine such a body calls in turn read the session's temporary tables as before.

A routine and a trigger action made by this release keep the owner of each schema they name, and
pass over a schema of that name that another role made since or was given since (see Routines and
triggers in [the SQL reference](sql-reference.md#routines-and-triggers)). Run
`ALTER FUNCTION ... OWNER TO` with its current owner, or `CREATE OR REPLACE`, to note the owners as
they are now after `ALTER SCHEMA ... OWNER TO` gives a schema that routines of other roles read to
an ordinary role.

The first time this release opens a database an earlier release wrote, as a primary, it records what
each routine and trigger action reads and the owners of the schemas named, as `CREATE` does now (see
[Routines and triggers an earlier release
made](sql-reference.md#routines-and-triggers-an-earlier-release-made)). What their names find then
is bound and kept, whoever owns it. A name that finds nothing then, such as one of a table dropped
before the upgrade, is looked up at each call, which reads an object the routine's owner or a
superuser owns, whoever owns its schema; a call that finds any other object fails with `42501`,
until that object is dropped or the routine is replaced once the object it should read exists. One
whose text cannot be read is left frozen: it is named in the log at `WARN`, listed in
`information_schema.nusadb_frozen_routines`, and its calls fail with `42601` until it is replaced
with `CREATE OR REPLACE`. Routines and triggers whose unqualified names find objects of other roles
at that moment keep reading them; the log counts them in one `WARN` line and
`information_schema.nusadb_routine_foreign_reads` lists them. An object another role made under such
a name before the upgrade is read too, so review that list after the upgrade. Upgrading leaves this
exposure in place for routines made before it; a routine made or replaced after it is never bound to
another role's object that way. The records are kept in the column the release before this one does
not read, so the data format does not change.

A policy an earlier release left reading a table or schema that no longer exists is found at the
same open, named in the log at `WARN`, and from then on grants no row and lets no row through. That
is recorded in a new catalog, `nusadb_dangling_policies`, which the release before this one does not
read: opened with that release again, such a policy reads whatever has been made under the name
since, as it did there. Before going back, drop or redefine the policies the log named.

The views, materialized views, policies, trigger `WHEN` conditions and column defaults an earlier
release made are read again at the same open, under the bindings recorded for them and the path they
were made under, and each sequence they call by a constant name is noted as that sequence, so that
dropping it, or its schema, is refused while they read it (see [Views, sequences, domains,
schemas, databases](sql-reference.md#views-sequences-domains-schemas-databases)). A definition
that names, by its name alone, a sequence that neither its owner (the owner of the table, for a
policy or a default) nor a superuser owns keeps reading it; the log names each in a `WARN` line
(`view app.v reads the sequence app.ids, which mallory owns, not the owner of the view; it is
listed in information_schema.nusadb_routine_foreign_reads`) and that listing shows it with the
type `VIEW`, `MATERIALIZED VIEW`, `POLICY` or `COLUMN DEFAULT`. A sequence name such a definition
computes is looked up at each use, as before. The notes, and the transaction that made each
sequence, are kept in rows and catalogs the release before this one does not read, so the data
format does not change.

Opened with that release again, the database is protected only as that release protects it: those
definitions read their sequences by name, as they did there, and nothing stops a noted sequence
being dropped and made again under its name, by any role that may create there. When this release
opens the database again, a definition whose noted sequence is gone fails with `42P01`, unless the
new sequence was given the same id after a checkpoint and a restart, which this release cannot then
tell from the one noted. A definition, a trigger condition, a function or a procedure that release
made, replaced, renamed or changed is noted again as it reads then, and the log names it in a `WARN`
line (`view app.v was made or changed by an earlier release since this release noted the sequences
it reads; it now reads the sequence public.ids`), with that sequence listed in
`information_schema.nusadb_routine_foreign_reads` when neither the owner of the definition nor a
superuser owns it. Notes and records that release left behind for definitions and sequences it
dropped are removed at the same open. A function, a procedure or a trigger's action function that
release left unchanged keeps the record this release made of it, which names the sequences it reads
but does not tell one apart from a sequence made again under the same name: when another role drops
such a sequence and makes it again while that release runs, the routine reads the new one back on
this release, and no line is logged for it. After going back and forth between releases, review the
`WARN` lines and that listing, and the routines and trigger functions that read sequences of roles
or schemas other than their owner's.

If the routines cannot be recorded or the policies searched as the database opens, the database is
not opened, the error is logged, and the next open tries again. To get at the data of a database
that keeps failing so, start the server with `--skip-upgrade-checks`: both steps are skipped for
that run, every routine and trigger an earlier release made then fails with `55000` when called or
fired, and a policy over a dropped object is not frozen, so it reads whatever has been made under
the name since. While the flag is set only superusers may connect: any other role is refused with
`57P03`, so no one else makes an object under a name an unchecked routine reads, which the next open
without the flag would then record as trusted. Use it only to dump the data or to drop or replace
what fails, then start the server without it. A standby does neither step itself: it takes the
primary's records through the log, so upgrade the primary first; until then its routines and
triggers made by an earlier release fail with `55000`.

A `CREATE POLICY`, `CREATE FUNCTION`, `CREATE PROCEDURE` or `CREATE TRIGGER` now holds the schemas,
tables and views it reads until its transaction ends, so it fails with `40001` while another
transaction drops or alters one of them, as `CREATE VIEW` already did; a `CREATE INDEX` or
`TRUNCATE` of such a table also fails with `40001` while that definition is not yet committed. Retry
it.

A new name may no longer hold a control character, such as a NUL or a line break (`42602`): one
written anywhere in a `CREATE` statement, after `RENAME ... TO`, or after `ADD` in an `ALTER`
statement is refused. An object an earlier release let have such a name can still be read,
written, copied, renamed and dropped by that name; a definition that names it (a view over it, say)
is refused until it is renamed.

**Going back to the release before this one.** That release ignores the records this one keeps, so
on it every routine and trigger resolves its names through the caller's path again, frozen ones
included, and the bindings calls recorded here are not used, and a table dropped and made again
under the name there is read by them once this release opens the directory again, since their
records only name the schema. Before going back, replace or drop the routines and triggers listed in
`information_schema.nusadb_frozen_routines`, and while on that release do not drop a table, view or
schema a routine or trigger reads; if one was dropped and made again there, replace the routines and
triggers that read it after coming back to this release. A role renamed there is not renamed in
those records, which note the owner of each schema a routine or trigger reads by the role's name:
once back on this release, the routines and triggers that read a schema the renamed role owns fail
as if the schema had been given to another role (`42P01`, or `42883` for a function of it), until
each is replaced with `CREATE OR REPLACE` or the role is renamed back.

**Types, domains and materialized views outside `public`.** A type, a domain or a materialized view
can be created in any schema, and an unqualified `CREATE TYPE`, `CREATE DOMAIN` or
`CREATE MATERIALIZED VIEW` makes it in the current schema, which for a role with a schema of its
own name is that schema rather than `public`. The first such object outside `public` raises the
database to data format 8 (9 when encrypted), before it is made (see **Data format** above), and
releases up to 0.1.0-beta.28 then refuse the directory. Back up the data directory before creating
one if you may need to go back. Write `public.mood` to keep making them in `public`.

`json_build_object`, `json_build_array`, `json_object`, `row_to_json`, `to_json`, `json_agg`,
`json_object_agg` and `json_strip_nulls` now write another layout (see the SQL reference), and a
value read as `json`, whether cast or a string literal resolved to `json` (for example inside
`COALESCE`, `CASE`, `GREATEST` or `LEAST`), keeps its spelling. An expression over `json` may
therefore give another value for a row an earlier release wrote than it gave then.

The first open records every index an earlier release built whose key expression or partial-index
predicate touches `json` or `jsonb` in any way: a value of either type anywhere in it, any `json` or
`jsonb` function or operator, or a user-defined function. The rule is broad on purpose so that no
affected index is missed, so it also records common indexes whose keys did not change, such as
`UNIQUE ((data ->> 'id'))` over a `jsonb` column. It is the same record kept for old indexes over
`CHAR` columns, and the server log says how many there are. Until a recorded index is rebuilt,
queries do not use it, and a unique one is checked against the table's rows: every statement that
writes to its table reads the whole table once, so an insert into a table of 10 million rows reads
10 million rows. Results and uniqueness stay right, but writes to such tables become very slow. Run
`REINDEX DATABASE` (or `REINDEX INDEX` on the indexes concerned, or `REINDEX TABLE`) right after the
first open of this release, before taking writes; a rebuilt index works as any other index. An index
on plain columns, `json` and `jsonb` columns included, with no predicate over `json`, is not
recorded. A data directory with no `json` column is not raised to the new format, so an earlier
release can still open it after this one did. Opening it with an earlier release and then with this
one again is not supported: the record is taken once and marked as taken, so an index the earlier
release built or rebuilt in between is not recorded at the second upgrade, and it may miss rows or
let a duplicate in. If that happened, run `REINDEX DATABASE` after the second upgrade.

A table partitioned on an expression that touches `json` is named in the server log at the first
open. Rows an earlier release routed stay where they are, and every query on the parent finds them
(a partition key that is an expression is never pruned). A new row, and an old row whenever any of
its columns is updated, is routed by the value its key gives now: when no partition accepts it and
there is no default partition, the statement fails with `23514`; with a default partition the row
goes there; under `RANGE` it may go to another range than the rows it was written beside, and under
`HASH` to another partition. To get out of this, create a new table with bounds in the new layout
and copy the rows into it (`INSERT INTO new_t SELECT * FROM t`), then drop the old one, or move the
rows of each affected key into the partition you want yourself.

A stored generated column computed by an expression that touches `json` keeps, in rows an earlier
release wrote, the value that release computed until the row is written again, so a unique index on
it no longer compares those rows with new ones. Such tables are named in the server log at the first
open; `UPDATE t SET c = c`, with `c` any column that is not generated, recomputes them. A
materialized view holding such values keeps the old layout until `REFRESH MATERIALIZED VIEW`, and an
incremental one should be refreshed once after the upgrade so that the rows it maintains match.

`json_array_elements` and `json_array_elements_text` of a value that is not an array now raise
`22023` instead of returning no rows, and text that is not JSON is refused with "invalid input
syntax for type json" (still `22P02`). A `json` field of a composite value is still written as the
`jsonb` value it spells, as earlier releases wrote it.

Reading a `json` value as `jsonb` now parses its text each time, where it used to read stored
canonical text. Comparing `json` values (`=`, `DISTINCT`, `GROUP BY`, `ORDER BY`), `CAST(j AS
jsonb)` and operators only `jsonb` has (`@>`, `?`, `||`, ...) applied to a `json` column cost more.
Measured over 200,000 documents of about 130 bytes on a laptop running on battery: `WHERE j = ...`
went from 0.03 s to 0.55 s, `SELECT DISTINCT j` from 0.06 s to 0.52 s, `CAST(j AS jsonb)` from
0.07 s to 0.53 s, and a `jsonb` operator on a `json` column from 0.34 s to 0.88 s. The `json`
operators and functions got 3 to 14 times faster, inserting into a `json` column about 1.6 times
faster, and `jsonb` did not change. Keep documents you compare, group or search with the `jsonb`
operators in a `jsonb` column (`ALTER TABLE ... ALTER COLUMN ... TYPE jsonb`), and use `json` for
documents whose exact text matters.

A database directory written by the removed `lsm` engine is refused the same way rather than
misread; migrate it by exporting from the last release that shipped that engine and reloading into
a fresh `--data-dir`.
