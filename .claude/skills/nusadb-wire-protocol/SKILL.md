---
name: nusadb-wire-protocol
description: "Use when changing the Nusa Wire Protocol or the server side of a connection in nusadb-wire: frames, message encode and decode, startup and version negotiation, SCRAM and TLS handshake flow, extended query, Describe, COPY, cancellation, error frames, command tags, limits, and the client library. Triggers: wire protocol, frame, message type, Startup, protocol version, minor version, RowDescription, Parse, Bind, Execute, Sync, skip until Sync, Describe, COPY, CancelRequest, ReadyForQuery, command tag, SQLSTATE class, FieldTooLarge, MAX_FRAME_LEN, libnusa, capi. NOT for authentication cryptography or privileges (use nusadb-security) or SQL semantics (use nusadb-sql-advanced)."
---

# Working on the wire protocol

The source of truth is [`docs/contributing/wire-protocol.md`](../../../docs/contributing/wire-protocol.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- `docs/wire-protocol.md` is normative. Change the specification first, in the same pull request.
- Within major version 1 no existing message layout or meaning changes. Additions bump the minor and are sent only to connections that negotiated it; older minors see byte-identical output.
- Encoders fail on oversize lengths (`FieldTooLarge`), never truncate. Decoders check lengths against the bytes present and the limits before allocating.
- Test encode and decode both ways, truncated frames, malformed payloads, and the behaviour on a new-minor and an old-minor connection.
- New SQLSTATE classes and command tags go into the specification; `cargo test -p nusadb-wire --test test_docs_match_code` checks both directions.
- Keep skip-until-`Sync`, side-effect-free `Describe`, a truthful `ReadyForQuery` status, and cancel-only-on-matching-secret.
- Never block the reactor or hold a guard across `.await`; give every new state that waits on a client a bound.
