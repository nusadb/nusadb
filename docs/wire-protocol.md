# Nusa Wire Protocol — Normative Specification

> Status: `PROTOCOL_VERSION 1.4` (`major.minor = 1.4`). The 1.0 surface is frozen; 1.1, 1.2, 1.3
> and 1.4 are additive minor revisions. 1.1 adds one backend message, `RowDescriptionTyped` (§9/§16), sent
> only when a connection negotiates `minor >= 1`; a `minor = 0` connection sees the exact 1.0 byte
> stream (§2). 1.2 additionally encodes an `ARRAY` column's *element* type in its 1-byte type tag
> (`0x80 | element_tag`, §9.2) for a connection negotiating `minor >= 2`, so a client decodes the
> elements at their real type; a `minor < 2` connection keeps the plain `ARRAY` tag (`0x0F`). 1.3
> adds one backend message, `NoticeResponse` (§9.4/§16), sent only when a connection negotiates
> `minor >= 3`; a `minor < 3` connection never receives one. 1.4 adds one backend message,
> `RowDescriptionMeta` (§9.5/§16), which describes each result column with its source table and
> column, nullability, type modifier and identity flag; follows a `ParameterDescription`'s count
> with each parameter's type tag (§10.5); and has `Describe` of a statement report the row it
> returns (§10.1), all only for a connection negotiating `minor >= 4`. A `minor < 4` connection sees
> exactly the 1.3 byte stream. All earlier layouts are unchanged, so old drivers do not break.
> This document is the normative contract between a NusaDB server (`nusadb-wire`) and any
> client/driver. It is the freeze point that lets driver development proceed in parallel
> with engine work: as long as the engine keeps emitting these frames in these layouts, drivers do
> not break — new SQL features ride over the same byte format via SQL text and `DataRow`.
>
> Source of truth = `crates/nusadb-wire/src/` (`frame.rs`, `messages.rs`, `value.rs`,
> `cancel.rs`, `auth/scram.rs`, `server.rs`). This spec is derived from, and kept in lockstep
> with, that code. If code and spec disagree, that is a bug in one of them — report it; do not
> silently diverge a driver. Any change to a wire-visible layout requires a `PROTOCOL_VERSION`
> bump (§2) and an update here.

## 1. Scope

This protocol is NusaDB's own. It is **not** compatible with any other database's wire format:
a client library or tool built for another engine cannot connect — the server does not answer a
foreign handshake, which from that client's side looks like a silent socket. This is a standing
design decision, not an omission; a client is either one of the NusaDB drivers, `nusadb-cli`, or an
implementation of this document.

This covers the on-wire byte format and message exchange:

- TCP framing and primitive encodings (§3–§4)
- Connection lifecycle / state machine (§5)
- Startup and version negotiation (§6)
- Authentication: trust-on-startup and SCRAM-SHA-256 / SASL (§7)
- Post-auth setup: `BackendKeyData`, `ReadyForQuery` (§8)
- Simple query (§9) and extended query / prepared statements (§10)
- Value encodings: text and binary `DataRow` fields (§11)
- COPY bulk sub-protocol (§12)
- Out-of-band statement cancellation (§13)
- Errors and SQLSTATE (§14), termination (§15)
- Full message reference (§16), limits & DoS guards (§17), conformance checklist (§18)

It does not specify SQL semantics (that is the engine's surface) nor TLS internals beyond the
handshake ordering (rustls / TLS 1.3, see §5.1).

This is a native protocol — NusaDB's own format, not a re-implementation of any other database's
wire protocol. The magic, version negotiation, startup payload, message framing, and every type
byte and sub-code are NusaDB's own. Do not assume a third-party database driver will interoperate.

## 2. Versioning

- Magic. Every `Startup` payload begins with the 4-byte magic `PROTOCOL_MAGIC = 0x4E55_5341`,
  ASCII `"NUSA"`. A server that reads any other value MUST reject the connection (`BadMagic`).
- Version. `PROTOCOL_VERSION = (major, minor) = (1, 4)`. The `Startup` message carries the
  client's requested `major:u16` and `minor:u16`.
  - Major identifies an incompatible change. The server rejects a `Startup` whose `major`
    differs from its own (it replies with an `Error` and closes — see §6).
  - Minor selects backward-compatible additions. The server uses the effective minor =
    `min(client_minor, server_minor)` for the connection and stores it (it is no longer
    ignored). A client requesting `minor >= 1` opts into the 1.1 additions (typed
    `RowDescriptionTyped`, §9); `minor >= 2` additionally opts into element-typed `ARRAY` tags (§9.2);
    `minor >= 3` additionally opts into `NoticeResponse` (§9.4); `minor >= 4` additionally opts
    into `RowDescriptionMeta` (§9.5), typed `ParameterDescription` (§10.5) and the row shape of a
    described statement (§10.1).
    A client requesting `minor = 0` — or any client talking to a 1.0
    server, which ignores the field — sees the exact 1.0 byte stream. A 1.1-aware client need not
    know the server's minor in advance: the 1.1 additions are self-describing (a distinct
    message type byte), so the client reacts to whichever form it actually receives.
- Compatibility rule. Within a frozen major version, the server MUST NOT change the layout of
  any message defined here, nor the meaning of any type byte, sub-code, or field. New messages or
  fields require a minor bump and MUST be additive (an old client that ignores them keeps
  working). Any breaking change requires a major bump.

## 3. Framing

Every message is a single frame:

```
[ message_type : u8 ] [ len : u32 ] [ payload : len - 5 bytes ]
```

- Byte order is big-endian (network order) everywhere: every multi-byte integer and every
  IEEE-754 float in this protocol.
- `message_type` is one ASCII byte identifying the message (§16).
- `len` is the total frame length including the 5-byte header (`type` + `len`). So the
  payload is `len - 5` bytes. A reader knows exactly how many bytes to consume.
- The header is `HEADER_LEN = 5` bytes.
- Limits: `len` MUST be `>= 5`. A frame with `len < 5` is malformed (`MalformedFrame`). A frame
  with `len > MAX_FRAME_LEN` (`256 MiB = 256 * 1024 * 1024`) MUST be rejected (`FrameTooLarge`)
  before allocating — this bounds memory against a crafted length prefix.
- A reader that has fewer than `len` bytes buffered waits for more; it never blocks the codec.

The same `message_type` byte may mean different messages in each direction (e.g. `K` is
`CancelRequest` client→server but `BackendKeyData` server→client; `C` is `Close` inbound but
`CommandComplete` outbound). This is unambiguous: a connection always knows which side it is
decoding. §16 lists both directions.

## 4. Primitive field encodings

Within a payload, fields are packed back-to-back using these primitives. They are the only
field shapes used; a driver that implements them can encode/decode every message.

### 4.1 Fixed-width integers
`u8`, `u16`, `u32` — big-endian, no padding. `i32`/`i64` (in value bodies) are big-endian two's
complement.

### 4.2 String — `Str`
```
[ len : u32 ] [ bytes : len ]     // UTF-8, NOT null-terminated
```
A length-prefixed UTF-8 byte run. There is no trailing `\0`; the length prefix delimits it.
A decoder MUST validate UTF-8 and reject invalid sequences (`InvalidString`). The encoder MUST
error rather than truncate if `len > u32::MAX` (`FieldTooLarge`).

### 4.3 Field list — `Fields` (used by `DataRow` and `Bind` params)
```
[ count : u16 ]
repeated count times:
    [ present : u8 ]              // 0x00 = SQL NULL (no further bytes); 0x01 = present
    if present == 0x01:
        [ len : u32 ] [ bytes : len ]
```
A column/parameter value list. `present = 0` is SQL `NULL` and carries no value bytes. `present = 1`
is followed by a `u32` length and that many raw bytes (text or binary format per §11). The `count`
is a `u16`, so a message carries at most 65 535 fields; an encoder MUST error (`FieldTooLarge`)
rather than truncate the count.

### 4.4 Count prefixes
Repeated sub-elements (e.g. column names in `RowDescription`, SASL mechanisms in `AuthSasl`,
result-format codes in `Bind`) use a leading `u16` count followed by that many elements. Lengths
of variable byte runs use `u32`. Encoders MUST error rather than truncate an over-wide count or
length.

### 4.5 Defensive decoding (normative for servers; recommended for clients)
A decoder MUST bound every allocation by the bytes actually remaining before trusting a count:
e.g. a `Fields` `count` cannot exceed the remaining byte length (each field is `>= 1` byte), and a
result-format `count` cannot exceed `remaining / 2`. A decoder MUST return a truncation error
(`TruncatedPayload`) when a declared length runs past the payload, never read out of bounds.

## 5. Connection lifecycle (state machine)

```
            (optional implicit TLS handshake — §5.1)
                          │
   ┌──────────────────────▼───────────────────────┐
   │  STARTUP                                      │
   │  client → Startup  (or CancelRequest, §13)    │
   └──────────────────────┬───────────────────────┘
                          │  version ok
            ┌─────────────┴──────────────┐
            │ AuthStore configured?      │
       no (trust)                  yes (SCRAM)
            │                            │
   server → AuthOk          ┌────────────▼─────────────┐
            │               │ AUTHENTICATION (SASL §7) │
            │               │ R(AuthSasl) →             │
            │               │ p(SASLInitial) →          │
            │               │ R(AuthSaslContinue) →     │
            │               │ r(SASLResponse) →         │
            │               │ R(AuthSaslFinal) →        │
            │               │ R(AuthOk)                 │
            │               └────────────┬─────────────┘
            └─────────────┬──────────────┘  auth ok
                          │
   server → BackendKeyData (K)   ── connection's (pid, secret) for cancel (§13)
   server → ReadyForQuery (Z, Idle)
                          │
   ┌──────────────────────▼───────────────────────┐
   │  QUERY LOOP  (repeat)                         │
   │   • simple query  (§9)                        │
   │   • extended query  (§10)                     │
   │   • COPY sub-protocol  (§12)                  │
   │  ends each unit with ReadyForQuery (Z)        │
   └──────────────────────┬───────────────────────┘
                          │  Terminate (X) or EOF
                          ▼
                       CLOSED
```

