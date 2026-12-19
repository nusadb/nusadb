---
name: nusadb-project-structure
description: "Use when adding a file, module, test, benchmark, fixture or crate to NusaDB and deciding where it goes and what to call it. Triggers: where does this go, new module, new crate, test placement, tests directory, test_<module>.rs, slt file location, fixtures, workspace members, naming, nusadb_ prefix, giant file split. NOT for layering and dependency rules (use nusadb-clean-architecture) or formatting and lints (use nusadb-code-standards)."
---

# Project structure

The source of truth is [`docs/contributing/project-structure.md`](../../../docs/contributing/project-structure.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Public-API tests go in `crates/<crate>/tests/test_<module>.rs` with a top-level `#![allow(..., reason = "...")]`. White-box tests stay in `#[cfg(test)] mod tests`. Never make an item `pub` only for a test.
- End-to-end, multi-session and wire behaviour goes in a behaviour-named file in `crates/nusadb-e2e/tests/`.
- A new `.slt` file goes in the existing area directory under `crates/nusadb-e2e/tests/slt/` and needs a `#[test]` entry in `tests/sqllogictest.rs`.
- Data written by an earlier release is kept under the testing crate's `tests/fixtures/`.
- Give a new cohesive piece of behaviour its own submodule instead of growing a very large file. Keep moves and behaviour changes in separate commits.
- A new crate needs a real boundary to enforce, a `members` entry, a `[workspace.dependencies]` entry with an explicit version if another crate depends on it, `[lints] workspace = true`, a `//!` crate comment, and a row in the crate map.
- SQL-visible engine objects use the `nusadb_` prefix; environment variables use `NUSADB_`.
