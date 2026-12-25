# Security

What the engine protects, where its defences are, and what to check when a change goes near them.
The operator's view (users, TLS, encryption keys) is in [deployment](../deployment.md); the SQL
rules for roles, grants and policies are in the
[access control](../sql-reference.md#access-control) section of the SQL reference. This page is for
people changing the code. It describes defences and review checks, not ways to break them.

## The model

Start a security review by asking what is being protected, from whom, and across which boundary.

The assets are the rows (including the ones a policy hides from a given role), the credentials and
keys, the integrity of committed data, and the server's availability to everyone else.

The actors to keep in mind are a network client that has not authenticated, an authenticated role
with few privileges, an operator or process that can read the data directory or a backup but should
not see plaintext when encryption is on, and a misbehaving or buggy client that sends malformed or
enormous input.

The boundaries are the socket (bytes from anyone), authentication (a name becomes a role), the
privilege and policy checks inside a session (a role becomes a set of visible rows and permitted
actions), and the disk (memory becomes files that may be copied elsewhere).

A useful habit is to walk a change through the usual categories of threat one at a time: can it be
used to pretend to be someone else, to change data without permission, to deny having done
something, to read what should be hidden, to exhaust a resource, or to gain a privilege? Most changes
touch only one or two of these, and saying which ones in the pull request helps the reviewer.

## Authentication and transport

Authentication is SCRAM-SHA-256 (`nusadb-wire/src/auth/scram.rs`). The password never crosses the
wire, proofs are compared in constant time with the `subtle` crate, and an unknown user and a wrong
password get the same `authentication failed` so the error does not reveal which names exist. The
users who may connect come from the server's configuration (`--auth-user`, or `NUSADB_USER` and
`NUSADB_PASSWORD`), not from SQL; `PASSWORD` in `CREATE ROLE` is refused because it would never be
checked. With no users configured the server runs
in trust mode and logs a warning at start-up, at the `warn` level, so it is printed when
`RUST_LOG` enables it (the container image sets `RUST_LOG=info`). Handshakes have a timeout, so a
client that stalls in the middle of one is dropped.

TLS is `rustls` only; `deny.toml` bans `openssl` and `native-tls`. A TLS listener wraps every
connection before any protocol frame is read and has no plaintext fallback. Mutual TLS is available
as an extra transport requirement on top of SCRAM.

Checks for changes here:

- Comparisons of secrets (proofs, cancel keys, tokens) are constant time.
- Error messages and logs never contain passwords, proofs, keys or full key file contents, and
  failures do not distinguish "no such user" from "wrong password".
- A new message accepted before authentication is bounded in size and time, and cannot change
  server state for other connections.
- Nothing weakens TLS settings, adds a plaintext fallback, or pulls in another TLS stack.

## Privileges

Access control is enforced inside the engine, in `nusadb-sql/src/rbac.rs`. A role may do something
when it is a superuser, when it owns the object, or when a grant exists for it, to the role itself, to
`PUBLIC`, or to a role it inherits. Nothing else grants. The absence of a grant is a denial, and a
catalog row that cannot be decoded is skipped, so damage narrows access instead of widening it.
Grants, ownership and role membership are ordinary rows, so they are transactional and crash-safe,
and they are read as last committed whatever the transaction's isolation level, so a revoke takes
effect for statements that start after it commits.

Checks for changes here:

- Every new statement checks the privilege it needs before it does anything observable, including
  on the objects it reaches indirectly (a view's base tables, a function's body, a trigger's
  target, a sequence a default calls).
- Catalog and `information_schema` views list only objects the role has some privilege on.
- Cached plans are not reused across roles in a way that skips a check (`plan_cache_rbac.rs` in the
  end-to-end tests pins this).
- The same check runs on the simple protocol, the extended protocol, prepared statements, cursors,
  routines and triggers.
- A denial is `42501` and its message does not include data the role cannot read.

## Row-level security

