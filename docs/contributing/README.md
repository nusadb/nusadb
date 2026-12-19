# Contributor guides

These pages explain how the engine is put together and how to change it without breaking it. They
sit beside the project rules in [`CONTRIBUTING.md`](../../CONTRIBUTING.md) (setup, the checks CI
runs, pull requests) and the crate map in [`ARCHITECTURE.md`](../../ARCHITECTURE.md). The
user-facing reference is in [`docs/`](../README.md); these guides link to it rather than repeat it.

Every statement here was checked against the code when it was written. The code is the authority:
if a guide and the code disagree, trust the code and send a fix for the guide in the same pull
request as the change that made it wrong.

| Guide | Read it when |
| --- | --- |
| [Architecture and layering](architecture.md) | you need to know which crate may depend on which, what the `StorageEngine` treaty is, or where async is allowed |
| [Project structure](project-structure.md) | you are adding a file, a module, a test or a crate and want to know where it goes and what to call it |
| [Rust patterns](rust-patterns.md) | you are writing engine code: errors, fail-stop, integer conversions, locks and threads, `unsafe` |
| [Code standards](code-standards.md) | you want the formatter, lint, documentation and commit-message rules in one place |
| [Testing](testing.md) | you are deciding which tests a change needs, writing a `.slt` file, or testing recovery and concurrency |
| [Debugging](debugging.md) | something returns a wrong result, panics, refuses to open, or conflicts more than it should |
| [Performance](performance.md) | you want to make something faster and need the measurement method and the tools the repository has |
| [Security](security.md) | you touch authentication, TLS, privileges, row-level security, encryption at rest or input decoding |
| [Storage internals](storage-internals.md) | you are working on the B-tree engine, MVCC, the log, checkpoints, the page cache or locking |
| [Wire protocol](wire-protocol.md) | you are changing what goes over the connection, or the server side of it |
| [SQL features](sql-features.md) | you are adding or changing SQL: parser, analyzer, planner, executor, routines, catalogs |
| [Code review](code-review.md) | you are reviewing a pull request, or want to review your own before asking someone else |
| [From issue to commit](workflow.md) | you are reporting a problem, picking up an issue, making a branch or writing a commit |
| [Adding a feature end to end](adding-a-feature.md) | you are about to build something that crosses several layers and want the order of work |

A first contribution usually needs three of them: architecture, testing and code standards. The
rest are for the area you are working in.
