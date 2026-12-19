# Project structure

Where things live, where new things go, and what to call them. For what each crate is responsible
for, see the crate map in [`ARCHITECTURE.md`](../../ARCHITECTURE.md); for why the crates depend on
each other the way they do, see [architecture](architecture.md).

## The repository

```text
Cargo.toml            workspace members, shared dependency versions, lint levels, profiles
Cargo.lock            committed; the server and shell are binaries
rust-toolchain.toml   pins Rust 1.95.0 with rustfmt and clippy
.cargo/config.toml    cargo aliases and per-target compiler flags
rustfmt.toml          formatter settings
clippy.toml           lint thresholds and the in-test allowances
deny.toml             licence, ban and advisory policy for cargo-deny
.github/              CI workflow, release workflow and its scripts, issue and PR templates
crates/               one directory per crate
docs/                 user documentation, plus these contributor guides
```

Container build files and the entrypoint script sit at the root as well; the release workflow
builds the published image from them.

## Inside a crate

Every crate follows the same shape (`nusadb-server` is a binary only, so its crate docs open
`src/main.rs`):

```text
crates/nusadb-<name>/
  Cargo.toml          [lints] workspace = true, dependencies from [workspace.dependencies] (with
                      a few exceptions, see code standards)
  src/lib.rs          crate docs (//!), module list, the public re-exports
  src/<module>.rs     or src/<module>/mod.rs with submodules
  tests/              integration tests, one binary per file
  benches/            benchmarks, mostly criterion, each declared as [[bench]] with harness = false
```

`src/lib.rs` starts with a module comment that says which layer the crate is and what it owns.
Read it before you add anything to a crate; several of them also explain what the crate
deliberately does not do.

## Where a test goes

The convention, from `CONTRIBUTING.md`, is a file per source module in the crate's `tests/`
directory, named `test_<module>.rs`: `src/frame.rs` is tested by `tests/test_frame.rs`. These are
integration tests, so they see only the public API, and they need a crate-level
`#![allow(clippy::unwrap_used, ..., reason = "...")]` because the in-test lint allowances in
`clippy.toml` cover only the `#[test]` functions of a separate test crate, not the helpers beside
them.

A test that has to see private internals (a node codec, a checksum, a split) stays in the module as
`#[cfg(test)] mod tests`. Large inline suites live in a sibling `tests.rs` that the module includes
with `#[cfg(test)] mod tests;`, as `nusadb-sql/src/parser/tests.rs` and
`nusadb-sql/src/analyzer/tests.rs` do. Do not make an item `pub` just so a test can reach it.

Not every file follows the `test_<module>` name. The end-to-end crate names its files by behaviour
(`rls_security_barrier.rs`, `role_rename.rs`), and some engine tests are named for the scenario
they pin (`test_wal_midlog_corruption.rs`). When a test is about a behaviour that spans modules,
name it for the behaviour.

| What you are testing | Where it goes |
| --- | --- |
| a private function, codec or invariant | `#[cfg(test)] mod tests` in the module |
| a crate's public API | `crates/<crate>/tests/test_<module>.rs` |
| SQL results and errors | a `.slt` file under `crates/nusadb-e2e/tests/slt/` (see [testing](testing.md#the-slt-corpus)) |
| several sessions, the wire, restarts, catalogs | a behaviour-named file in `crates/nusadb-e2e/tests/` |
| engine recovery, concurrency, fail-stop | `crates/nusadb-btree/tests/` |
| a helper used by tests in more than one crate | `crates/nusadb-test-utils` (keep it small) |
| data written by an earlier release | `tests/fixtures/` of the crate whose test opens it |

The `.slt` corpus is grouped by area in numbered directories: `p1_ddl`, `p2_dml`, `p3_filter`,
`p4_join_agg`, `p5_advanced`, `p6_setops`, `p7_subquery`, `p8_cte`, `p9_window`, `p10_types`,
`p11_views`, `p11_vector`, `p12_txn`, `p13_functions` and `p14_tpch`. Put a new file in the
directory for its area; do not start a new directory for one file.

## Where code goes

| Adding | Put it in |
| --- | --- |
| a type or trait two layers both need | `nusadb-core` |
| anything about pages, rows, MVCC, locks, the log, checkpoints | `nusadb-btree` |
| log framing, CRC, compression, group commit | `nusadb-wal` |
| SQL syntax, name resolution, types, plans, execution, privileges, row-level security | `nusadb-sql` |
| message encoding, the connection state machine, authentication, TLS | `nusadb-wire` |
| server flags, per-database wiring, background workers, backup commands | `nusadb-server` |
| shell behaviour | `nusadb-cli` |
| client library behaviour shared by the drivers | `nusadb-libnusa` (C entry points in `nusadb-capi`) |
| a decision that changes a boundary or a format | a decision record in `ARCHITECTURE.md` |

Language drivers are not in this repository; they live in their own repositories and build on the
protocol and on `nusadb-libnusa`.

## Module size

Some files are very large. `nusadb-btree/src/engine.rs` is over twelve thousand lines, and parts of
the executor are not far behind. Do not take that as the style to follow. When you add a cohesive
piece of behaviour, give it its own submodule, the way `nusadb-btree/src/engine/prepared.rs` holds
two-phase commit and `engine/uncommitted.rs` holds uncommitted DDL state. Keep moves and behaviour
changes in separate commits, so a reviewer can check a move by confirming nothing else changed.

## A new crate

Add a crate only when there is a layer or a dependency boundary to enforce; a large module is not
reason enough. A new crate needs:

- an entry in `members` and, if another crate will depend on it, one in
  `[workspace.dependencies]` (path plus explicit version, since `deny.toml` denies wildcard
  versions);
- `[lints] workspace = true` in its `Cargo.toml`;
- a `//!` crate comment naming its layer and responsibility;
- a row in the crate map in `ARCHITECTURE.md` and in the graph in [architecture](architecture.md).

## Names

Crates are `nusadb-<name>` and their library names `nusadb_<name>`. Rust items follow the usual
conventions (types `UpperCamelCase`, functions and modules `snake_case`, constants
`SCREAMING_SNAKE_CASE`). Engine-specific objects that SQL can see use the `nusadb_` prefix:
catalogs such as `nusadb_sessions`, functions such as `nusadb_cancel_session`, and
`information_schema.nusadb_policies`. Environment variables use `NUSADB_` (`NUSADB_DISABLE_SIMD`,
`NUSADB_ENCRYPTION_KEY_FILE`). Files that belong to a database's log are named after it:
`btree.wal`, `btree.wal.ckpt`, `btree.wal.pages/`, `btree.wal.format`, `btree.wal.key`,
`btree.wal.lock`, `btree.wal.spill`. The `engine` and `owner` markers beside them, and the cluster
files under `global/`, are the exceptions.