Policies are created, altered and dropped by the table's owner or a superuser. `USING` decides which
rows a role can see; `WITH CHECK` decides which rows it may write, and a write that fails it is
`42501`. Permissive policies combine with OR and restrictive ones with AND. A superuser bypasses
them, and so does the table's owner unless the table is `FORCE ROW LEVEL SECURITY`. Every
`Catalog::rls_enabled` adapter answers whether the policies apply to the session, owner and force
included (`rls_filters_session`), so the analyzer asks one question everywhere.

The important property for code is ordering. Policies decide on a row before anything the statement
itself evaluates on it. A function in the statement's `WHERE`, a cast, arithmetic, the select list
and sort keys run only on rows the policies accept, so an error or a side effect can never reveal a
hidden row. Only conditions that are leakproof (comparisons, `IS NULL`, boolean connectives,
`CASE`, `COALESCE`, widening casts, over columns and constants) may run beside the policies, and that
is what lets an index still narrow a scan on a protected table. No function is treated as
leakproof. The SQL reference lists the exact rules.

Checks for changes here:

- A new place that evaluates user expressions on table rows (a new operator, a pushdown, a new
  scan path) applies policies first, and only pushes leakproof conditions below them.
- An optimisation that reorders predicates keeps the policy ordering; a differential test with and
  without the optimisation on a protected table shows it.
- Upserts, `UPDATE ... FROM`, `MERGE`, `RETURNING` and views over protected tables are covered, and
  so are both protocols.
- In a join, and as the source of `UPDATE ... FROM`, `DELETE ... USING` and `MERGE ... USING`, a
  table whose policies apply is read through a derived table over it (`rls_isolated` in
  `analyzer/select.rs`), so its policies form the security barrier of that single-table read. A new
  join or source path goes through `resolve_from` or `resolve_aux_relation` to keep this.

## Encryption at rest

The design, scope and known limits are in the decision record in
[`ARCHITECTURE.md`](../../ARCHITECTURE.md). In short: AES-256-GCM-SIV, a data key per database sealed
under an operator's master key, nonces built from a random base drawn from the operating system
plus a counter and stored with the data (never derived from a position), and every sealed string
bound to where it belongs through its associated data, so a record or page moved elsewhere fails
its tag.

Checks for changes here:

- Any new file that holds row values, names or keys is sealed when the database is encrypted, and
  that includes temporary and spill files.
- New sealed data is bound to its place with associated data, so it cannot be swapped with other
  sealed data.
- Key material is held in types that wipe themselves on drop (`zeroize`) and never reaches logs or
  `Debug` output. Memory itself is not protected; the decision record lists what is out of scope.
- A check that fails on a tag is treated as corruption or tampering, not as a torn write.

## Input and resource limits

Everything that comes from the socket or from a file is untrusted. Decoders check lengths and counts
before allocating (frames over 256 MiB are refused before any buffer is made), convert sizes with
`try_from` rather than `as`, and return an error rather than panic. The SQL layer bounds nesting and
stack depth (`54001`), the regex engine is linear time, `COPY FROM` has a byte cap, and work memory,
spill space and connections all have limits that fail with a clear SQLSTATE instead of exhausting the
host.

Checks for changes here:

- A new input format has malformed-input tests: truncated, oversized lengths, impossible counts.
- A new feature that can make the server hold memory or disk in proportion to user input counts it
  against an existing limit, or adds one with a documented SQLSTATE.
- Recursion over user-controlled structure (expressions, JSON, routine bodies) is bounded.

## Dependencies

New dependencies widen what can go wrong. `deny.toml` restricts licences and sources, bans broken
hash crates and other TLS stacks, and fails on yanked versions; run `cargo deny check` if you have
`cargo-deny`. Prefer a crate already in the tree, and say in the pull request why a new one is
needed.

## Reporting a vulnerability

If you think you have found a security problem, do not open a public issue with the details.
Contact a maintainer privately first, so a fix can ship before the problem is known.
