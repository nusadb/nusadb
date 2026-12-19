# Working on the wire protocol

The Nusa Wire Protocol is specified in [`docs/wire-protocol.md`](../wire-protocol.md). That document
is normative: drivers are written against it, and a test reads it to check that the server and the
document agree. This guide is about changing the server side without breaking clients. Its
appendix lists which file implements which part.

## The shape of the code

`nusadb-wire` holds the async connection handling between the client libraries and the engine.

- `frame.rs` is a synchronous, buffer-based codec for `[type:u8][len:u32][payload]` frames, where
  `len` counts the five header bytes too. The async server reads bytes from the socket and feeds
  them to it.
- `messages.rs` encodes and decodes the frontend and backend messages. Type bytes are reused across
  directions (`C` is `Close` from the client and `CommandComplete` from the server), which is
  unambiguous because a decoder always knows which side it is.
- `server.rs` is the accept loop and the per-connection state machine. SQL work runs on blocking
  threads through `spawn_blocking`, except two bounded kinds of statement: a `SELECT` without
  `FROM` that calls only pure built-ins, and a point lookup on a unique key
  (`plan_is_inline_point_get`). Those run inline on the reactor to save the dispatch hop, and a
  conflict in one of them is handed back to the pool to retry.
- `auth/scram.rs`, `tls.rs` and `cancel.rs` handle SCRAM-SHA-256, TLS and the out-of-band cancel
  registry; `value.rs` is the binary value codec.

`nusadb-libnusa` is the client library the drivers build on, and `nusadb-capi` exposes it through a
C ABI; `nusadb-cli` uses the wire crate's codec directly. Language drivers live in their own
repositories.

## Compatibility rules

The protocol version is `PROTOCOL_VERSION = (1, 4)` in `nusadb-wire/src/lib.rs`. A client sends the
major and minor it wants in `Startup`; the server refuses a different major and uses
`min(client_minor, server_minor)` for the connection.

Within major version 1 nothing already defined may change: not a message layout, not the meaning
of a type byte, sub-code or field. Additions go behind a minor version: bump the minor, send the new
message or field only on connections whose effective minor is at least the new one, and leave the
byte stream of every older minor exactly as it was. The protocol has grown this way four times
(typed row descriptions, element-typed arrays, notices, column metadata), and each of those is a
worked example in the spec. A change that cannot be made additive needs a new major version and a
discussion before any code.

## Adding or changing a message

1. Write the specification first. Update the section that describes the flow, the message
   reference tables in section 16, the limits in section 17 if any apply, and the conformance
   checklist in section 18 if drivers must test the new behaviour.
2. Implement the codec. Encoding is fallible: a length or count that does not fit its field is an
   error (`WireError::FieldTooLarge`), never a truncating `as` cast. Decoding checks every length
   against the bytes actually present and against the limits before allocating.
3. Test both directions in `nusadb-wire/tests`: encode then decode gives the same message and the
   same bytes, a truncated frame asks for more bytes, and malformed payloads (a count larger than
   the data, an unknown sub-code) return an error.
4. Test the behaviour end to end, over a real connection, on a connection that negotiated the new
   minor and on one that did not. The second test is what proves old clients are unaffected.
5. Update `nusadb-libnusa` if clients should use the feature.

## Errors and command tags

Every `Error` frame carries a five-character SQLSTATE, and clients branch on its class. The spec's
section 14 lists the classes and section 9.1 lists the command tags. Both lists are checked against
the source by `nusadb-wire/tests/test_docs_match_code.rs`, in both directions, so a new class or tag
needs a line in the spec in the same change:

```bash
cargo test -p nusadb-wire --test test_docs_match_code
```

Keep an error in the class that tells the client what to do. `40` means retry the transaction,
`25` means the transaction is in the wrong state, `08` means the connection failed. A wrong class
makes a correct client do the wrong thing.

## Behaviour that clients rely on

These are easy to break by accident.

In the extended protocol, an error makes the server skip every message until the next `Sync`, which
answers with `ReadyForQuery`. Pipelining clients depend on that recovery point.

`Describe` must not run the statement. It answers from the analyzed plan, without side effects.

`ReadyForQuery` carries the transaction status (`I` idle, `T` in a transaction, `E` in a failed
transaction). A change to transaction handling must keep that byte truthful, because drivers decide
whether to send `ROLLBACK` from it.

A cancel request arrives on a new connection carrying the target's process id and secret. It cancels
only when the secret matches, and the statement stops at its next check point, reporting `57014` on
its own connection.

Results stream. A large `SELECT` sends rows as they are produced; once a batch has been sent it
cannot be taken back, so the server's automatic retry of a conflicting auto-commit statement stops
once rows have left (see `nusadb-sql/src/retry.rs`).

## Async rules

Never block the reactor: no fsync, no sleep, and no engine call beyond the bounded statements the
inline gate admits. Hand blocking work to `spawn_blocking`, and do not hold a lock guard across an
`.await`. Every connection is bounded: the handshake has a timeout, frames have a maximum length,
`COPY FROM` has a byte cap, and idle and statement timeouts are available. A new state that waits
on the client needs a bound of its own.
