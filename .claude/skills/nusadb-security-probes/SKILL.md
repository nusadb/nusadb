---
name: nusadb-security-probes
description: "Use when a NusaDB change touches who may read, write, resolve or drop something through someone else's object: routines, views, policies, triggers, sequences, search_path, schemas, roles, temporary tables, grants, catalog views. Gives the multi-role probe method for showing that one role cannot act through another role's object. Triggers: privilege escalation, search_path, shadowing, planted object, owner check, 42501, view write, policy leak, row-level security bypass, drop and re-create, role rename, SET ROLE, temporary table, race between create and drop. NOT for TLS, SCRAM or encryption (use nusadb-security)."
---

# Multi-role probes

The threat model and the mechanisms are in [`docs/contributing/security.md`](../../../docs/contributing/security.md);
use this file together with it. It lists the probes that a change in this area must survive.

Cast the test with four roles and a superuser. The owner makes the object under test; a reader
uses it with the grants they need; a third role owns a schema or helper the object legitimately
uses; an attacker can create objects in `public` and in their own schema, set their own
`search_path`, create temporary tables and switch to roles they belong to.

Must follow:

- Plant a same-named object where resolution could reach it: earlier on the caller's path, in `public`, as a temporary table, and in a schema the attacker re-creates after a `DROP SCHEMA`.
- Drop what the definition reads, re-create it as the attacker, read again. The answer is a refusal to drop or an error on read, never the attacker's data. Repeat after a `CHECKPOINT` and a restart.
- Try every spelling of a name: quoted and unquoted, casts such as `::regclass`, parentheses, computed names, and every place it can appear (select list, `WHERE`, subqueries, CTEs, `LATERAL`, function arguments, trigger `WHEN`, column defaults, policy expressions, `WITH CHECK OPTION`).
- Try every call path: a direct call, an inlined SQL function body, one run per call, a prepared statement, a procedural function, a trigger function, a view, a policy, helper chains several levels deep, and both protocols.
- Try role changes: `SET ROLE`, `ALTER ROLE ... RENAME`, owner changes and group roles.
- Race a create against a drop in two sessions, one with an open transaction, and count leaks and dangling records. Expect zero.
- Run the same probes on a directory an earlier release wrote, and on one an earlier release changed after this release wrote it.
- Check that the owner and the superuser still work. A fix that refuses everyone is a regression.
- Rank results: reading planted data or a wrong value is a blocker, refusing a legitimate call is a blocker, a wrong error class without exposure is minor.
