---
name: nusadb-sql-advanced
description: "Use when adding or changing SQL in nusadb-sql: parser conversion and refusals, analyzer name resolution and types, planner, executor operators, window functions, CTEs, routines in SQL or NusaScript, triggers, views and incremental materialized views, sequences, partitions, types, catalogs and information_schema, COPY, two-phase commit, the plan cache. Triggers: new statement, new function, syntax, 0A000, not accepted, sqlparser, analyzer, Catalog trait, search_path, planner, EXPLAIN, executor, work_mem, spill, cancel check, stack depth, window function, recursive CTE, procedure, trigger, materialized view, sequence, partition, nusadb_ catalog, plan cache. NOT for storage internals (use nusadb-storage-internals) or wire encoding (use nusadb-wire-protocol)."
---

# SQL features

The source of truth is [`docs/contributing/sql-features.md`](../../../docs/contributing/sql-features.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Start with an `.slt` file that shows results and errors, registered in `tests/sqllogictest.rs`.
- `sqlparser` types never leave `nusadb-sql/src/parser`. Refuse unsupported variants with `0A000`, and pin each refusal with a negative test. A parser or dialect change must not widen the accepted surface silently.
- The analyzer resolves through the temporary schema and `search_path`, allows only the implicit conversions the SQL reference lists, and checks privileges on every object reached.
- Every new row loop has a cancel check point; every structure that grows with input counts against `work_mem` and spills or fails with `53200`; every recursion step calls `stack::check`.
- Policies apply before user expressions on protected rows.
- Row path and vectorized path must agree; add a differential test when a plan can take either.
- If a plan starts depending on something new, update the plan cache key or its invalidation.
- New objects work with schemas, `CASCADE`/`RESTRICT`, renames, ownership, grants and transactional DDL.
- Document it in the SQL reference with an example you ran; new `nusadb_*` catalogs are checked by `catalog_docs.rs`; new command tags go into the protocol document.
