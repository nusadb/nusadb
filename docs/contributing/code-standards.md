# Code standards

Formatting, lints, documentation, error text and commit messages. The checks CI runs are listed in
[`CONTRIBUTING.md`](../../CONTRIBUTING.md); this guide explains the settings behind them.

## Toolchain

`rust-toolchain.toml` pins Rust 1.95.0 (edition 2024) with `rustfmt`, `clippy` and `rust-src`.
`rustup` picks it up automatically inside the repository. Do not change the pin in a feature pull
request; a toolchain bump is its own change.

## The checks

These are the Rust checks CI runs, in its lint job and its test job (on Linux, macOS and Windows).
The lint job also runs `bash .github/scripts/test-release-scripts.sh`, and a third job builds the
container image and smoke-tests it:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo test --workspace --no-fail-fast
```

`.cargo/config.toml` has shorter aliases for the same things: `cargo fmt-check`, `cargo lint`,
`cargo ck` (`check --workspace --all-targets`), `cargo test-all` (`test --workspace
--all-targets`), and `cargo test-core`, `test-storage`, `test-wal`, `test-btree`, `test-sql` and
`test-wire` for one crate. `cargo docs` builds the documentation and opens it. `cargo audit` is an
alias for `cargo deny check`, so it needs `cargo-deny` installed, not the separate audit tool.

The test suite runs on three operating systems because file handling (renames over open files,
file locks, directory syncs) differs between them. If your change touches files, think about
Windows even if you do not run it.

## Formatting

`rustfmt.toml` sets `max_width = 100`, four-space indentation, Unix newlines, field-init and `?`
shorthand, sorted imports and modules, and trailing commas after match blocks. Options that only
work on nightly are deliberately left out so that `cargo fmt` gives the same result on the pinned
stable toolchain. Run `cargo fmt --all` before you commit. `.editorconfig` covers the files rustfmt
does not: UTF-8, LF, a final newline, no trailing whitespace, two-space indentation in Markdown,
YAML and TOML.

## Lints

Lint levels are set once, in `[workspace.lints]` of the root `Cargo.toml`, and every crate opts in
with `[lints] workspace = true`.

Clippy's `all`, `pedantic` and `nursery` groups are on as warnings. On top of them:

| Lint | Level |
| --- | --- |
| `unwrap_used`, `unimplemented` | deny |
| `expect_used`, `panic`, `todo`, `indexing_slicing` | warn |
| `module_name_repetitions`, `missing_errors_doc`, `must_use_candidate`, `similar_names`, `cast_possible_truncation` | allow |

From rustc: `unsafe_op_in_unsafe_fn` is denied; `missing_docs`, `missing_debug_implementations`,
`unreachable_pub`, `trivial_casts` and `trivial_numeric_casts` warn.

CI passes `-D warnings`, so in practice every warning fails the build. A warning level means a lint
may be allowed locally with a reason; a deny level means it may not appear at all.

`clippy.toml` sets the cognitive complexity threshold to 15 and the type complexity threshold to
250, and lets tests use `unwrap`, `expect`, `panic` and indexing freely. That allowance covers
`#[cfg(test)]` code and `#[test]` functions only. A file under `tests/` is a separate crate whose
helper functions are neither, so it starts with an explicit allow:

```rust
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test: a panic is the assertion"
)]
```

When you have to allow a lint in production code, put the `#[allow]` on the smallest item that
needs it and always give a `reason = "..."`. The workspace has a few hundred of these and almost
all carry a reason. The older module-level `wildcard_imports` allows in the SQL crate and a few
`indexing_slicing` allows in older storage code do not; a new allow without a reason will be
questioned in review.

`clippy.toml` also lists `doc-valid-idents` (`NusaDB`, `NusaScript`, `MVCC` and a few more) so the
`doc_markdown` lint does not demand backticks around the project's own names. Names of other
database products are deliberately not on that list: they do not belong in this code base's
comments or docs. Describe a technique by its generic name instead.

## Documentation in code

`missing_docs` is on, and the docs build runs with `-D warnings`, so every public item needs a doc
comment and every intra-doc link must resolve. Good docs here share a few traits:

- A module starts with `//!` saying what it is for and what it deliberately does not do. Several of
  the best ones in the tree (`nusadb-btree/src/wal.rs`, `nusadb-sql/src/retry.rs`) explain why the
  design is the way it is, which is what a later reader needs.
- A function's comment states its contract: what it requires, what it guarantees, which errors it
  returns and when. Describe the code that exists, not what it might become.
- A comment that explains an invariant names the test that pins it.
- Doc comments do not carry issue numbers, tracker ids or personal notes. Say what the code does
  and why.

When a comment and the code disagree, the code is right and the comment is a bug. Fix it in the same
change.

## Errors and SQLSTATEs

Error messages start in lower case, have no trailing full stop, and say what was refused and why,
naming the object (`table not found: orders`). A message that reports a limit names the limit and
the flag or setting that raises it.

Every error a client can see has a five-character SQLSTATE. Clients branch on the class (the first
two characters), so the class must be right; the full list is in the
[SQL reference](../sql-reference.md#error-codes) and in section 14 of the
[wire protocol](../wire-protocol.md). Storage errors get theirs from `nusadb_core::Error::sqlstate`.
The exceptions are three that `nusadb-sql/src/error.rs` reclassifies when they reach the SQL layer:
`OutOfMemory` as `53200`, a disk-full I/O error as `53100` and `IndexExists` as `42P07`. That file
also maps the SQL layer's own errors.

Two tests in `crates/nusadb-wire/tests/test_docs_match_code.rs` read the documentation and the
source and compare them both ways: every SQLSTATE class the code can emit must be documented, and
every command tag the wire sends must be listed in the protocol document. If you add a class or a
tag, update `docs/wire-protocol.md` in the same change. Run them with:

```bash
cargo test -p nusadb-wire --test test_docs_match_code
```

## Dependencies

Versions are declared once in `[workspace.dependencies]` and crates refer to them with
`{ workspace = true }`. The exceptions are the server's platform crates (`libc` on Unix,
`windows-sys` on Windows) in its target-specific sections, and `nusadb-btree`'s dev-dependency on
itself, which turns on its fault points. `deny.toml` denies wildcard versions, unknown registries
and git sources, allows only a list of permissive licences, and bans `openssl` and `native-tls`
(TLS is `rustls` only) and the broken hash crates. A new dependency needs a reason in the pull
request: what it does, why the standard library or an existing dependency will not do, and that
its licence is on the list. If `cargo-deny` is installed, `cargo deny check` runs the same policy
locally.

## Commits and pull requests

Keep one concern per pull request, and keep each commit buildable. `CONTRIBUTING.md` describes the
Conventional Commits prefixes (`feat:`, `fix:`, `docs:` and so on); much of the history uses a
plain sentence instead. Either way, the subject is a short imperative sentence about the behaviour
("Refuse role renames that would take over rows under the new name"), and every commit has a full
body: problem, cause, change, compatibility, tests and the issue, as laid out in
[From issue to commit](workflow.md#the-message). Do not put tracker ids or codenames in commit
messages, code or docs.

Fill in the pull request template: which layer and crates the change touches, and the checklist.
