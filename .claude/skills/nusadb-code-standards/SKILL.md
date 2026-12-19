---
name: nusadb-code-standards
description: "Use when formatting, linting, documenting or writing commit messages for NusaDB, or when a clippy, rustfmt, rustdoc or cargo-deny check fails. Triggers: cargo fmt, clippy, -D warnings, lint level, allow with reason, missing_docs, doc comment, rustdoc, cargo-deny, deny.toml, licence, new dependency, error message wording, SQLSTATE, commit message, pull request template. NOT for where files go (use nusadb-project-structure) or design questions (use nusadb-clean-architecture or nusadb-rust-patterns)."
---

# Code standards

The source of truth is [`docs/contributing/code-standards.md`](../../../docs/contributing/code-standards.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Toolchain is pinned to Rust 1.95.0 (edition 2024). Do not change it in a feature change.
- Before pushing: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, and `cargo test --workspace --no-fail-fast` (while iterating, the tests of the crates you touch are enough).
- CI denies every warning. Allow a lint only on the smallest item, always with `reason = "..."`. Integration test files start with an explicit allow.
- Every public item has a doc comment that states its contract. Comments describe the code that exists and carry no tracker ids.
- Error messages start lower case, have no trailing full stop, name the object and, for a limit, the flag that raises it. The SQLSTATE class must tell the client what to do.
- A new SQLSTATE class or command tag needs a line in `docs/wire-protocol.md`; `cargo test -p nusadb-wire --test test_docs_match_code` enforces it.
- Dependencies are declared once in `[workspace.dependencies]` (the guide lists the few exceptions); a new one needs a reason and an allowed licence. `openssl` and `native-tls` are banned.
- Commit subjects are short imperative sentences about the behaviour, at most 72 characters. Every commit has the full body in [`workflow.md`](../../../docs/contributing/workflow.md#the-message): Problem, Cause, Change, Compatibility, Tests, then `Fixes #N` or `Refs #N`. No tracker ids, no names of other database products.