Any failed/abandoned handshake drops the connection without reaching the query loop. A
`handshake_timeout` (default 60 s, §17) bounds the whole Startup+auth phase independently of the
idle timeout, so a stalled unauthenticated client cannot hold a slot (slowloris defence).

### 5.1 TLS (§L2)
TLS is mandatory by default and implicit: when the server is configured with TLS, every
accepted TCP connection is wrapped in a rustls server session (TLS 1.3 only, forward-secret cipher
suites) before any frame is read. There is no in-band `SSLRequest` negotiation step — the
client opens TLS immediately, then sends `Startup` inside the TLS stream. mTLS is available for
service-to-service auth. A plaintext server (dev/local) skips this and reads frames directly.

## 6. Startup

Frontend → `Startup` (type `S`):
```
[ magic : u32 = 0x4E555341 ]
[ major : u16 ]
[ minor : u16 ]
[ user     : Str ]
[ database : Str ]
```

The server validates `magic == PROTOCOL_MAGIC` (else `BadMagic`) and `major == PROTOCOL_VERSION.0`.
On a major mismatch the server replies with an `Error` ("unsupported protocol major version") and
closes the connection. `user` is the authenticating role; `database` selects the target database.

The very first frame of a connection MUST be `Startup` — except that a connection opened solely
to cancel another's statement sends `CancelRequest` instead (§13). Any other first message gets an
`Error` ("expected Startup message") and the connection closes.

## 7. Authentication

After a valid `Startup`, one of two paths runs, decided by server configuration:

### 7.1 Trust-on-startup (no `AuthStore`)
The server immediately sends `AuthOk` and proceeds. The declared `user` is accepted without a
password. Suitable for local/dev or a trusted network only.

### 7.2 SCRAM-SHA-256 (RFC 7677 / RFC 5802) over SASL
Used when the server has an `AuthStore`. The only mechanism is `SCRAM-SHA-256` (no channel
binding in this build; the GS2 header is `n,,`).

All authentication messages share the backend type byte `R` (`AuthOk`). The first `u32` of an
`R` payload is the auth sub-code:

| sub-code | constant            | meaning                                  |
| -------- | ------------------- | ---------------------------------------- |
| `0`      | `AUTH_OK`           | authentication succeeded                 |
| `10`     | `AUTH_SASL`         | offer SASL mechanisms                     |
| `11`     | `AUTH_SASL_CONTINUE`| SASL challenge (server-first)            |
| `12`     | `AUTH_SASL_FINAL`   | SASL final (server verifier)             |

Exchange (each line is one frame):

1. server → `AuthSasl` (`R`, sub-code 10): `[10:u32][ count:u16 ][ mechanism:Str ]*` — offers
   `["SCRAM-SHA-256"]`.
2. client → `SASLInitialResponse` (`p`): `[ mechanism:Str ][ data_len:u32 ][ data:bytes ]`
   where `data` is the SCRAM client-first-message:
   `n,,n=<user>,r=<client-nonce>` (GS2 header `n,,` + `n=`username + `r=`client nonce, base64-safe
   printable). `mechanism` MUST be `SCRAM-SHA-256`.
