# NusaDB Database Management System

NusaDB is a relational database engine written from scratch in Rust. It runs on a single node and
handles both transactional and analytical queries.

What it has today:

- MVCC transactions with Serializable Snapshot Isolation, plus all four standard isolation levels,
  savepoints, and rollback
- a clustered B-link/B+tree storage engine: 8 KB pages held in memory, rows in the leaves keyed by
  an engine-minted row id, and no-wait row locks
- write-ahead logging with crash recovery (CRC32 per record, lz4-compressed) and checkpoints: a
  background worker folds the log into a fresh image as it grows, restart loads the last image and
  replays only the log after it, and a copy of the image is a consistent backup
- a cost-based SQL engine (parser on top of `sqlparser-rs`, analyzer, planner with histogram/MCV
  statistics and predicate/projection pushdown, and a vectorized executor with spill-to-disk for
  sorts and hash joins)
- window functions, recursive CTEs, subqueries, set operations, `MERGE`, views and materialized
  views, sequences, triggers, SQL functions and procedures, cursors, `LISTEN`/`NOTIFY`, full-text
  search, and a type system covering numeric (exact base-10 `NUMERIC`), temporal, JSON, arrays,
  ranges, network, bit strings, geometry, XML, enums, composites and vectors with an HNSW index
- roles, `GRANT`/`REVOKE` down to the column, and row-level security policies
- a binary wire protocol over TCP with TLS (`rustls`) and SCRAM-SHA-256, both simple and
  extended (prepared-statement) queries, and `COPY`; drivers for Python, Node.js, Go, Rust, Ruby,
  PHP, Java and .NET

The documentation lives in [`docs/`](docs/README.md): [getting started](docs/getting-started.md),
the [SQL reference](docs/sql-reference.md), [transactions](docs/transactions.md),
[deployment](docs/deployment.md) and the [wire protocol](docs/wire-protocol.md). The same pages
are published at [nusadb.com](https://nusadb.com/docs/).

One design choice worth calling out: the same engine code runs on real disk in production and
against an in-memory simulation with fault injection in the tests. That means a concurrency or
crash-recovery bug can be replayed from a single seed. Alongside it there's a SQLLogicTest corpus,
isolation and crash-recovery suites, and fuzz targets.

Status: pre-1.0 (`0.1.0`). The engine, transactions, SQL, and the wire protocol all work, but the
APIs and the on-disk format may still change before 1.0. Every data directory records its format, so
a newer release upgrades an older directory in place and an older release refuses one it cannot
read (see [Upgrades](docs/deployment.md#upgrades)).

## Build

You need the Rust toolchain pinned in `rust-toolchain.toml` (Rust 1.95.0, edition 2024).

```bash
cargo build --workspace          # or: cargo ck   (alias: cargo check)
cargo test  --workspace          # or: cargo test-all
```

Project aliases are defined in `.cargo/config.toml`.

## Run

```bash
# Start the durable server (creates --data-dir if absent)
cargo run -p nusadb-server -- --listen 127.0.0.1:5678 --data-dir ./data

# Connect with the interactive shell
cargo run -p nusadb-cli -- --host 127.0.0.1:5678
```

## Docker

Prebuilt server images are published to Docker Hub as
[`nusadb/nusadb`](https://hub.docker.com/r/nusadb/nusadb) for linux/amd64 and linux/arm64. The
release workflow builds them from this repository's [`Dockerfile`](Dockerfile) when a version is
tagged, and publishes them only after each architecture passed a smoke test, both before and
after it was pushed. Every release is tagged with its version: a pre-release (`X.Y.Z-beta.N`) also
with `latest`, and a stable release (`X.Y.Z`) also with `X.Y` and `latest`. Those two only move
forward: a release does not take `latest` when a newer version is already tagged, nor `X.Y` when
a newer stable release of that series is, and there is no `X.Y` tag before the series' first
stable release. Use `latest` to track the newest release, or pin a version tag (`0.1.0-beta.19`,
for example) for a reproducible deployment. To build the same image yourself, run
`docker build -t nusadb:local .` from the repository root.

```bash
# Start the server; the volume keeps the database across container restarts
docker run -d --name nusadb \
  -p 5678:5678 \
  -v nusadb-data:/var/lib/nusadb \
  nusadb/nusadb:latest

# Connect with the interactive shell shipped in the same image
docker exec -it nusadb nusadb-cli
```

The image keeps its durable state in `/var/lib/nusadb`, so mount a volume there or the database
dies with the container. Setting both `NUSADB_USER` and `NUSADB_PASSWORD` makes the server require
SCRAM-SHA-256 for that user; with neither set it runs trust-on-startup — any client accepted, no
password — which is fine for local work only. SQL files mounted into `/docker-entrypoint-initdb.d`
run once, on the first startup against an empty data directory.

```bash
docker run -d --name nusadb \
  -p 5678:5678 \
  -v nusadb-data:/var/lib/nusadb \
  -v ./init:/docker-entrypoint-initdb.d:ro \
  -e NUSADB_USER=nusadb-root \
  -e NUSADB_PASSWORD=change-me \
  -e RUST_LOG=info \
  nusadb/nusadb:latest
```

Server flags go after the image name (`... nusadb/nusadb:latest --metrics-listen 0.0.0.0:9100`).
See [`docs/deployment.md`](docs/deployment.md) for the full flag reference, TLS, and metrics.

## Architecture

NusaDB is organized as seven layers: client, protocol, SQL engine, transactions, storage, WAL, and
physical storage. The crates form a strictly layered graph where `nusadb-core` is depended on by
everything and no inner crate imports an outer one. See [`ARCHITECTURE.md`](ARCHITECTURE.md) for the
crate map and design decisions.

## Contributing

Correctness matters a lot for a database, so the contribution bar is higher than a typical
application. See [`CONTRIBUTING.md`](CONTRIBUTING.md) for the rules and the review checklist.

## License

See [`LICENSE`](LICENSE).
