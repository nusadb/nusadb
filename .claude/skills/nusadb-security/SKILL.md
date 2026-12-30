---
name: nusadb-security
description: "Use when a NusaDB change touches authentication, TLS, roles and grants, row-level security, encryption at rest, untrusted input decoding, resource limits, or dependencies with security impact. Triggers: SCRAM, password, auth-user, trust mode, TLS, mTLS, rustls, GRANT, REVOKE, role, privilege, owner, superuser, 42501, row-level security, policy, leakproof, encryption at rest, master key, data key, AAD, nonce, zeroize, malformed input, DoS, limit, cargo-deny advisory, threat model. NOT for byte layouts of protocol messages (use nusadb-wire-protocol) or general review (use nusadb-code-review)."
---

# Security

The source of truth is [`docs/contributing/security.md`](../../../docs/contributing/security.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Name the asset, the actor and the boundary the change touches, and say which threat categories apply in the pull request.
- Secrets are compared in constant time and never logged; authentication failures do not reveal whether a user exists.
- TLS stays `rustls` only, with no plaintext fallback on a TLS listener.
- Every statement checks privileges on every object it reaches, including indirectly, on both protocols, in prepared statements, cursors, routines and triggers. Absence of a grant is a denial.
- Catalog views must list only objects the role may see, and a cached plan must not skip a check.
- Row-level security policies decide before any user expression runs on a row; only leakproof conditions run beside them.
- With encryption on, any new file holding row data, names or keys is sealed and bound to its place; key material is zeroized.
- Untrusted input is length-checked before allocation, sizes use `try_from`, recursion is bounded, and growth counts against a documented limit.
- Describe defences in docs and comments, not ways to break them. Report suspected vulnerabilities privately.
- A change to name resolution, owners or dependencies is checked with the multi-role probes in nusadb-security-probes, on fresh directories and on ones an earlier release wrote.
- Names a stored definition reads are bound when it is created and held against drop; a name resolved later through the caller's `search_path` lets the caller choose what runs.
