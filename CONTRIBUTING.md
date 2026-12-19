# Contributing to NusaDB

Thanks for contributing. NusaDB is a database engine, so correctness matters more than in a typical
app and the contribution bar is a bit higher. Please read this before opening a PR.

How each part of the engine works, and how to change it safely, is in the
[contributor guides](docs/contributing/README.md).

## Getting started

```bash
# One-time setup
rustup show && rustup component add rustfmt clippy
# optional: cargo install cargo-deny

# Before every push, run the Rust checks CI runs:
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo test --workspace --no-fail-fast

# Not run by CI; if cargo-deny is installed:
cargo deny check all
```

Toolchain is pinned to **Rust 1.95.0, edition 2024** (`rust-toolchain.toml`). Don't bump it in a
feature PR.

## What gets a PR rejected

A handful of hard rules, mostly there to keep the engine testable and the layering honest:

- Respect the dependency direction. The crates form a layered graph (`server → wire → sql → core`,
  `server → btree → wal → core`); an inner crate must never import an outer one. Shared types go in
  `nusadb-core`. The full map is in [`ARCHITECTURE.md`](ARCHITECTURE.md).
- No async below L2. `tokio` is allowed only in `nusadb-wire`, `nusadb-server`, `nusadb-cli`, the
  client libraries `nusadb-libnusa` and `nusadb-capi`, and the end-to-end tests in `nusadb-e2e`.
  The storage, WAL, and transaction layers stay synchronous so a test can drive them step by step.
- No hidden I/O, time, or randomness in engine code. Take page I/O, time and randomness through
  `PageStore`, `Clock` and `Rng` (all from `nusadb-core`). Do not add new direct `std::fs`,
  `SystemTime`/`Instant` or `rand` calls to engine code; the existing exceptions are listed in
  [architecture](docs/contributing/architecture.md#time-randomness-and-files-in-engine-code).
- No `.unwrap()` or `unimplemented!()` in non-test code; they are `deny` clippy lints. Return a
  `Result` and use `?`.
- No third-party database protocol libraries. The wire protocol is NusaDB's own original format.

## Test placement convention

Tests go in a crate's `tests/` directory (a sibling of `src/`), one file per source module, named
`test_<module>.rs`: for example `src/frame.rs` in `nusadb-wire` is tested by `tests/test_frame.rs`.
These are integration tests: a separate crate that exercises only the public API, so they double as
a check that the public surface is actually usable. Put `#![allow(clippy::unwrap_used, ...)]` at the
top, since the in-test clippy carve-outs cover only the `#[test]` functions of a separate test
crate, not its helper functions.

The one exception is a true white-box unit test that has to reach a module's private internals:
`page.rs` checksum math, or a `btree` node split. Those stay inline as `#[cfg(test)] mod tests`. We
don't make internals `pub` just to move a test out, because loosening encapsulation on storage
internals is an integrity risk for a database. Anything that can be written against the public API
lives in `tests/`.

## Tests are part of the change, not a follow-up

- Logic change → tests in the crate's `tests/` directory (or inline only for private internals).
- New SQL behavior → a `.slt` file under `crates/nusadb-e2e/tests/slt/pN_*/`.
- Storage/WAL/txn change → it must survive deterministic simulation testing (DST); add a regression
  seed if DST found a bug.

Run a single test while iterating:

```bash
cargo test -p nusadb-btree --test test_fail_stop a_failed_row_change_stops_the_engine_and_a_restart_recovers
```

## Branching & pull requests

The whole path from an issue to a commit, with examples, is in
[From issue to commit](docs/contributing/workflow.md).

`master` is the stable, always-releasable trunk. Releases are tagged from it (`vX.Y.Z`, or
`vX.Y.Z-beta.N` for a pre-release), which triggers the release workflow: the container image, the
binaries and a draft GitHub Release. Don't commit directly to `master`.

For an external contribution:

1. Fork the repo and branch off `master`, naming the branch after its kind and issue number:
   `<kind>/#<issue>-<topic>`, e.g. `fix/#123-numeric-literal-rounding` (kinds: `feat`, `fix`, `docs`,
   `test`, `perf`, `refactor`, `chore`). Quote it in the shell because of the `#`.
2. Make focused commits (one concern per PR). Keep the branch rebased on the latest `master`.
3. Open a pull request against `master`. CI runs `fmt`, `clippy -D warnings`, the docs build, a test
   of the release scripts, the test suite on Linux, macOS and Windows, and a build and smoke test of
   the container image; all must be green.
4. A maintainer reviews and merges. Larger or architectural changes: open a discussion / issue first.

A commit subject is one short imperative sentence about the behaviour, at most 72 characters. A
Conventional Commits prefix (`feat:`, `fix:`, `docs:`, `chore:`, `test:`, `perf:`, `refactor:`) is
accepted but not required, and one pull request does not mix both styles.
Every commit has a full body (problem, cause, change, compatibility, tests, issue); see
[the message](docs/contributing/workflow.md#the-message).
Don't put internal tracker IDs or issue codenames in messages or code; describe the change itself.

Green `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and
`cargo test --workspace` are the minimum bar for review.

## Where things go

| Adding... | Put it in... |
|---|---|
| A type used by 3+ crates | `nusadb-core` |
| Layer-specific code | `nusadb-{that-layer}` |
| Cross-crate / end-to-end test | `crates/nusadb-e2e` |
| Architectural decision | `ARCHITECTURE.md` |

When in doubt about placement, see [`ARCHITECTURE.md`](ARCHITECTURE.md) or open a discussion.