3. server → `AuthSaslContinue` (`R`, sub-code 11): `[11:u32][ server-first-message bytes ]`.
   The server-first-message is `r=<combined-nonce>,s=<base64-salt>,i=<iterations>` where the
   combined nonce is `<client-nonce><server-nonce>` (server appends 18 random bytes' worth).
4. client → `SASLResponse` (`r`): `[ client-final-message bytes ]` (raw, no length prefix — the
   frame length delimits it). The client-final-message is
   `c=<base64(gs2-header)>,r=<combined-nonce>,p=<base64-client-proof>`. `c=` MUST be the base64 of
   the GS2 header (`biws` for `n,,`); `r=` MUST echo the combined nonce exactly.
5. server → `AuthSaslFinal` (`R`, sub-code 12): `[12:u32][ server-final-message bytes ]` =
   `v=<base64-server-signature>` (lets the client verify the server — mutual auth).
6. server → `AuthOk` (`R`, sub-code 0): `[0:u32]`. Authentication complete.

Rules. The SCRAM `n=` username MUST match the `Startup` `user` (no cross-user auth). A missing
user, wrong password, malformed message, mechanism mismatch, or nonce/channel-binding mismatch all
fail with a single generic `Error` ("authentication failed") to avoid user enumeration, after which
the connection closes. SCRAM crypto is RFC 5802 §3: `SaltedPassword = PBKDF2(password, salt, i)`,
`ClientKey = HMAC(SaltedPassword,"Client Key")`, `StoredKey = SHA-256(ClientKey)`,
`ClientSignature = HMAC(StoredKey, AuthMessage)`, `ClientProof = ClientKey XOR ClientSignature`,
`ServerSignature = HMAC(HMAC(SaltedPassword,"Server Key"), AuthMessage)`, with
`AuthMessage = client-first-bare + "," + server-first + "," + client-final-without-proof`. Clients
MUST verify the `v=` server signature in constant time.

## 8. Post-authentication setup

Immediately after `AuthOk` the server sends, in order:

1. `BackendKeyData` (type `K`): `[ pid : u32 ][ secret : u32 ]` — this connection's
   cancellation key. The client SHOULD store it to later cancel an in-flight statement (§13). The
   `secret` is a CSPRNG value. The `pid` is also what SQL calls the session's process id:
   `nusadb_backend_pid()` returns it and the `nusadb_sessions` view lists the session under it.
2. `ReadyForQuery` (type `Z`): `[ status : u8 ]` — the server is now idle and ready. The status
   byte is the transaction state (§8.1).

### 8.1 `ReadyForQuery` transaction status
Every `ReadyForQuery` carries a 1-byte transaction status:

| byte | constant        | meaning                                              |
| ---- | --------------- | ---------------------------------------------------- |
| `I`  | `Idle`          | not in a transaction                                 |
| `T`  | `InTransaction` | inside an open transaction                            |
| `E`  | `Failed`        | inside a transaction that errored; must be rolled back |

> 1.0 note. The current server reports `Idle` (`I`) at every `ReadyForQuery`. Clients MUST still
> decode and tolerate `T` and `E` (they are part of the frozen surface and may be reported by a
> minor revision). Do not hard-code `I`.

## 9. Simple query

Frontend → `Query` (type `Q`): `[ sql : Str ]`, one SQL string holding one statement or
several separated by `;` (§9.3).

The server responds with a sequence ending in `ReadyForQuery`:

- Row-returning statement:
  1. Column metadata, in order. At effective `minor = 0`: `RowDescription` (`T`):
     `[ count:u16 ][ column_name:Str ]*` — output column names. At effective `minor >= 1` (1.1):
     `RowDescriptionTyped` (`y`): `[ count:u16 ]( [ column_name:Str ][ type_tag:u8 ] )*` — each column
     also carries a 1-byte type tag (§9.2). At effective `minor >= 4` (1.4): `RowDescriptionMeta`
     (`m`, §9.5). They are distinct message bytes, so a client tells them apart without knowing the
     negotiated minor; a 1.1 client MUST handle both `y` and `T`, and a 1.4 client all three.
  2. zero or more `DataRow` (`D`): a `Fields` list (§4.3), one field per column, text format
     (§11) by default.
  3. `CommandComplete` (`C`): `[ tag:Str ]` — e.g. `SELECT 3`.
- Non-row statement: just `CommandComplete` with the appropriate tag (§9.1).
- Error: an `Error` message (§14) instead of the result, then `ReadyForQuery`.

After the result (success or error) the server always sends `ReadyForQuery` (`Z`).

If the SQL is a `COPY … FROM STDIN` / `COPY … TO STDOUT`, the COPY sub-protocol runs instead
(§12). A simple `Query` also abandons any half-built extended-query pipeline.

### 9.1 `CommandComplete` tags
The tag is a human-readable completion string. Known forms (1.0):

| statement | tag |
| --- | --- |
| `SELECT` (and row-returning) | `SELECT <rowcount>` |
| `INSERT` / `UPDATE` / `DELETE` / `MERGE` | `INSERT <n>` / `UPDATE <n>` / `DELETE <n>` / `MERGE <n>` |
| `COPY` | `COPY <count>` |
| `CREATE` / `DROP` / `ALTER TABLE` | `CREATE TABLE` / `DROP TABLE` / `ALTER TABLE` |
| `CREATE` / `DROP VIEW` | `CREATE VIEW` / `DROP VIEW` |
| `CREATE` / `DROP` / `REFRESH MATERIALIZED VIEW` | `CREATE MATERIALIZED VIEW` / `DROP MATERIALIZED VIEW` / `REFRESH MATERIALIZED VIEW` |
| `CREATE` / `DROP TYPE` (enum and composite) | `CREATE TYPE` / `DROP TYPE` |
| `CREATE` / `DROP DOMAIN` | `CREATE DOMAIN` / `DROP DOMAIN` |
| `CREATE` / `DROP` / `ALTER POLICY` | `CREATE POLICY` / `DROP POLICY` / `ALTER POLICY` |
| `CREATE` / `DROP` / `ALTER TRIGGER` | `CREATE TRIGGER` / `DROP TRIGGER` / `ALTER TRIGGER` |
| `CREATE` / `DROP PROCEDURE`, `CALL` | `CREATE PROCEDURE` / `DROP PROCEDURE` / `CALL` |
| `CREATE` / `DROP FUNCTION` | `CREATE FUNCTION` / `DROP FUNCTION` |
| `CREATE` / `DROP SCHEMA` | `CREATE SCHEMA` / `DROP SCHEMA` |
| `CREATE` / `DROP` / `ALTER SEQUENCE` | `CREATE SEQUENCE` / `DROP SEQUENCE` / `ALTER SEQUENCE` |
| `CREATE` / `DROP INDEX`, `ALTER INDEX ... RENAME TO` | `CREATE INDEX` / `DROP INDEX` / `ALTER INDEX` |
| `CREATE EXTENSION` (accepted, no-op) | `CREATE EXTENSION` |
| `CREATE` / `DROP` / `ALTER DATABASE` | `CREATE DATABASE` / `DROP DATABASE` / `ALTER DATABASE` |
| `CREATE` / `DROP` / `ALTER ROLE` | `CREATE ROLE` / `DROP ROLE` / `ALTER ROLE` |
| `GRANT` / `REVOKE` | `GRANT` / `REVOKE` |
| `BEGIN` / `COMMIT` / `ROLLBACK` | `BEGIN` / `COMMIT` / `ROLLBACK` |
| `PREPARE TRANSACTION` / `COMMIT PREPARED` / `ROLLBACK PREPARED` | `PREPARE TRANSACTION` / `COMMIT PREPARED` / `ROLLBACK PREPARED` (a `PREPARE TRANSACTION` of a failed transaction rolls it back and reports `ROLLBACK`) |
| `SAVEPOINT` / `RELEASE` | `SAVEPOINT` / `RELEASE` |
| `SET CONSTRAINTS` | `SET CONSTRAINTS` |
| `SET` (vars, `SET TRANSACTION`, `SET ROLE`) | `SET` |
| `TRUNCATE` | `TRUNCATE TABLE` |
| `LOCK TABLE` | `LOCK TABLE` |
| `PREPARE` / `DEALLOCATE` | `PREPARE` / `DEALLOCATE` (embedded API only — see §14) |
| `DECLARE` / `CLOSE`, `FETCH`, `MOVE` | `DECLARE CURSOR` / `CLOSE CURSOR` / `FETCH <rowcount>` / `MOVE <count>` (the rows the same `FETCH` would have returned) |
| `VACUUM` / `ANALYZE` / `COMMENT` | `VACUUM` / `ANALYZE` / `COMMENT` |
| `REINDEX` / `CHECKPOINT` | `REINDEX` / `CHECKPOINT` |
| `CLUSTER` (accepted, no-op) | `CLUSTER` |
| `ALTER VIEW` / `ALTER MATERIALIZED VIEW` ... `OWNER TO` or `RENAME TO` | `ALTER VIEW` / `ALTER MATERIALIZED VIEW` |
| `ALTER FUNCTION` / `ALTER PROCEDURE` ... `OWNER TO` | `ALTER FUNCTION` / `ALTER PROCEDURE` |
| `ALTER TYPE` / `ALTER DOMAIN` / `ALTER SCHEMA` ... `OWNER TO` | `ALTER TYPE` / `ALTER DOMAIN` / `ALTER SCHEMA` |

A statement with `RETURNING` still reports its own action, not `SELECT`: an
`INSERT ... RETURNING` streams the returned rows and completes with `INSERT <n>` (and likewise
`UPDATE <n>` / `DELETE <n>`), so a client reading the affected-row count off the tag is not misled.

Each kind of object reports its own tag. A statement that creates a view says `CREATE VIEW`, not
`CREATE TABLE` — earlier builds reported the table tag for views, types, domains and policies alike,
so a client that branched on the tag was told the wrong thing.

A rename reports the statement as it was written, not the kind of relation it renamed:
`ALTER INDEX t RENAME TO t2` of a table completes with `ALTER INDEX`, and `ALTER TABLE v RENAME TO
v2` of a view with `ALTER TABLE`.

A driver MUST treat the tag as informational text: parse the trailing count where it needs an
affected-row number, but tolerate tags it does not recognise.

### 9.2 Column `type_tag` (protocol 1.1, extended in 1.2)
Each column of a `RowDescriptionTyped` carries a 1-byte tag identifying its type — the §11 taxonomy
as a single byte. A client maps it to its own type system (e.g. a `columnTypes` array). `0x00` is
reserved for a type the server could not resolve; treat it as `TEXT`. `VECTOR` uses one tag (its
dimension is not carried). Values a client does not recognise SHOULD be treated as `TEXT`.

| tag    | type          | tag    | type          |
| ------ | ------------- | ------ | ------------- |
| `0x00` | `UNKNOWN`     | `0x09` | `TIMETZ`      |
| `0x01` | `BOOL`        | `0x0A` | `TIMESTAMP`   |
| `0x02` | `INT`         | `0x0B` | `TIMESTAMPTZ` |
| `0x03` | `FLOAT`       | `0x0C` | `INTERVAL`    |
| `0x04` | `NUMERIC`     | `0x0D` | `UUID`        |
| `0x05` | `TEXT`        | `0x0E` | `JSON`        |
| `0x06` | `BYTES`       | `0x0F` | `ARRAY`       |
| `0x07` | `DATE`        | `0x10` | `VECTOR`      |
| `0x08` | `TIME`        | `0x11` | `MACADDR`     |
| `0x12` | `INET`        | `0x13` | `CIDR`        |
| `0x14` | `BIT`         | `0x15` | `VARBIT`      |
| `0x16` | `RANGE`       | `0x17` | `MACADDR8`    |
| `0x18` | `GEOMETRY`    | `0x19` | `TSVECTOR`    |
| `0x1A` | `TSQUERY`     | `0x1B` | `XML`         |

`RANGE` and `GEOMETRY` each use one tag for every subtype (an `INT4RANGE` and a `DATERANGE`, a
`POINT` and a `POLYGON`); the value's text shows which it is.

ARRAY element type (protocol 1.2, `minor >= 2`). For an `ARRAY` column the server sets the high
bit and carries the element type in the low 7 bits: `type_tag = 0x80 | element_tag`, where
`element_tag` is the element's own scalar tag from the table above. So `INT[]` is `0x82`, `TEXT[]` is
`0x85`, `TIMESTAMPTZ[]` is `0x8B`. A client recovers the element type as `tag & 0x7F` when `tag & 0x80`
is set, and decodes the (canonical-text) `{…}` array's elements at that type instead of as text. The
message layout is unchanged (still one byte per column); a `minor < 2` connection receives the plain
`0x0F` `ARRAY` tag (elements stay text), so this is backward-compatible. The element types that may
appear are the array-element scalars (`BOOL`, `INT`, `FLOAT`, `TEXT`, `DATE`, `TIME`, `TIMESTAMP`,
`TIMESTAMPTZ`, `UUID`); a client that does not recognise `0x80 | x` SHOULD treat the column as `ARRAY`.

The type metadata for an extended-query statement is reported by `Describe(Portal)` the same way
(§10): `RowDescriptionTyped` at `minor >= 1`, otherwise `RowDescription`.

### 9.3 Several statements in one query

A `Query` may hold several statements separated by `;`. A `;` inside a string, a quoted
identifier, a dollar-quoted body or a comment does not separate statements, and an empty statement
(`;;`, or a trailing `;`) is ignored. A query holding no statement at all (empty, only `;`, or only
comments) is an error, `42601`, except inside an extended-query pipeline outside a transaction
block (§10.2): there it ends the pipeline's implicit transaction as a query that succeeds would,
committing the statements before it, and gets only its `ReadyForQuery`. The protocol has no
message for an empty query, which is why it gets an error, but unlike every other error this one
leaves an open transaction block as it was: inside a healthy block the status stays `T` and a later
`COMMIT` commits, inside a failed block it stays `E`. An unterminated comment (`/* c`) is a syntax
error, not an empty query. Otherwise the server:

1. parses every statement first. If any fails to parse, it sends that `Error` and `ReadyForQuery`
   and runs nothing.
2. runs the statements in order. Each sends its own result as in §9 (`RowDescription`, `DataRow`s,
   `CommandComplete`). The first statement that fails sends its `Error`, and the statements after it
   do not run.
3. sends one `ReadyForQuery` at the end.

Transactions:

- Outside a transaction block, the statements run in one implicit transaction, committed after the
  last one succeeds. An error rolls back everything the query ran, so either all of it takes effect
  or none of it does.
- `BEGIN` in the string turns the implicit transaction into an ordinary transaction block, which
  keeps the statements already run and stays open after the query (status `T`) until a `COMMIT` or
  `ROLLBACK`. `BEGIN` with options (`ISOLATION LEVEL`, `READ ONLY`) after another statement is
  refused with `25001`, because the transaction has already started; put it first.
- `COMMIT` or `ROLLBACK` in the string ends the implicit transaction at that point; the statements
  after it run in a new implicit transaction.
- `SAVEPOINT`, `RELEASE SAVEPOINT` and `ROLLBACK TO SAVEPOINT` need a transaction block, so in an
  implicit transaction they fail with `25P01`. After a `BEGIN` in the same string they work as usual.
  So do `COMMIT AND CHAIN` and `ROLLBACK AND CHAIN`: in an implicit transaction they fail with
  `25P01`, and after a `BEGIN` they end the block and open the next one, in which the statements
  after them run (status `T` after the query).
- Inside a transaction block (opened by an earlier query or earlier in the string), the statements
  run in that block, and an error leaves it failed (status `E`), exactly as a single statement's
  error would.
- Statements that cannot run inside a transaction block (`CREATE DATABASE`, `DROP DATABASE`,
  `CHECKPOINT`) fail inside a multi-statement query for the same reason. Send them on their own.
- A `NOTIFY` in an implicit transaction is delivered when it commits and dropped if it rolls back.
- `PREPARE TRANSACTION` needs a transaction block too: in an implicit transaction it fails with
  `25P01`. After a `BEGIN` in the same string it prepares the block and ends it, as on its own, and
  the statements after it run in a new implicit transaction. `COMMIT PREPARED` and
  `ROLLBACK PREPARED` cannot run inside a transaction block, so like `CHECKPOINT` they fail
  (`25001`) inside a multi-statement query; send them on their own.
- Each statement's notices (§9.4) come right before its own `CommandComplete` or `Error`.

`COPY` cannot be one of several statements, because its data exchange (§12) needs a query of its
own: such a query is refused with `0A000` and runs nothing.

The extended protocol (§10) takes exactly one statement: a `Parse` of SQL holding more than one
fails with `42601` when the statement is described or executed. So does a `Parse` of SQL holding
none (only `;` or comments, or nothing): the `Describe` of its portal or its `Execute` gets
`42601`, and the server skips to `Sync` as after any error (§10.2). Inside a transaction block
that error leaves the block as it was, as for an empty simple query, when the only messages the
server skips after it are `Describe`, `Execute` or `Close` messages of statements or portals that
exist and hold no statement themselves (the rest of the empty statement, say). When it skips any
other message before `Sync` (a `Query`, `Parse` or `Bind`, or a `Describe`, `Execute` or `Close` of
a statement or portal that holds a statement or does not exist), part of what the client sent did
not run, and the block fails as after any other error: status `E` at the `ReadyForQuery`, later
statements get `25P02`, `COMMIT` rolls back, and `ROLLBACK TO SAVEPOINT` recovers it. A failed
block stays failed. Outside a block that error rolls back the pipeline's implicit transaction like
any other. For a `Describe` or `Execute`, a statement or portal that a `Close` sent before it in
the pipeline closed does not exist, also when the server skipped that `Close`: after the error, a
`Close` of the empty statement followed by a `Describe` of it before `Sync` fails the block, while
a second `Close` of it does not. A `Describe` of the statement itself answers
`ParameterDescription` and `NoData`.

### 9.4 Notices (protocol 1.3)
A statement may send its client notices besides its result: `DROP TABLE IF EXISTS` of a table that
is not there, `CREATE TABLE IF NOT EXISTS` of one that is, a procedure's `RAISE NOTICE`. On a
connection that negotiated effective `minor >= 3` each one arrives as

Backend → `NoticeResponse` (`N`): `[ severity:Str ][ code:Str ][ message:Str ]`

with `Str` as in §4.2. `severity` is one of `NOTICE`, `WARNING` or `INFO`; `code` is a 5-character
SQLSTATE: `00000` when the notice reports nothing wrong, `01000` for a `RAISE WARNING`, the code a
`RAISE ... USING ERRCODE` names, otherwise the code the statement would have failed with had it not
been told to skip (`42P07` for a `CREATE TABLE IF NOT EXISTS` of an existing table, `42P06` for a
schema, `42701` for a column). The frame has no field for a `RAISE`'s `DETAIL` or `HINT`, which
are not sent.

Ordering. A statement's notices come immediately before its own `CommandComplete`, after every
`DataRow` it sends, or immediately before its `Error` when it fails after raising them. This holds
on every path: a simple query, each statement of a multi-statement query (§9.3), and the extended
protocol (§10), where they are sent by the `Execute` that completes the portal, so a paginated
portal (`max_rows > 0`) delivers them with its last page, ahead of the `CommandComplete`. A
statement that fails still enters the skip-until-`Sync` state after its notices. Notices never
appear inside a COPY sub-protocol exchange (§12), between `CopyInResponse`/`CopyOutResponse` and the
closing `CommandComplete`.

One statement sends at most 1000 notices. Past that the rest are dropped and one closing
`WARNING` (`01000`, `<n> more notices were dropped (at most 1000 are kept)`) says how many, so a
`RAISE NOTICE` in a long loop cannot flood the connection.

A connection at `minor < 3` never receives a `NoticeResponse`: its byte stream is exactly what it
was before notices existed, and the notices are dropped. A client SHOULD surface notices to its user
(a log line, a callback) and MUST NOT treat one as an error.

### 9.5 Column metadata (protocol 1.4)
On a connection that negotiated effective `minor >= 4`, every statement that describes its result
columns (a query, `RETURNING`, `FETCH`, `EXECUTE`, `SHOW`, a `CALL` with output parameters, and
`Describe` of a portal or statement) sends `RowDescriptionMeta` in place of `RowDescription` /
`RowDescriptionTyped`:

Backend → `RowDescriptionMeta` (`m`):

```
[ count:u16 ]
repeated count times:
    [ column_name:Str ]
    [ type_tag:u8 ]                 // as in RowDescriptionTyped (§9.2), element-typed arrays included
    [ meta_len:u16 ]                // the length of the bytes below
    [ type_modifier:i32 ]           // -1 when the type has none
    [ flags:u8 ]                    // bits 0-1 nullability, bit 2 identity
    [ schema:Str ][ table:Str ][ column:Str ]   // the source table column; empty when none
```

A client reads `meta_len` bytes for the fields after the tag and parses the fields it knows; a later
revision may append fields there, which an older client passes over.

- `type_modifier`: `NUMERIC(p, s)` is `(p << 16) | s`; `VARCHAR(n)`, `CHAR(n)`, `BIT(n)`,
  `BIT VARYING(n)` are `n`; `VECTOR(n)` is its dimension; any other type, a type declared without
  one (`NUMERIC`, `VARCHAR`), a `TIMESTAMP(p)` (its precision is not kept) and an array (its
  elements carry none) are `-1`.
- nullability (`flags & 0b11`): `0` unknown, `1` not null (a source column declared `NOT NULL`,
  a primary key's included, that no outer join can pad), `2` nullable.
- identity (`flags & 0b100`): the source column takes its values from a sequence it owns (a
  `GENERATED ... AS IDENTITY` or `SERIAL` column).
- source: an output column that reads a table column as it is (through filters, joins, grouping,
  sorting, a common table expression) carries that table's schema, name and column; an expression,
  a constant, an aggregate, a set operation's column, a column of a common table expression computed
  once on its own (`MATERIALIZED`, or one that writes), `SHOW`'s and a `CALL`'s carry empty strings
  and unknown nullability. A view's column carries the column of the table the view reads. The
  column a `USING` or `NATURAL` join merges carries the left table's column in an inner or left
  join, the right table's in a right join, and no source in a full join, where either side fills it.
  A `FETCH`'s and an `EXECUTE`'s described columns carry types but no source.

## 10. Extended query (prepared statements)

The extended-query protocol separates parse, bind, and execute, enabling prepared statements,
positional parameters (`$1`, `$2`, …), and per-column result formats. Messages:

| msg        | type | payload                                                                          |
| ---------- | ---- | -------------------------------------------------------------------------------- |
| `Parse`    | `P`  | `[ name:Str ][ sql:Str ][ pt_count:u16 ][ param_type_tags:bytes ]`               |
| `Bind`     | `B`  | `[ portal:Str ][ statement:Str ][ params:Fields ][ fmt_count:u16 ][ result_format:u16 ]* ]` |
| `Describe` | `D`  | `[ target:u8 ('S'|'P') ][ name:Str ]`                                            |
| `Execute`  | `E`  | `[ portal:Str ][ max_rows:u32 ]`                                                 |
| `Sync`     | `Y`  | (empty)                                                                           |
| `Close`    | `C`  | `[ target:u8 ('S'|'P') ][ name:Str ]`                                            |

Backend replies: `ParseComplete` (`1`), `BindComplete` (`2`), `CloseComplete` (`3`),
`ParameterDescription` (`t`: `[ count:u16 ]`), `NoData` (`n`), `RowDescription` (`T`),
`DataRow` (`D`), `PortalSuspended` (`z`), `CommandComplete` (`C`), `ReadyForQuery` (`Z`).

### 10.1 Flow
1. `Parse` stores SQL under a statement name (empty `name` = the unnamed statement). The server
   replies `ParseComplete`. `param_types` declares each placeholder's type as a §9.2 type tag, in
   order (`$1` first). It MAY be empty or shorter than the number of placeholders; a placeholder
   with no tag, or tag `0x00`, has its type inferred from its value text (§10.4). `Parse` does
   not analyze the SQL: a mistake in it, such as a quoted literal that does not read as the type
   of the column it is assigned to (`22P02`, `22003`), is reported when its portal is described or
   executed, as any extended-query error is (§10.2). A `Parse` that names a statement already
   prepared on the connection replaces it, as a `Parse` of the unnamed statement does; the SQL
   `PREPARE` of a name in use is refused (`42P05`).
2. `Bind` creates a portal from a statement plus parameter values and result-format codes. The
   server replies `BindComplete`. `params` is a `Fields` list (§4.3); each present field is the
   parameter's value in text format (§10.4). An empty `portal`/`statement` name is the unnamed
   one.
3. `Describe` asks for metadata without running the statement (no side effects):
   - `target = 'S'` (Statement): server replies `ParameterDescription` (number of `$n`
     placeholders) then `NoData` (row shape is reported per-portal). At effective `minor >= 4`
     the statement is analyzed without parameter values: the server replies
     `ParameterDescription` with each parameter's type tag (§10.5), then `RowDescriptionMeta`
     (§9.5) when the statement returns rows whose shape the analysis settles, else `NoData`. A
     parameter is typed by its declared tag, else by where it is used (the column it is compared
     with or assigned to, the parameter of the routine it is passed to: `SELECT f($1, $2)` with
     `f(a INT, b INT)` types both as `INT`, and `CALL p($1, NULL)` types `$1` by `p`'s parameter
     and describes the row of `p`'s `OUT` and `INOUT` parameters); one nothing types gets `0x00`.
     A statement the analysis cannot settle (it fails, or reads a cursor or a prepared statement)
     describes as `NoData`, and its error, if any, comes at `Execute`. `Parse` itself still does
     no analysis.
   - `target = 'P'` (Portal): server replies `RowDescription` (row-returning) or `NoData`.
     A portal over `FETCH` is described with the columns of the cursor it reads, so the cursor
     must already be declared; `DECLARE`, `MOVE` and `CLOSE` describe as `NoData`. A portal over a
     SQL-level `EXECUTE name(...)` is described with the columns of the statement `PREPARE` stored.
   - An error while describing behaves like any other extended-query error (§10.2), and inside a
     transaction block it also fails the block (`ReadyForQuery` status `E`), except the `42601` of
     a portal whose SQL holds no statement, which fails the block only in the cases §9.3 lists.
   - Inside a transaction block the portal is described in that block's transaction, so it sees
     what the block has done and not yet committed (a table it created, the owner and grants that
     come with it), exactly as `Execute` will. In a failed block, `Describe` fails with `25P02`,
     except for `COMMIT`, `ROLLBACK`, `ROLLBACK TO SAVEPOINT` and `PREPARE TRANSACTION`, which
     are still allowed there and describe as `NoData`, and a portal whose SQL holds no statement,
     which answers `42601` as its `Execute` would (§9.3). A driver that describes every
     statement can therefore end a failed block over the extended protocol: its `COMMIT` answers
     `ROLLBACK`.
4. `Execute` runs the portal (lazily, exactly once — caching the result) and streams up to
   `max_rows` `DataRow`s (`max_rows = 0` = all). If the cap is hit with rows remaining, the server
   sends `PortalSuspended`; a later `Execute` on the same portal resumes draining. When the
   portal drains fully the server sends `CommandComplete`. `Execute` does not repeat
   `RowDescription`; that comes from `Describe`. Cursor statements (`DECLARE`, `FETCH`, `MOVE`,
   `CLOSE`) and SQL-level `PREPARE` / `EXECUTE` / `DEALLOCATE` use the connection's cursors and
   prepared statements whatever the `max_rows` and result formats: a `FETCH` or `EXECUTE` honours
   both like any row-returning statement, and the formats given for a statement that returns no
   rows (`DECLARE`, say) are ignored.
5. `Sync` ends the pipeline; the server replies `ReadyForQuery`. `Sync` also clears the failed
   state (§10.2) and ends the pipeline's implicit transaction (§10.2).
6. `Close` frees a statement (`'S'`) or portal (`'P'`); the server replies `CloseComplete`.
7. A portal lives until the transaction it was made in ends. Inside a transaction block that is
   the block's `COMMIT` or `ROLLBACK` (or a `PREPARE TRANSACTION`), wherever it runs, even from a
   portal earlier in the same pipeline. Outside a block it is the implicit transaction that the
   next `Sync` or simple `Query` ends, so the portal can be executed again within its pipeline but
   not after it. A `BEGIN` in the pipeline turns that transaction into a block, and the portal
   lives on with the block. `ROLLBACK TO SAVEPOINT` drops every portal made since that savepoint;
   a portal made under a savepoint that was released belongs to the enclosing level. Since a
   portal's result is computed in full by its first `Execute`, together with any row locks it
   takes, a portal counts as made when it first runs: one bound before a savepoint but first
   executed after it is dropped by a `ROLLBACK TO` that savepoint. A portal that holds no
   statement never runs (its `Execute` answers `42601`), so it counts as made when it is bound. A
   simple `Query` runs in the unnamed portal, so it also drops the client's unnamed portal. An
   `Execute` or `Describe` of a portal that does not exist fails with `34000` and, inside a block,
   fails the block. In a failed
   block an `Execute` of a suspended portal fails with `25P02` instead of returning rows it read
   earlier. Prepared statements are not portals: they stay until `Close` or the end of the
   connection.

### 10.2 Error semantics — skip-until-Sync
If any extended-query message errors, the server sends an `Error`, then ignores all subsequent
extended-query messages until the next `Sync` (which replies `ReadyForQuery` and resets). This
lets a client pipeline a batch and recover cleanly at the next `Sync` boundary. A simple `Query`
sent after the error and before the `Sync` is skipped too, without a reply.

Outside a transaction block, the statements a pipeline executes between one `Sync` and the next run
in one implicit transaction, as the statements of a multi-statement query do (§9.3). `Sync` commits
it. When a statement fails, the server skips to `Sync` as above and `Sync` rolls the implicit
transaction back, so none of the statements the pipeline ran since the previous `Sync` takes
effect: four `INSERT`s sent with one `Sync`, the third of them violating a unique key, leave no row.
Other sessions see the pipeline's changes once its `Sync` has committed them. A client that wants
each statement applied on its own, whatever happens to the next one, sends a `Sync` after each.

- `BEGIN` in the pipeline turns the implicit transaction into an ordinary transaction block, which
  keeps the statements already run and stays open after `Sync` (status `T`). `BEGIN` with options
  (`ISOLATION LEVEL`, `READ ONLY`) after another statement of the pipeline is refused with `25001`;
  send it first.
- `COMMIT` or `ROLLBACK` in the pipeline ends the implicit transaction at that point; the statements
  after it run in a new implicit transaction.
- `SAVEPOINT`, `RELEASE SAVEPOINT`, `ROLLBACK TO SAVEPOINT`, `PREPARE TRANSACTION`,
  `COMMIT AND CHAIN` and `ROLLBACK AND CHAIN` need a transaction block, so after another statement
  of the pipeline they fail with `25P01`.
- Statements that cannot run inside a transaction block (`CREATE DATABASE`, `DROP DATABASE`,
  `COMMIT PREPARED`, `ROLLBACK PREPARED`, `CHECKPOINT`) run on their own when no statement of the
  pipeline ran before them. After one did they fail, with `25001` (`55000` for `CHECKPOINT`, which
  needs every transaction ended).
- A simple `Query` sent before the pipeline's `Sync` runs in the implicit transaction and ends it,
  as `Sync` would: when every statement of the query succeeds the pipeline's statements and the
  query's are committed together, and when one fails all of them are rolled back. The query gets its
  own `ReadyForQuery`; the `Sync` after it starts and ends an empty group. `BEGIN` in the query turns
  the implicit transaction into a transaction block, as above.
- Inside a transaction block the statements run in that block, and an error leaves it failed
  (status `E`), as a single statement's error does.

Inside a transaction block every error leaves the block failed (status `E` at the next
`ReadyForQuery`), whichever message drew it: a `Bind` of an unknown statement, a `Describe` of an
unknown portal, or the `Execute` of any statement, `SET`, `RESET` and `SHOW` included. The one
exception is the `42601` of SQL that holds no statement (§9.3), which leaves the block as it was
unless the server then skips, before `Sync`, a `Query`, `Parse` or `Bind`, or a `Describe`,
`Execute` or `Close` of a statement or portal that holds a statement or does not exist (for a
`Describe` or `Execute`, one closed by an earlier `Close` of the pipeline does not exist, even when
the server skipped that `Close`).
In a failed block every statement but `COMMIT`, `ROLLBACK`, `ROLLBACK TO SAVEPOINT` and
`PREPARE TRANSACTION` is refused with `25P02`, through either protocol.

A statement of the group that meets a write conflict (`40001`, or `40P01`) fails the group like any
other error, but the server first tries to run the whole group again, from the statement that
opened its implicit transaction, with the auto-commit retry's budget (`max_autocommit_retries`) and
back-off. It does so only while the client has received none of the group's replies, which the
server holds until it has to wait for more messages or the replies pass 64 KiB, only when every
statement of the group is a `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `VALUES`, `TABLE` or `WITH`
query and the group's messages total at most 8 MiB, and only when the conflict came from the engine
and the failed attempt did nothing a rollback does not undo (an advisory lock taken or released, a
sequence set, a session's statement cancelled, wherever the call was made). The client then sees the
replies of the attempt that succeeded only. Otherwise the client gets the error, nothing of the
group was applied, and the client retries the group. A `CancelRequest` that arrives while the group
is being retried, or a `statement_timeout` counted from the start of the group's first attempt,
ends the retries, and the group fails with `57014` instead. A lone statement followed by its `Sync`
is retried as an auto-commit statement, under the same rules.

### 10.3 Result-column format codes (`Bind`)
The `result_formats` list (`0` = text, `1` = binary) selects per-column output encoding:
- empty → every column is text;
- one code → it applies to all columns;
- N codes → one per output column (a missing/extra entry defaults to text).
Any code other than `1` is treated as text. Binary fields use §11.2.

### 10.4 Parameter binding
Parameter values in `Bind` arrive in text format (the same bytes a text `DataRow` carries, §11.1).
Each is bound by the type `Parse` declared for its placeholder:

| declared tag | bound as |
| --- | --- |
| `TEXT` (`0x05`) | text, whatever the value looks like (`"00123"` stays `00123`) |
| `INT` (`0x02`), `FLOAT` (`0x03`), `BOOL` (`0x01`) | exactly that type; a value that is not one (`"abc"` for `INT`) is refused with `22023` |
| `NUMERIC`, `BYTES`, `DATE`, `TIME`, `TIMETZ`, `TIMESTAMP`, `TIMESTAMPTZ`, `INTERVAL`, `UUID`, `JSON`, `MACADDR`, `MACADDR8`, `INET`, `CIDR`, `TSVECTOR`, `TSQUERY`, `XML` | the value text cast to that type, exactly as `CAST('…' AS type)` would convert it |
| `BIT`, `VARBIT` (`0x14`, `0x15`) | cast to `VARBIT` (the declared width is not in the tag). It assigns into a `BIT(n)` or `BIT VARYING(n)` column and compares with one; the column's width is checked when the row is written, as for a literal (`22026` for a `BIT(n)` length mismatch, `22001` for a `BIT VARYING(n)` overflow) |
| `RANGE` (`0x16`), `GEOMETRY` (`0x18`) | as with no tag: the subtype is not in the tag, so the value is typed where it is used |
| `ARRAY` (`0x0F`, or `0x80 \| element`), `VECTOR` (`0x10`) | text, converted where it is used (an assignment to an array or vector column) |
| none, or `0x00` | inferred from the text: integer, then float, then boolean (`true`/`t`/`TRUE`, `false`/`f`/`FALSE`), else text |

A tag outside §9.2 is refused with `22023`. `NULL` is the `Fields` NULL marker whatever the declared
type. Inference keeps clients that declare no types working, but it reads a numeric-looking value
meant for a `TEXT` column as a number; clients SHOULD declare their parameters' types.

### 10.5 Parameter types (protocol 1.4)
At effective `minor >= 4`, `ParameterDescription` follows its count with one type tag per
parameter: `[ count:u16 ][ type_tag:u8 ]*count`, the tags as in §9.2 (`0x80 | element` for an array
parameter whose element type is known), `0x00` for a parameter nothing types. A `minor < 4`
connection receives the count alone. A client tells the two apart by the bytes after the count.

A `NULL` passed to a routine parameter takes the parameter's declared type at every minor, so a
portal bound with `NULL`s (`SELECT f($1, $2)` with both bound `NULL`) describes and executes.

## 11. Value formats

A `DataRow`/`Bind` field is either `NULL` (the `Fields` present-byte `0`) or a byte run in one of
two formats. The column's declared type (from `RowDescription` + the schema) tells the client how
to interpret the bytes.

### 11.1 Text format (default)
A human-readable UTF-8 rendering:

| type        | text rendering                                  |
| ----------- | ----------------------------------------------- |
| `BOOL`      | `true` / `false`                                |
| `INT`       | decimal, e.g. `-42`                             |
| `FLOAT`     | shortest round-trip decimal                     |
| `NUMERIC`   | canonical decimal text                          |
| `DATE`      | `YYYY-MM-DD`                                     |
| `TIME` / `TIMETZ` | canonical time text (`TIMETZ` keeps its entered zone: `13:45:30+07`) |
| `TIMESTAMP` / `TIMESTAMPTZ` | canonical timestamp text          |
| `INTERVAL`  | canonical interval text                         |
| `UUID`      | canonical `8-4-4-4-12` hex text                 |
| `TEXT`      | the string verbatim                             |
| `JSON`      | a `json` value's text as stored; a `jsonb` value's display text, keys sorted with a space after each `:` and `,` (`{"a": 1, "b": [1, 2]}`) |
| `ARRAY`     | canonical `{...}` braced array text             |
| `VECTOR`    | canonical `[..]` text                           |

### 11.2 Binary format (negotiated via `Bind` result-format `1`)
A compact fixed layout, big-endian throughout. `NULL` carries no bytes (only its `Fields` marker).

| type           | binary layout                                                                                             |
| -------------- | --------------------------------------------------------------------------------------------------------- |
| `BOOL`         | 1 byte: `0x01` true, `0x00` false                                                                         |
| `INT`          | `i64`, 8 bytes big-endian                                                                                 |
| `FLOAT`        | IEEE-754 `f64` bit pattern, 8 bytes big-endian                                                            |
| `NUMERIC`      | canonical decimal text, UTF-8 (lossless at arbitrary precision)                                           |
| `DATE`         | `i32` days since 1970-01-01, 4 bytes big-endian                                                           |
| `TIME`         | `i64` microseconds since midnight, 8 bytes big-endian                                                     |
| `TIMETZ`       | `local micros:i64` ‖ `zone secs west of UTC:i32` (12 bytes, big-endian)                                   |
| `TIMESTAMP`    | `i64` microseconds since the epoch, 8 bytes big-endian                                                    |
| `TIMESTAMPTZ`  | `i64` microseconds since the epoch (UTC), 8 bytes big-endian                                              |
| `INTERVAL`     | `months:i32` ‖ `days:i32` ‖ `micros:i64` (16 bytes, each big-endian)                                      |
| `UUID`         | the 16 bytes verbatim                                                                                     |
| `TEXT`         | UTF-8 bytes verbatim (text and binary coincide)                                                           |
| `JSON`         | the same text as the text format: a `json` value's text as stored, a `jsonb` value's display text, UTF-8 |
| `ARRAY`        | canonical `{...}` array text, UTF-8                                                                       |
| `VECTOR`       | canonical `[..]` text, UTF-8                                                                              |
| `BYTES`        | the raw bytes                                                                                             |
| `MACADDR`      | the 6 address bytes in transmission order                                                                 |
| `MACADDR8`     | the 8 address bytes in transmission order                                                                 |
| `INET`/`CIDR`  | `flags:u8` (bit 0 CIDR, bit 1 IPv6), `masklen:u8`, then 4 or 16 address bytes                             |
| `BIT`/`VARBIT` | `bit count:u32` **little-endian**, then the bits packed most significant first, the last byte zero-padded |
| `RANGE`        | `element kind:u8`, `flags:u8`, then each finite bound (see below)                                         |
| `GEOMETRY`     | canonical text, UTF-8                                                                                     |
| `TSVECTOR`     | canonical text, UTF-8                                                                                     |
| `TSQUERY`      | canonical text, UTF-8                                                                                     |
| `XML`          | canonical text, UTF-8                                                                                     |
| enum           | the label text, UTF-8                                                                                     |

`NUMERIC`, `JSON`, `ARRAY`, and `VECTOR` use their text even in binary mode because they
are arbitrary-precision / arbitrary-length: text is the lossless representation and avoids a
precision- or shape-dependent layout. Because `RowDescription` + schema disambiguate the column
type, the shared 8-byte layout of `TIME`/`TIMESTAMP`/`TIMESTAMPTZ` is unambiguous.

A `RANGE` value's element kind is `0` int, `1` numeric, `2` date, `3` timestamp, `4` timestamptz.
Its flags byte sets bit 0 for an empty range, bits 1 and 2 for an infinite lower and upper bound, and
bits 3 and 4 for an inclusive lower and upper bound. An empty range has no bounds; otherwise each
finite bound follows, lower first, in the storage layout of its element, which is
**little-endian**: an `i64` for int, timestamp and timestamptz, an `i32` day count for date, and for
numeric a 16-byte `i128` mantissa then a 1-byte scale. The `BIT` count and the range bounds are the
two little-endian exceptions to this section.

## 12. COPY sub-protocol

Triggered when a simple `Query` is `COPY … FROM STDIN` or `COPY … TO STDOUT`. The stream is in
the statement's format: text or CSV (`overall_format` `0`), or binary (`overall_format` `1`, §12.4)
for `WITH (FORMAT binary)` or the keyword form `... STDIN BINARY`. (`COPY` over an RLS-enabled
table by a role its policies apply to is refused with an `Error`: fail-closed, no policy bypass.)

Inside a transaction block, `COPY` runs in the block's transaction like any other statement: it
sees tables the block created, its rows are undone by the block's `ROLLBACK`, and a failed `COPY`
leaves the block failed. In a failed block it is refused with `25P02` before any data is exchanged.
Outside a block each `COPY` commits on its own.

### 12.1 `COPY … FROM STDIN` (client uploads)
1. server → `CopyInResponse` (`G`): `[ overall_format:u8 ][ columns:u16 ]` (0 = text, 1 = binary).
   `columns` is the number of columns each row loads: the listed columns, else the table's. It is
   `0` when the table cannot be resolved; the load then reports the error after `CopyDone`.
2. client → zero or more `CopyData` (`d`): `[ raw bytes ]` — each may carry any number of whole
   or partial data lines; the server reassembles.
3. client → `CopyDone` (`c`) to finish, or `CopyFail` (`f`): `[ message:Str ]` to abort.
4. server → `CommandComplete` (`COPY <count>`) on success, or `Error`, then `ReadyForQuery`.

The server caps cumulative buffered bytes at `copy_from_max_bytes` (default 1 GiB, §17). On
overflow it stops buffering, frees what it held, and keeps reading until `CopyDone`/`CopyFail` to
stay in protocol sync, then reports an `Error`. Split larger loads into multiple statements.

### 12.2 `COPY … TO STDOUT` (server downloads)
1. server → `CopyOutResponse` (`H`): `[ overall_format:u8 ][ columns:u16 ]` (0 = text, 1 = binary).
   `columns` is the number of columns each row carries: the listed columns, the table's, or the
   query's output for `COPY (query) TO STDOUT`.
2. server → one or more `CopyData` (`d`): `[ raw bytes ]`.
3. server → `CopyDone` (`c`).
4. server → `CommandComplete` (`COPY <count>`), then `ReadyForQuery`.

### 12.3 Stray COPY/SASL messages
A `CopyData`/`CopyDone`/`CopyFail`/SASL message arriving outside its exchange is stray (a client
bug) and is harmlessly ignored — every frame is length-delimited, so dropping one cannot desync the
stream.

### 12.4 Binary stream format
A binary `COPY` carries one stream, the same in both directions. The `CopyData` frames are only
transport: the stream may be cut into frames at any byte, and the server joins them before reading.
All integers are big-endian.

| part    | layout |
| ------- | ------ |
| header  | the 11-byte signature `4E 55 53 41 43 4F 50 59 FF 0D 0A` (`NUSACOPY`, then `0xFF`, `\r`, `\n`), then `flags:u32`, then `extension length:u32` followed by that many extension bytes |
| row     | `field count:i16`, then for each field `length:i32` and that many bytes; length `-1` is SQL `NULL` and has no bytes |
| trailer | `field count = -1` as an `i16`, the last two bytes of the stream |

No flag is defined; the server writes `0` and refuses a stream with any flag bit set. It writes an
empty header extension and skips one it reads. The `0xFF` byte and the `\r\n` pair in the signature
expose a channel that strips the high bit or rewrites line endings.

Each row has one field per column of the column list (all columns, in table order, when the
statement names none; the projection's columns for `COPY (query) TO STDOUT`), in that order. A
field's bytes are the value's §11.2 binary layout, so a client decodes a binary `COPY` field and a
binary result column the same way. On load, each field is read at its target column's type: an
`INT` column takes the 8-byte `i64` and a `DATE` column the 4-byte `i32`, while a type whose binary
form is its canonical text is converted from that text as a text-format `COPY` would convert it.
A column left out of the column list takes its default.

The load refuses, before committing anything, with:

- `22P04` a signature that does not match, a set flag bit, a stream that ends inside the header, a
  row or a field, a row whose field count is not the column count, a negative length other than
  `-1`, a fixed-width field of the wrong width, a stream with no trailer, or bytes after the trailer;
- `22021` a text-form field that is not valid UTF-8;
- `22008` a `TIME` or `TIMETZ` time of day outside one day, a zone offset of a day or more, or a
  `DATE`, `TIMESTAMP` or `TIMESTAMPTZ` outside the range the text form accepts;
- whatever a text-format load reports for a value its column refuses (`22P02` for a malformed
  numeric text, `23505` for a duplicate key, and so on).

A field is checked as strictly as the same value in text. A `RANGE` field is read back to its text
form and parsed by the column, so bounds out of order are refused just as the text `[10,1]` is, and a
discrete range sent as `(1,5]` is stored as `[2,6)`; a numeric bound whose scale byte is above 38
(including the reserved `NaN` marker) is `22P04`. A `DATE`, `TIMESTAMP` or `TIMESTAMPTZ` the text
form cannot spell (before year 0, for instance) is `22008`.

The DELIMITER, NULL, HEADER, QUOTE and ESCAPE options do not apply to the binary format and are
refused with it.

Compatibility note for the Rust crate: `BackendMessage::CopyInResponse` and
`BackendMessage::CopyOutResponse` gained a `format: u8` field carrying the overall-format byte (it
was decoded and dropped before). Code that builds these variants, or matches them by naming
`columns` without `..`, needs the new field; a match written `{ .. }` is unaffected.

## 13. Cancellation (out-of-band)

To cancel an in-flight statement, a client opens a fresh connection and, in place of
`Startup`, sends:

Frontend → `CancelRequest` (type `K`): `[ pid : u32 ][ secret : u32 ]` — the `(pid, secret)`
from the target connection's `BackendKeyData` (§8).

The server looks up the target by `pid`, trips its cancel token iff `secret` matches, then
closes the cancel connection with no reply (the requester just disconnects). The targeted
statement aborts cooperatively at its next scan/loop check point, surfacing as an `Error` on the
original connection. A wrong/unknown key cancels nothing. The `secret` being a CSPRNG value is what
stops an attacker cancelling a statement it never observed.

A `CancelRequest` arriving mid-session (not as the first frame) is stray and ignored.

## 14. Errors

Backend → `Error` (type `E`): `[ code : Str ][ message : Str ]`.

- `code` is a 5-character SQLSTATE, and its first two characters — the class — are what a client
  should branch on. A fault in the query reports its own class; `XX000` (`internal_error`) is
  reserved for a fault in the server. Clients MUST read the code as 5 characters and MUST NOT
  assume a specific value within a class, since a code may be refined to a more precise one in the
  same class.

  | Class | Meaning | Examples |
  | --- | --- | --- |
  | `00` | successful completion (notices only, never an `Error`) | `00000` a `NoticeResponse` that reports nothing wrong (§9.4) |
  | `01` | warning (notices, and an `Error` only from a `RAISE` that names a `01` code) | `01000` a `RAISE WARNING` notice |
  | `08` | connection exception | `08006` the connection failed while the statement was running |
  | `0A` | the server has not built this feature | `0A000` — see the note below on what this does and does not mean |
  | `0L` | invalid grantor | `0LP01` a grant option given to `PUBLIC`, which only roles can hold |
  | `21` | cardinality violation | `21000` a subquery returned more than one row where one was required |
  | `22` | data exception — a value the type cannot represent | `22012` division by zero, `22P02` unparseable text, `22007` bad date/time, `22008` date/time out of range, `22023` an argument value the function does not accept, `22P04` malformed COPY data |
  | `23` | integrity constraint violation | `23502` NOT NULL, `23505` unique, `23503` foreign key |
  | `25` | the transaction is in the wrong state for this statement | `25P02` transaction is aborted — send `ROLLBACK`; `25P01` no transaction is open; `25001` this statement cannot run here (inside a transaction block, or after a query has already run in it); `25006` the transaction is READ ONLY |
  | `26` | invalid SQL statement name | `26000` no such prepared statement — re-prepare it |
  | `27` | triggered data change violation | `27000` a `BEFORE` trigger skipped or re-keyed a row a referential action writes |
  | `2B` | dependent objects still exist | `2BP01` — resolve with `CASCADE` |
  | `2F` | SQL routine exception | `2F005` a function body finished without returning a value |
  | `34` | invalid cursor name | `34000` no such portal, or no such open cursor |
  | `3B` | savepoint exception | `3B001` no savepoint of that name in the transaction; like any error it fails an open block |
  | `3D` | invalid catalog (database) name | `3D000` |
  | `3F` | invalid schema name | `3F000` |
  | `40` | transaction rollback — **retryable** | `40001` serialization failure, `40P01` deadlock |
  | `42` | syntax error or access rule violation | `42601` syntax or a malformed statement, `42501` permission denied. **Not there:** `42P01` table, `42703` column, `42704` other named object (role, type, text-search configuration), `42883` function *or no form of it with these arguments*, `42P02` a `$n` never bound. **There but wrong:** `42809` right name, wrong kind of object, `42846` a cast between types with no conversion, `42P10` an invalid column reference, `42P16` an invalid table definition, `428C9` a value supplied for a `GENERATED ALWAYS` column. **Already there:** `42P07` table, `42701` column, `42710`/`42723` other object, `42P03` an open cursor of that name. **Wrong type or shape:** `42804` a type the context cannot take, `42P18` a type that cannot be inferred, `42803` an aggregate where the grouping does not allow one. Also `42602` an invalid name and `42P04` a database that already exists |
  | `44` | WITH CHECK OPTION violation | `44000` a row written through a view breaks its `CHECK OPTION` |
  | `53` | insufficient resources — **back off and retry** | `53300` too many connections; the server closes the connection after sending it |
  | `54` | program limit exceeded: the request must get smaller | `54000` a built-in limit (row cap, nesting depth, value size), `54001` stack depth limit exceeded, or a statement or value nested past its bound |
  | `55` | object not in a state the operation needs | `55006` object in use or reserved, `55P02` parameter cannot be changed now |
  | `57` | operator intervention | `57014` statement cancelled or timed out |
  | `58` | the environment failed, not the statement | `58030` an I/O error under the engine |
  | `P0` | raised by the user's own code | `P0001` `RAISE` from a procedure; a `RAISE ... USING ERRCODE` reports the code it names, in any class |
  | `XX` | internal error — the server's fault, not the caller's | `XX000` |

  The list is what the server emits today, not a closed set: a future version may add a class, and
  a client should treat an unrecognised one as it treats `XX`. Three notes worth having:

  - A client that retries should retry the whole class `40` — both `40001` and `40P01`, which is
    what the server's own retry helper does — and back off on `53300` rather than reconnecting at
    once. One that surfaces the error should distinguish class `42`/`22` (fix the query or the
    data) from `XX` (report it as a defect). On `25P02` there is nothing to retry until the
    transaction is ended: send `ROLLBACK` first.
  - `0A000` (`feature_not_supported`) means what it says, and a client may act on it: the statement
    is well formed and NusaDB has not built the construct, so a migration or compatibility tool can
    skip it and carry on. It is emitted **only** for that. An ordinary mistake — an unknown role, a
    call with the wrong number of arguments, a value out of range — reports its own class instead,
    so skipping on `0A000` will not skip past a statement that was simply wrong.
  - `26000` and `34000` are the two a pooler should watch: they say the *name* is gone, not that
    the statement was wrong. On `26000` re-prepare and retry; on `34000` re-issue `Bind` before
    `Execute`. `26000` now also answers the SQL-level `EXECUTE` / `DEALLOCATE` of a statement this
    session never prepared, so both spellings of the same mistake report the same code.

- `message` is human-readable. The frame has no other field: the `DETAIL` and `HINT` of a
  NusaScript `RAISE` are not sent.

An `Error` during a simple query is followed by `ReadyForQuery`. During extended query it triggers
skip-until-Sync (§10.2). During the handshake it precedes connection close.

## 15. Termination

Frontend → `Terminate` (type `X`): (empty) — politely closes the connection. The server also
treats a stray `Startup` mid-session as termination (rather than crashing). A clean EOF (socket
closed with no buffered partial frame) ends the connection normally; a partial frame at EOF is an
error.

## 16. Message reference

### 16.1 Frontend (client → server)

| type | name                   | payload                                                          |
| ---- | ---------------------- | --------------------------------------------------------------- |
| `S`  | Startup                | `magic:u32, major:u16, minor:u16, user:Str, database:Str`       |
| `Q`  | Query                  | `sql:Str`                                                        |
| `P`  | Parse                  | `name:Str, sql:Str, pt_count:u16, param_type_tags:bytes`        |
| `B`  | Bind                   | `portal:Str, statement:Str, params:Fields, fmt_count:u16, result_format:u16*` |
| `D`  | Describe               | `target:u8('S'/'P'), name:Str`                                  |
| `E`  | Execute                | `portal:Str, max_rows:u32`                                      |
| `Y`  | Sync                   | —                                                               |
| `C`  | Close                  | `target:u8('S'/'P'), name:Str`                                  |
| `p`  | SASLInitialResponse    | `mechanism:Str, data_len:u32, data:bytes`                       |
| `r`  | SASLResponse           | `data:bytes` (raw, frame-delimited)                             |
| `d`  | CopyData               | `data:bytes`                                                    |
| `c`  | CopyDone               | —                                                               |
| `f`  | CopyFail               | `message:Str`                                                   |
| `K`  | CancelRequest          | `pid:u32, secret:u32`                                           |
| `X`  | Terminate              | —                                                               |

### 16.2 Backend (server → client)

| type | name                  | payload                                                          |
| ---- | --------------------- | --------------------------------------------------------------- |
| `R`  | Authentication        | `sub_code:u32` + (sub-code-specific, §7.2): `AuthOk`=0; `AuthSasl`=10,`count:u16,mechanism:Str*`; `AuthSaslContinue`=11,`data:bytes`; `AuthSaslFinal`=12,`data:bytes` |
| `K`  | BackendKeyData        | `pid:u32, secret:u32`                                           |
| `Z`  | ReadyForQuery         | `status:u8('I'/'T'/'E')`                                        |
| `C`  | CommandComplete       | `tag:Str`                                                       |
| `E`  | Error                 | `code:Str(5), message:Str`                                      |
| `T`  | RowDescription        | `count:u16, column_name:Str*`                                  |
| `y`  | RowDescriptionTyped¹  | `count:u16, (column_name:Str, type_tag:u8)*`                   |
| `D`  | DataRow               | `Fields`                                                        |
| `1`  | ParseComplete         | —                                                               |
| `2`  | BindComplete          | —                                                               |
| `3`  | CloseComplete         | —                                                               |
| `t`  | ParameterDescription  | `count:u16`, then at `minor >= 4` `type_tag:u8` per parameter³  |
| `n`  | NoData                | —                                                               |
| `z`  | PortalSuspended       | —                                                               |
| `G`  | CopyInResponse        | `overall_format:u8 (0 text, 1 binary), columns:u16`            |
| `H`  | CopyOutResponse       | `overall_format:u8 (0 text, 1 binary), columns:u16`            |
| `d`  | CopyData              | `data:bytes`                                                    |
| `c`  | CopyDone              | —                                                               |
| `A`  | NotificationResponse  | `pid:u32, channel:Str, payload:Str`                             |
| `N`  | NoticeResponse²       | `severity:Str, code:Str(5), message:Str`                        |
| `m`  | RowDescriptionMeta³   | `count:u16, (column_name:Str, type_tag:u8, meta_len:u16, type_modifier:i32, flags:u8, schema:Str, table:Str, column:Str)*` |

> Type bytes overlap across directions by design (`K`, `C`, `D`, `d`, `c`, `E`). A decoder always
> knows its direction, so there is no ambiguity. `p`/`r` are SASL inbound; `S` is Startup inbound
> only.
>
> ¹ `RowDescriptionTyped` (`y`) is protocol 1.1: sent in place of `RowDescription`
> only on a connection that negotiated effective `minor >= 1` (§2, §9.2). A `minor = 0` connection
> never receives it, so the 1.0 byte stream is unchanged.
>
> ² `NoticeResponse` (`N`) is protocol 1.3: sent only on a connection that negotiated effective
> `minor >= 3`, ahead of the completion of the statement that raised it (§9.4). A `minor < 3`
> connection never receives it.
>
> ³ Protocol 1.4: `RowDescriptionMeta` (`m`) and the type tags of `ParameterDescription` are sent
> only on a connection that negotiated effective `minor >= 4` (§9.5, §10.5).

## 17. Limits & DoS guards (server defaults)

| guard                  | default      | effect                                                                 |
| ---------------------- | ------------ | ---------------------------------------------------------------------- |
| `MAX_FRAME_LEN`        | 256 MiB      | frames over this are rejected before allocation (`FrameTooLarge`)      |
| field count (`u16`)    | 65 535       | `DataRow`/`Bind`/`RowDescription` element counts; over → `FieldTooLarge` |
| field/string length (`u32`) | 4 GiB−1 | length-prefix width; over → `FieldTooLarge`                            |
| `handshake_timeout`    | 60 s         | bounds Startup + TLS + SCRAM; a stalled handshake is dropped (anti-slowloris) |
| `copy_from_max_bytes`  | 1 GiB        | cumulative `COPY FROM` buffer cap; over → abort with `Error`          |
| `idle_timeout`         | none         | optional; closes a connection idle between requests                    |
| `statement_timeout`    | none         | optional; cooperatively cancels a long statement                       |
| `max_connections`      | none         | optional; excess connections queue in the kernel backlog               |

These are server-side; a driver does not configure them but MUST handle the resulting `Error`/close.

## 18. Conformance checklist

A conforming client/driver MUST exercise and pass:

1. Framing: round-trip every message: `encode → decode` byte-identical; reject `len < 5`,
   `len > MAX_FRAME_LEN`; handle a partial frame (read-more).
2. Startup + version: correct magic/version; observe the `Error` + close on a major mismatch.
3. Trust auth: Startup → `AuthOk` → `BackendKeyData` → `ReadyForQuery(I)`.
4. SCRAM auth: full SASL exchange against RFC 7677 vectors; verify the `v=` server signature;
   reject a forged signature; observe generic failure on wrong password.
5. Simple query: `SELECT` → `RowDescription`/`DataRow*`/`CommandComplete`/`ReadyForQuery`;
   non-row statement → `CommandComplete` only; parse the affected-row tag.
6. Extended query: `Parse`/`Bind`/`Describe`/`Execute`/`Sync`; `ParameterDescription` count;
   `PortalSuspended` on `max_rows`; resume on re-`Execute`; `Close`.
7. Skip-until-Sync: an error mid-pipeline is followed by ignored messages until `Sync`.
8. Parameters: positional `$n` binding in text format, including `NULL`.
9. Result formats: request binary (`1`) and decode every type per §11.2; mixed/all/empty
   format lists.
10. COPY: `FROM STDIN` (incl. `CopyFail` abort and the byte cap) and `TO STDOUT`, in text, CSV
    and the §12.4 binary format.
11. Cancellation: open a second connection and `CancelRequest` an in-flight statement using the
    first connection's `(pid, secret)`; verify the target aborts and a wrong secret does nothing.
12. Errors & termination: decode `Error(code, message)`; `Terminate`; clean EOF.

A language-agnostic conformance runner drives these 12 categories, the reference client must pass
all of them, and every language driver must pass the same suite.

---

### Appendix A — implementation pointers (NusaDB tree)

| concern              | file                                            |
| -------------------- | ----------------------------------------------- |
| framing codec        | `crates/nusadb-wire/src/frame.rs`               |
| message taxonomy     | `crates/nusadb-wire/src/messages.rs`            |
| binary value codec   | `crates/nusadb-wire/src/value.rs`               |
| SCRAM / SASL         | `crates/nusadb-wire/src/auth/scram.rs`          |
| cancel registry      | `crates/nusadb-wire/src/cancel.rs`              |
| server state machine | `crates/nusadb-wire/src/server.rs`              |
| version / magic      | `crates/nusadb-wire/src/lib.rs`                 |
| parameter binding    | `crates/nusadb-sql/src/params.rs`               |
