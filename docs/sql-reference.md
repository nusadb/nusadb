# SQL Reference

Everything on this page is accepted by the current engine. Each section shows the syntax and a
runnable example; the examples are written to be pasted into `nusadb-cli` in order. Where NusaDB
deliberately behaves differently from what you may expect, that is called out in
[Behaviour worth knowing](#behaviour-worth-knowing) rather than hidden.

- [Statement index](#statement-index)
- [Data types](#data-types)
- [Creating and changing objects](#creating-and-changing-objects)
- [Inserting and changing rows](#inserting-and-changing-rows)
- [Querying](#querying)
- [Full-text search](#full-text-search)
- [Routines and triggers](#routines-and-triggers)
- [Prepared statements and cursors](#prepared-statements-and-cursors)
- [Transactions and locking](#transactions-and-locking)
- [Notifications](#notifications)
- [Maintenance](#maintenance)
- [Introspection](#introspection)
- [Functions](#functions)
- [Operators](#operators)
- [Access control](#access-control)
- [Session settings](#session-settings)
- [Error codes](#error-codes)
- [Behaviour worth knowing](#behaviour-worth-knowing)
- [Not accepted](#not-accepted)

---

## Statement index

A quick map from the statement you are looking for to the section that shows it.

| Statement | Section |
| --- | --- |
| `CREATE` / `ALTER` / `DROP TABLE`, `CREATE TEMP TABLE`, `CREATE TABLE AS`, `LIKE`, `INHERITS` | [Tables](#tables), [Altering](#altering) |
| `PARTITION BY`, `PARTITION OF`, `ATTACH` / `DETACH PARTITION` | [Partitioned tables](#partitioned-tables) |
| `CREATE` / `DROP INDEX` | [Indexes](#indexes) |
| `CREATE` / `DROP VIEW`, `CREATE MATERIALIZED VIEW`, `REFRESH` | [Views](#views-sequences-domains-schemas-databases) |
| `CREATE` / `DROP SEQUENCE`, `DOMAIN`, `TYPE`, `SCHEMA`, `DATABASE` | [Views, sequences, ...](#views-sequences-domains-schemas-databases) |
| `COMMENT ON` | [Comments](#comments) |
| `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `TRUNCATE`, `COPY` | [Inserting and changing rows](#inserting-and-changing-rows) |
| `SELECT` and all its clauses, `VALUES`, set operations | [Querying](#querying) |
| `EXPLAIN` | [Reading a plan](#reading-a-plan-explain) |
| `CREATE FUNCTION`, `CREATE PROCEDURE`, `CALL`, `DO` | [Routines and triggers](#routines-and-triggers) |
| `CREATE` / `ALTER` / `DROP TRIGGER` | [Triggers](#triggers) |
| `PREPARE`, `EXECUTE`, `DEALLOCATE`, parameters `$1..$n` | [Prepared statements](#prepared-statements) |
| `DECLARE`, `FETCH`, `MOVE`, `CLOSE` | [Cursors](#cursors) |
| `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `SET TRANSACTION` | [Transactions and locking](#transactions-and-locking) |
| `DEFERRABLE`, `INITIALLY DEFERRED`, `SET CONSTRAINTS`, `ALTER CONSTRAINT` | [Deferrable constraints](#deferrable-constraints) |
| `PREPARE TRANSACTION`, `COMMIT PREPARED`, `ROLLBACK PREPARED` | [Transactions and locking](#transactions-and-locking) |
| `SELECT ... FOR UPDATE`, `LOCK TABLE` | [Row and table locks](#row-and-table-locks) |
| `LISTEN`, `UNLISTEN`, `NOTIFY` | [Notifications](#notifications) |
| `ANALYZE`, `VACUUM`, `REINDEX`, `CLUSTER`, `CHECKPOINT`, `CREATE EXTENSION` | [Maintenance](#maintenance) |
| `SHOW TABLES`, `SHOW COLUMNS`, `DESCRIBE`, `information_schema` | [Introspection](#introspection) |
| `CREATE ROLE`, `GRANT`, `REVOKE`, `SET ROLE`, `CREATE POLICY` | [Access control](#access-control) |
| `SET`, `SHOW`, `RESET` | [Session settings](#session-settings) |

---

## Data types

### Numbers

| Type | Notes |
| --- | --- |
| `SMALLINT` / `INT` / `BIGINT` | 16 / 32 / 64-bit signed integers (`INT2`, `INT4`, `INT8`, `INTEGER` are accepted spellings) |
| `REAL` / `DOUBLE PRECISION` | IEEE-754 binary floating point (`FLOAT4`, `FLOAT8`, `FLOAT`) |
| `NUMERIC(p,s)` / `DECIMAL(p,s)` | exact base-10 decimal; use this for money |

```sql
CREATE TABLE amounts (
  qty   INT,
  ratio DOUBLE PRECISION,
  price NUMERIC(12,2)
);
INSERT INTO amounts VALUES (3, 0.5, 19.99);
SELECT qty * price AS total FROM amounts;
--  total
-- -------
--  59.97
```

Integer arithmetic that overflows is an error (`22003`), not a silent wrap. Division by zero is
`22012`. A value stored into or cast to `NUMERIC(p, s)` is rounded to `s` places; when it then needs
more than `p` digits it is refused with `22003` (`numeric field overflow: value exceeds NUMERIC(6,
2)`). That holds for an integer, a `NUMERIC`, a floating-point value and text, written with or
without an exponent (`'1.5e3'`), on every write path (`INSERT`, `UPDATE`, `COPY`, `MERGE`,
`ON CONFLICT`, an array element) and in a column default, a generated column, a domain or a
trigger's `NEW`. An array stored into a `NUMERIC(p, s)[]` column is checked element by element the
same way, but a cast of an array to `NUMERIC(p, s)[]` (`CAST(ARRAY[1234.5] AS NUMERIC(5,2)[])`) does
not check or round its elements.

A `NUMERIC` holds 38 significant digits and magnitudes below about 1.7e38: a larger number is
`22003` (`value overflows numeric format`) even for an unconstrained `NUMERIC`, and fractional
digits past what fits are rounded. A number written with more than 16383 places after the point,
or more than 131072 digits before it, once its exponent is applied (`'1e-16384'`, `'1e131072'`)
overflows the format itself: it is `22003` (`value overflows numeric format`) whatever the declared
precision, however small or large it is. An exponent of any size is read without fault. A float
`NaN` becomes the numeric `NaN`; an infinity has no `NUMERIC` form and is `22003`. Text that is not
a number at all is `22P02` (`invalid input syntax for type numeric: "abc"`).

Date and time arithmetic that leaves the representable range (a timestamp or date plus an
interval, an interval sum or product whose months, days or time no longer fit) is an error too
(`22008`), never a clamped or wrapped value.

### Auto-incrementing columns

`SERIAL`, `BIGSERIAL`, `SMALLSERIAL` and the standard `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY`
all create a column backed by its own sequence (`<table>_<column>_seq`). An omitted value takes the
next number; the column is implicitly `NOT NULL`. An identity column declared `SMALLINT` or `INT`
takes values up to that type's maximum (32767 or 2147483647): past it, an omitted value is refused
with `2200H` (`nextval: reached maximum value of sequence "t_id_seq" (2147483647)`) rather than a
value the column cannot hold, and the sequence does not move. The bound follows the column's type,
so `ALTER TABLE ... ALTER COLUMN id TYPE BIGINT` lifts it (the next row takes the next number) and
a rolled-back `ALTER` leaves it in place. Narrowing the type is refused with `22023` while the
sequence has already handed out a value the new type cannot hold. That holds for a `SERIAL` column
too: once narrowed it stops at its new type's maximum like an identity column, so the change is
refused at the `ALTER` rather than at the next insert. A sequence altered to `CYCLE` at a bound inside the type's range wraps there, in
either direction; one whose bound lies past the type's range stops at the type's maximum or
minimum instead (`2200H`). The increment and `CYCLE` this check uses are the sequence's recorded
definition, the one `information_schema.sequences` shows, read only once the column's last value
sits at an edge of the type's range. A sequence whose increment is larger than one can jump from
inside the range past its edge: that draw is refused after it was taken, so its value is skipped.
After a rolled-back `ALTER SEQUENCE` (see below) the recorded definition can differ from what the
sequence does, and a value past the type's range is then also refused after it was drawn. The
bound applies to values the column draws; a `nextval` called directly on the sequence is held only by the sequence's own
`MAXVALUE`. `SERIAL`, `BIGSERIAL` and `SMALLSERIAL` columns all hold 64-bit values (see
[`SERIAL` columns are `integer`](#serial-columns-are-integer)), and so do their sequences, so a
`SMALLSERIAL` goes past 32767. A single identity sequence option in parentheses (`(START WITH 10)`,
`(MAXVALUE 5)`) is accepted and ignored; two or more (`(START WITH 10 INCREMENT BY 5)`) are a
syntax error (`42601`). Set them with `ALTER SEQUENCE` after the table is created.

```sql
CREATE TABLE tickets (
  id   BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  note TEXT
);
INSERT INTO tickets (note) VALUES ('first'), ('second') RETURNING id;
--  id
-- ----
--   1
--   2
```

### Column defaults that draw from a sequence

A column may also take its values from a sequence you create yourself, by naming it in the
default. Schemas written by other systems and common dump forms declare columns this way, often
with the name cast to `regclass`, which means the same:

```sql
CREATE SEQUENCE order_no START 1000;
CREATE TABLE orders2 (
  id   BIGINT NOT NULL DEFAULT nextval('order_no'::regclass),
  ref  TEXT DEFAULT 'ORD-' || nextval('order_no'),
  note TEXT
);
INSERT INTO orders2 (note) VALUES ('a'), ('b') RETURNING id, ref;
--   id  |   ref
-- ------+----------
--  1000 | ORD-1001
--  1002 | ORD-1003
```

Every row that takes the default draws a value of its own, the way a `SERIAL` column does: each
row of a multi-row `INSERT`, an explicit `DEFAULT` cell, `INSERT ... DEFAULT VALUES`, `INSERT ...
SELECT`, `COPY ... FROM`, the insert arm of `ON CONFLICT` and of `MERGE`, `UPDATE ... SET id =
DEFAULT`, and every existing row when `ALTER TABLE ... ADD COLUMN` adds such a column. A default
that does more than call `nextval`, like `ref` above, is evaluated for each row too. Every
sequence call in it is made for each such row, a call in a `CASE` or `COALESCE` branch the row
does not take included, so such a call still moves its sequence. Values are never handed out
twice, also to sessions inserting at the same time or to two tables sharing the sequence, and a
rolled-back insert keeps the values it drew, so the next row leaves a gap.

The sequence is bound when the default is declared. `CREATE TABLE`, `ALTER TABLE ... ADD COLUMN`
and `ALTER COLUMN ... SET DEFAULT` look the name up once, the way the declaring session looks up
any sequence name: a qualified name (`'app.ids'`) in its schema, an unqualified one among the
session's temporary sequences and then through its `search_path`, and a quoted part (`'"OrderNo"'`)
as written. The default is stored with the sequence it found, schema-qualified, so
`information_schema.columns.column_default` shows `nextval('public.order_no'::REGCLASS)` for the
`id` column above and `'ORD-' || nextval('public.order_no')` for `ref` (a part that needs quotes
keeps them: `nextval('public."OrderNo"')`). Every row that takes the default draws from that
sequence, whatever the `search_path` or temporary sequences of the session writing the row, so a
writer cannot point the default at a sequence of its own. The name must be a plain quoted string
literal right inside the call, optionally cast to `regclass` (`nextval('s')`,
`nextval('s'::regclass)`, `nextval(CAST('s' AS regclass))`): a name the default computes
(`nextval(lower('S'))`) or writes any other way is refused (`0A000`), and so is a temporary
sequence in the default of a table that is not in that session's temporary schema, and a default
that calls both a sequence function and an advisory-lock function. A default naming a sequence that does not exist is refused when it is
declared (`42704`: `sequence "order_no" does not exist`). Only the sequence functions of a default
are called for each row; an advisory-lock function in a default is refused when a row takes it
(`0A000`), as before.

The sequence stays yours. An explicit value for the column is stored as given and does not move
the sequence (a `SERIAL` or identity column moves its own sequence past it), and dropping the
default or the table leaves the sequence in place. Taking the default needs `USAGE` or `UPDATE` on
the sequence, as calling `nextval` does (see [Access control](#access-control)); `DROP SEQUENCE`
refuses a sequence a default is bound to unless given `CASCADE` (see
[Sequences](#views-sequences-domains-schemas-databases)). The value is held to the column's type
like any value written to it; the sequence's own `MAXVALUE` is the only bound a draw is judged by.

A default stored by an earlier release keeps the name as it was written. A qualified name there is
that schema's sequence; an unqualified one is read as the sequence of that name in the table's own
schema, and failing that in `public`, never one found through the writing session's `search_path`
or temporary schema. A row that takes such a default when neither exists is refused with `42704`,
while a row that gives the column a value is written. Declaring the default again
(`ALTER COLUMN ... SET DEFAULT`) stores it bound.

### Text and binary

| Type | Notes |
| --- | --- |
| `TEXT` | variable length, no limit |
| `VARCHAR(n)` | variable length, rejected past `n` characters (`22001`) |
| `CHAR(n)` | fixed width, also written `CHARACTER(n)` or `bpchar(n)`; see [`CHAR(n)`](#fixed-width-characters-charn) |
| `BYTEA` | binary, written as `'\xDEADBEEF'` |

```sql
SELECT 'hello' || ' ' || 'world' AS greeting,
       length('héllo')           AS chars,
       octet_length('héllo')     AS bytes,
       '\xdeadbeef'::BYTEA       AS blob,
       encode('\xdeadbeef'::BYTEA, 'base64') AS b64;
```

A quote inside a literal is doubled: `'it''s'`. Dollar quoting — `$$ ... $$` or a tagged
`$tag$ ... $tag$` — is an ordinary string literal usable anywhere a quoted string is (routine
bodies included): no escape processing at all, so quotes and backslashes pass through verbatim,
and a tagged form can contain `$$` itself.

### Booleans and UUIDs

```sql
SELECT TRUE AS t,
       'f'::BOOLEAN                              AS parsed,
       gen_random_uuid()                         AS fresh,
       uuidv7()                                  AS time_ordered,
       '5b8f0b3e-2c4d-4f7a-9d1e-1a2b3c4d5e6f'::UUID AS fixed;
```

### Dates, times and intervals

| Type | Example literal |
| --- | --- |
| `DATE` | `DATE '2026-08-30'` |
| `TIME` / `TIME WITH TIME ZONE` | `TIME '14:30:00'` |
| `TIMESTAMP` | `TIMESTAMP '2026-08-30 14:30:00'` |
| `TIMESTAMPTZ` | `TIMESTAMPTZ '2026-08-30 14:30:00+07'` |
| `INTERVAL` | `INTERVAL '1 day 2 hours'`, `INTERVAL '90 minutes'`, `INTERVAL '250 ms'` |

```sql
SELECT now()                                   AS instant,
       date_trunc('month', DATE '2026-08-30')  AS month_start,
       EXTRACT(dow FROM DATE '2026-08-30')     AS day_of_week,
       DATE '2026-08-30' + INTERVAL '10 days'  AS later,
       age(TIMESTAMP '2026-08-30', TIMESTAMP '2020-01-01') AS elapsed,
       to_char(now(), 'YYYY-MM-DD HH24:MI')    AS formatted;
```

`TIMESTAMP(p)`, `TIMESTAMPTZ(p)`, `TIME(p)` and `TIMETZ(p)` keep `p` fractional digits of a second,
from 0 to 6; without `p`, or with a larger one, they keep six. A cast to such a type and every write
to such a column (`INSERT`, `UPDATE`, `ON CONFLICT DO UPDATE`, `COPY`, a default, a stored generated
column, a column of a domain over such a type, the rows `ALTER TABLE ... ADD COLUMN` fills) round the
value to `p` digits, so `'2026-08-30 23:59:59.6'::timestamp(0)` is `2026-08-31 00:00:00` and
`'23:59:59.9'::time(0)` is `24:00:00`. An exact half rounds away from midnight for a time of day, and
away from `2000-01-01 00:00:00` for a timestamp: `'2010-06-15 12:00:00.5'::timestamp(0)` is
`2010-06-15 12:00:01`, but `'1985-06-15 12:00:00.5'::timestamp(0)` is `1985-06-15 12:00:00`. `ALTER COLUMN ... TYPE
TIMESTAMP(p)` rounds the rows the column holds. A column an earlier release created with a
precision kept no record of it: its rows stay as stored and new values keep six digits until
`ALTER COLUMN ... TYPE` gives it the precision again. `INTERVAL(p)` is not accepted.

An interval literal counts any of `year`, `month`, `week`, `day`, `hour`, `minute`, `second`,
`millisecond` (`ms`, `msec`) and `microsecond` (`us`, `usec`), singular or plural, and an
`HH:MM:SS` clock. A time may give its hour with one digit (`TIME '3:16:17'`). A `DATE` read from
text that also carries a time of day (`'2024-01-01 10:00'`) keeps the date part.

Date and time arithmetic:

| Expression | Result |
| --- | --- |
| `date + integer`, `date - integer` | `DATE`, whole days later or earlier |
| `date - date` | `INTEGER`, the number of days between |
| `date + time` | `TIMESTAMP` at that time of day |
| `date + interval`, `timestamp + interval` | `TIMESTAMP` (a `TIMESTAMPTZ` stays one) |
| `timestamp - timestamp` | `INTERVAL` |
| `time + interval`, `time - interval` | `TIME`, wrapping around midnight |
| `interval * number`, `interval / number` | `INTERVAL` |

Multiplying or dividing an interval by a fractional number carries the fractions down: the months
truncate toward zero and the fractional month becomes days at 30 days per month, the days truncate
and the fractional day becomes time at 24 hours per day, and the time rounds to the microsecond.
Nothing carries upward. So `INTERVAL '1 mon' * 1.5` is `1 mon 15 days`, `INTERVAL '1 day' / 3` is
`08:00:00`, and `INTERVAL '23:59:59' * 2` is `47:59:58`. `sum` adds intervals field by field, and
`avg` divides that sum by the count with the same carry.

`DATE`, `TIMESTAMP` and `TIMESTAMPTZ` mix without a cast. A `DATE` becomes a `TIMESTAMP` at
midnight, and a `DATE` or `TIMESTAMP` becomes a `TIMESTAMPTZ` read in the session time zone, wherever
two of them meet: comparisons, `BETWEEN`, `IN`, `CASE`, `COALESCE`, `NULLIF`, `greatest`/`least`,
`ARRAY[...]`, `VALUES` and `UNION`/`INTERSECT`/`EXCEPT`. So `COALESCE(max(ts), CURRENT_TIMESTAMP)` is
a `TIMESTAMPTZ`, and `ts BETWEEN $1 AND $2` takes `DATE` bounds as midnight.

The session time zone defaults to UTC and can be changed with `SET TIME ZONE` (equivalently
`SET timezone = ...`). Supported zones are `UTC`/`GMT` and fixed offsets: a bare `'+07'` means
seven hours east, a colon form such as `'+05:30'` follows the POSIX convention (five and a half
hours *west*), and a number or `INTERVAL` value counts hours east. `SET TIME ZONE LOCAL`,
`SET TIME ZONE DEFAULT`, `RESET timezone` and `RESET TIME ZONE` restore UTC. The zone shifts how `timestamptz`
values render and how input without an explicit offset is read, along with `CURRENT_TIME`,
`CURRENT_DATE`, `LOCALTIMESTAMP`, wall-clock casts, `EXTRACT`, `date_trunc`, and `to_char`.
Region names such as `'Asia/Jakarta'` are refused: they need a time-zone database (daylight-saving
rules) that the engine does not carry. `AT TIME ZONE` accepts `UTC` and numeric offsets such as
`+07:00` under the same rule.

```sql
SET TIME ZONE '+07';
SELECT TIMESTAMPTZ '2026-08-30 12:00:00+00';  -- 2026-08-30 19:00:00+07
SELECT TIMESTAMPTZ '2026-08-30 12:00:00';     -- read as +07 wall time
SHOW timezone;                                -- <+07>-07
RESET timezone;
```

### JSON

`JSON` keeps the text it is given, checked to be JSON: key order, white space, the spelling of
numbers, escapes and a key given twice all come back as written. `JSONB` stores the parsed value:
keys sorted, the last of a key given twice, numbers normalized. See
[How JSON is stored](#how-json-is-stored).

```sql
SELECT '{"b": 1,  "a": 1e2, "b": 2}'::json;    -- {"b": 1,  "a": 1e2, "b": 2}
SELECT '{"b": 1,  "a": 1e2, "b": 2}'::jsonb;   -- {"a": 100, "b": 2}
```

```sql
CREATE TABLE docs (id INT PRIMARY KEY, body JSONB);
INSERT INTO docs VALUES (1, '{"user":{"name":"ana","tags":["a","b"]},"active":true}');

SELECT body -> 'user' ->> 'name'                AS name,
       body #>> '{user,tags,0}'                 AS first_tag,
       body @> '{"active":true}'                AS is_active,
       jsonb_exists(body, 'active')             AS has_key,     -- the ? operator, as a function
       jsonb_path_query_first(body, '$.user.tags[*]') AS tag
FROM   docs;

-- Build and modify
SELECT jsonb_build_object('id', id, 'name', body -> 'user' ->> 'name') FROM docs;
UPDATE docs SET body = jsonb_set(body, '{user,name}', '"budi"') WHERE id = 1;

-- Expand: one row per element / per key (a set-returning function goes in the select list)
SELECT id, jsonb_array_elements_text(body #> '{user,tags}') AS tag FROM docs;
SELECT id, jsonb_object_keys(body) AS key FROM docs;
```

The `?` operator is not available because `?` is reserved for query parameters; use
`jsonb_exists(doc, key)` instead.

### Arrays

Arrays of any scalar type, one-dimensional or multidimensional. `INT[][]` names the same
type as `INT[]`: the declared number of dimensions is documentation, and a column of either
spelling stores an array of any depth. A multidimensional value is rectangular — every
sub-array at a level has the same length — and a ragged value such as `ARRAY[[1,2],[3]]` or
`'{{1,2},{3}}'` is refused.

```sql
CREATE TABLE posts (id INT, tags TEXT[]);
INSERT INTO posts VALUES (1, ARRAY['rust','db']), (2, '{"sql"}');

SELECT id, tags[1] AS first, cardinality(tags) AS n
FROM   posts
WHERE  tags @> ARRAY['rust'] OR 'sql' = ANY(tags);

SELECT id, unnest(tags) AS tag FROM posts;                       -- one row per element
SELECT * FROM unnest(ARRAY['a','b']) WITH ORDINALITY AS u(tag, n);

SELECT array_append(tags, 'new'), array_to_string(tags, ', '), string_to_array('a,b', ',')
FROM   posts;
SELECT ARRAY[1,2] || ARRAY[3] AS joined, ARRAY[1,2] && ARRAY[2,9] AS overlaps, ARRAY[1] <@ ARRAY[1,2] AS contained;
```

Multidimensional values nest in both the constructor and the text form, subscript one
dimension per `[i]`, and flatten through `unnest`. A subscript that stops short of a scalar
(`grid[1]` on a two-dimensional value) is `NULL`; a slice keeps the outer dimension.

```sql
CREATE TABLE boards (id INT, grid INT[][]);
INSERT INTO boards VALUES (1, ARRAY[[1,2],[3,4]]), (2, '{{5,6,7}}');

SELECT id, grid, grid[2][1], array_ndims(grid), array_dims(grid), array_length(grid, 2)
FROM   boards;                       -- {{1,2},{3,4}}  3  2  [1:2][1:2]  2

SELECT ARRAY[['1','2']]::INT[][];    -- a cast converts every leaf
```

`||` with an array on one side is `array_cat` (two arrays), `array_append` (array, element) or
`array_prepend` (element, array). A NULL element is added like any other, a NULL array counts as
an empty one, and only two NULL arrays give NULL: `ARRAY['x'] || NULL::text` is `{x,NULL}`,
`NULL::text[] || 'x'` is `{x}`, and `ARRAY[1] || NULL` (an untyped NULL, read as an array) is `{1}`.

Element search, append, overlap, containment and `= ANY` are defined over one dimension
and are refused on a multidimensional operand.

In an expression, an array element has the stored type of the declared element, not its width
or precision: a `SMALLINT[]`, `INT[]` and `BIGINT[]` array all hold integers, and a
`NUMERIC(10,2)[]` array holds `NUMERIC` values. So a `BIGINT` value works with an `INT[]` or
`BIGINT[]` array in `||`, `= ANY` / `ALL`, `array_append`, `array_prepend`, `array_position`,
`array_remove` and `array_replace`, as does a `NUMERIC(10,4)` value with a `NUMERIC(5,2)[]` array,
and the result is not limited (`ia || 9000000000` is `{1,2,9000000000}`).

Stored into a column, each element takes the column's declared element type, on every write path
(`INSERT`, `COPY`, `UPDATE`, `MERGE`, upserts): in a `SMALLINT[]` or `INTEGER[]` column an element
out of range is refused with `22003`, and in a `NUMERIC(p, s)[]` column each element is rounded to
`s` places, `22003` when it then needs more than `p` digits. `ALTER COLUMN ... TYPE` to such a type
checks the existing elements the same way. The text form of an integer array reads each element
as 64 bits, so `'{2147483648}'` goes into a `BIGINT[]` column (and what `COPY ... TO` writes for one
loads back with `COPY ... FROM`), while the narrower columns refuse it as above. A cast does the
same: `'{2147483648}'::BIGINT[]` and `ARRAY['2147483648']::BIGINT[]` are arrays of that value,
`'{3000000000}'::INT[]` and `'{40000}'::SMALLINT[]` are `22003`, and `'{1.234}'::NUMERIC(5,2)[]`
is `{1.23}`. The length of a `VARCHAR(n)[]` element is not checked.

`SHOW COLUMNS` and `information_schema.columns` report the element type an array column was
declared with: `SMALLINT[]`, `INT[]` and `BIGINT[]` (`udt_name` `_int2`, `_int4`, `_int8`), and
`NUMERIC(p,s)[]`. A `SMALLINT[]` or `INT[]` column created by a release before 0.1.0-beta.17 was
never held to its element width; it keeps 64-bit elements and reports itself as `BIGINT[]`.

A string literal compared with an array takes the array's type, so `tags = '{a,b}'` compares two
arrays. An array, like any value of a type written as a string (a range, `INET`, `XML`, a geometric
type and the others listed under [Triggers](#triggers)), may be stored into a `TEXT` column, which
keeps its text form. Other non-text values (a number, a date) still need an explicit cast to `TEXT`.

### Ranges

`INT4RANGE`, `INT8RANGE`, `NUMRANGE`, `DATERANGE`, `TSRANGE`, `TSTZRANGE`.

```sql
SELECT int4range(1, 10)                       AS r,          -- [1,10)
       int4range(1, 10, '[]')                 AS closed,
       int4range(1,10) @> 5                   AS contains,
       int4range(1,10) && int4range(5,20)     AS overlaps,
       lower(int4range(1,10))                 AS lo,
       int4range(1,5) + int4range(4,9)        AS merged,
       isempty(int4range(5,5))                AS empty;
```

### Network and MAC addresses

`INET`, `CIDR`, `MACADDR`, `MACADDR8`.

```sql
SELECT '192.168.1.5/24'::INET            AS addr,
       host('192.168.1.5/24'::INET)      AS just_host,
       masklen('192.168.1.5/24'::INET)   AS bits,
       network('192.168.1.5/24'::INET)   AS net,
       '192.168.1.0/24'::CIDR >> '192.168.1.5'::INET AS contains,
       '08:00:2b:01:02:03'::MACADDR      AS mac;
```

### Bit strings

`BIT(n)` and `BIT VARYING(n)`, with literals `B'1011'` and `X'0f'`.

```sql
SELECT B'1011' & B'1101'  AS and_,
       B'1011' | B'1101'  AS or_,
       ~B'1011'           AS not_,
       B'1011' << 1       AS shifted,
       length(B'1011')    AS len;
```

A bit string of either kind can be stored in a column of either kind. `BIT(n)` takes exactly `n`
bits (`22026` otherwise) and `BIT VARYING(n)` at most `n` (`22001` otherwise); storing a value never
pads or truncates it. An explicit cast does: `B'10101'::bit(3)` is `101`, `B'1'::bit(3)` is `100`.
The two kinds compare with each other whatever their lengths.

```sql
CREATE TABLE flags (v BIT VARYING(8), f BIT(3));
INSERT INTO flags (v) VALUES (B'101');       -- ok
INSERT INTO flags (f) VALUES (B'1010');      -- ERROR 22026
INSERT INTO flags (v) VALUES (B'101010101'); -- ERROR 22001
```

### Geometric types

`POINT`, `BOX`, `CIRCLE`, `LSEG`, `LINE`, `PATH`, `POLYGON`.

```sql
CREATE TABLE places (id INT, at POINT, area POLYGON);
INSERT INTO places VALUES (1, '(1,2)', '((0,0),(0,4),(4,4),(4,0))');

SELECT id FROM places WHERE area @> at;      -- point inside polygon
SELECT area('((0,0),(2,3))'::BOX) AS box_area, '((0,0),(3,4))'::LSEG AS segment;
```

### XML

Stored verbatim and validated as well-formed on cast or store; malformed input is a hard error.

```sql
SELECT '<a>1</a>'::XML                       AS doc,
       xml_is_well_formed('<a>1</a>')        AS ok,
       xmlconcat('<a/>'::XML, '<b/>'::XML)   AS joined;
```

### Vectors

`VECTOR(n)` with four distance operators and an HNSW index.

```sql
CREATE TABLE items (id INT PRIMARY KEY, emb VECTOR(3));
INSERT INTO items VALUES (1, '[1,0,0]'), (2, '[0,1,0]');

CREATE INDEX items_emb ON items USING hnsw (emb vector_cosine_ops);

SET hnsw_ef_search = 100;                    -- higher trades latency for recall
SELECT id, emb <=> '[1,0,0]' AS distance
FROM   items ORDER BY distance LIMIT 5;
```

Operators: `<->` L2, `<=>` cosine, `<#>` negative inner product, `<+>` L1. Operator classes:
`vector_l2_ops`, `vector_cosine_ops`, `vector_ip_ops`, `vector_l1_ops`. An index answers only the
metric its operator class declared, so build one index per metric you query; `EXPLAIN` says
whether a query used the index or fell back to an exact scan. An index belongs to the table it was
created on, in its schema: a table of the same name elsewhere, a temporary one included, does not
use it, and dropping that table leaves it in place. The graph of an index on a permanent table is
saved so a restart loads it; on a temporary table it stays in memory only, like the table's rows.
An index keeps the dimension its column had when the index was created: once `ALTER COLUMN ...
TYPE` gives the column another dimension, searches are answered by an exact scan (`EXPLAIN` still
names the index) until the index is dropped and created again, which `REINDEX` does not do.

The functions `l2_distance`, `cosine_distance`, `inner_product` and `l1_distance` compute the same
distances (`inner_product` the dot product itself), and `vector_dims` and `vector_norm` take one
vector. A quoted literal stands for a vector wherever one goes, as `'[1,0,0]'` does in the example:
beside a vector of a declared dimension it takes that dimension, and anywhere else, or cast to
`vector` without one (`'[1,0,0]'::vector`), the dimension it spells. A literal of another dimension
than the vector it meets is refused with `22P02` naming both (`expected 3 dimensions, not 2`), one
that does not read as a vector with `22P02` (`invalid input syntax for type vector`), and two
vectors of declared, different dimensions with `42804`. No vector has zero dimensions: `'[]'`, or
any value of no components read as a vector, is refused with `22P02` (`a vector must have at least
1 dimension`). A vector whose dimension only its value tells, such as a cast of a text column
(`q::vector`), is checked when it runs: a distance between it and a vector of another dimension is
refused with `22023`, in a nearest-neighbour search (`ORDER BY emb <-> q::vector LIMIT k`) too,
with or without an index, and assigning it to a column of another dimension with `22P02`. A `NULL`
argument makes the distance `NULL`.

### Enumerated and composite types

```sql
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE TYPE point3 AS (x INT, y INT, z INT);

CREATE TABLE t (id INT, m mood, p point3);
INSERT INTO t VALUES (1, 'happy', '(1,2,3)');
SELECT m, p FROM t;
--    m    |    p
-- --------+---------
--  happy  | (1,2,3)

DROP TABLE t;
DROP TYPE point3;
```

A type or a domain lives in a schema, as a table does. `CREATE TYPE app.mood ...` makes it in
`app`, and an unqualified `CREATE TYPE` or `CREATE DOMAIN` makes it in the current schema, where an
unqualified `CREATE TABLE` puts a table; either needs `CREATE` on that schema (`42501`), and a
temporary schema holds no type (`0A000`). A column type, a cast (`'ok'::app.mood`), a composite
field, `DROP`, `COMMENT ON` and `ALTER ... OWNER TO` take the name as `schema.name`, or bare: then
the first schema of the `search_path` holding a type of that name is the one meant, the default
schema last, and a name no schema holds is refused with `42704`. Two schemas may each hold a type of
one name, so `'ok'::mood` can read as another type under another `search_path`, but a column keeps
the type it was created with. A type or domain name may not hold a dot (`42602`), since it would
read as a schema's.

The current schema is the first schema of the `search_path` that exists, so under the default
path a role with a schema of its own name makes an unqualified type or domain there, not in
`public`, as it does a table; earlier releases always made it in `public`. Write `public.mood` to
keep that placement.

A view, a row-level security policy and a materialized view name the types they named when they were
made: an unqualified type name in their text is bound then, as their table names are, and the
`search_path` of the session reading the view, filtered by the policy, or refreshing or writing
under the materialized view plays no part, so another role cannot put a type of its own in front of
the one the definition read. A view or policy an earlier release made reads such a name as the
default schema's type. A column default, a generated column and a trigger's `WHEN` are stored with
each unqualified type name written with the schema the declaring session's `search_path` found it in
(`'a'::mood` is kept as `'a'::app.mood` when `app` comes first), so the row a later session writes
gets the value the declaration read, whatever that session's path. A name found in `public`, or
found nowhere on the path but in `public`, is kept as written and reads as `public`'s type. The body
of a routine and a trigger's action statement bind their type names when they are made too, by the
record they keep (see Routines and triggers), so neither does the path of the session calling the
routine or firing the trigger decide which type they name.

A statement that gives a column or a composite field a type and a `DROP TYPE` (or `DROP SCHEMA
... CASCADE`) of that type in another transaction never both go on: whichever comes second is
refused with `40001`, or with `2BP01` once the column is committed.

```sql
CREATE SCHEMA app;
CREATE TYPE app.mood AS ENUM ('calm', 'busy');
CREATE TABLE app.log (m app.mood);
SET search_path = app, public;
SELECT 'busy'::mood;            -- app.mood
DROP SCHEMA app CASCADE;        -- takes app.log and app.mood
```

A type of the default schema whose name holds a dot, made by an earlier release, keeps working
under its quoted name (`"app.e"`), is never reached as `app.e`, and while it exists schema `app`
cannot get a type `e` (`42710`); dropping it frees the name.

An enum value outside its label list is rejected on insert (`22P02`). Enum comparison and
`MIN` / `MAX` follow the declaration order of the labels, not the label text, and mixing two
different enum types in a comparison, `CASE`, `COALESCE`, `GREATEST` / `LEAST` or `NULLIF` is
refused (`42883` / `42846`) rather than compared by position.

A composite value is written as `ROW(...)` or in its `'(a,b,c)'` text form, and a single field is
read back with `(value).field`:

```sql
CREATE TYPE pair AS (x INT, y TEXT);
CREATE TABLE cpx (id INT, p pair);
INSERT INTO cpx VALUES (1, ROW(7, 'seven')::pair), (2, '(8,eight)'::pair);

SELECT id, (p).x, (p).y FROM cpx ORDER BY id;
--  id | x | y
-- ----+---+-------
--   1 | 7 | seven
--   2 | 8 | eight

UPDATE cpx SET p = ROW(70, 'seventy')::pair WHERE (p).x = 7;
DELETE FROM cpx WHERE (p).x = 8;
```

`(value).*` expands a composite value into one column per field, named after the field. It is a
`SELECT`-list item only and takes no alias. A positional `ORDER BY n` counts the expanded columns;
a positional `GROUP BY n` counts the items as written, so it cannot name a `(value).*` item:

```sql
SELECT id, (p).* FROM cpx ORDER BY id;
--  id | x | y
-- ----+---+-------
--   1 | 7 | seven
```

The fields of every composite type are listed in `information_schema.attributes` (`udt_schema`,
`udt_name`, `attribute_name`, `ordinal_position`, `data_type`, the length, precision and scale
columns, and `attribute_udt_schema` and `attribute_udt_name`, which name the type of a field of
a composite type; for a field of a built-in type the schema is null and the name is the type as
written), and the types themselves, with their schemas, in
`information_schema.user_defined_types`. Types carry no privileges, so
every role can read both.

A bare `ROW(a, b)` with no cast is an anonymous record: it renders in the canonical text form
(`(1,"a b")`), compares field by field, and its fields are read as `.f1 .. .fN`:

```sql
SELECT ROW(1, 'a b') AS r, (ROW(1, 'a')).f2 AS second;
--        r        | second
-- ---------------+-------
--  (1,"a b")     | a
SELECT (ROW(1, 'a')).f3;
-- ERROR 42703: could not identify column "f3" in record data type
```

A row value can be compared (`ROW(a, b) = ROW(1, 'x')`) and counted, but not aggregated by
`sum` / `min` / `max`.

A field can be of another composite type. In the text form the nested value is quoted like any
text, and field access chains through the levels:

```sql
CREATE TYPE inner_t AS (x INT, t TEXT);
CREATE TYPE outer_t AS (y inner_t, z INT);
CREATE TABLE nested (v outer_t);
INSERT INTO nested VALUES (ROW(ROW(1, 'a b')::inner_t, 2)::outer_t), ('("(10,x)",3)');

SELECT v, (v).y.x FROM nested;
--          v          | x
-- --------------------+----
--  ("(1,""a b"")",2)  |  1
--  ("(10,x)",3)       | 10
```

Text input is checked against every level (`'("(abc,x)",3)'` is refused), a comparison orders a
nested field by its own fields, and a type another composite type uses cannot be dropped (`2BP01`).
A field can also be any built-in type whose text form needs quoting, such as `BYTEA`, `INTERVAL` or
an array: `'("\\x01","1 day","{1,2}")'::cx` reads back as it was written. Arrays of a composite
type are not supported yet.

`ORDER BY` a composite column sorts by its text form, not field by field.

---

## Creating and changing objects

### Tables

```sql
CREATE TABLE customers (
  id       BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  email    TEXT NOT NULL UNIQUE,
  country  TEXT DEFAULT 'ID',
  spend    NUMERIC(12,2) CHECK (spend >= 0),
  tax      NUMERIC(12,2) GENERATED ALWAYS AS (spend * 0.11) STORED,
  joined   TIMESTAMPTZ DEFAULT now()
);

CREATE TABLE orders (
  id       BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  customer BIGINT REFERENCES customers (id) ON DELETE CASCADE,
  total    NUMERIC(12,2),
  placed   TIMESTAMPTZ DEFAULT now(),
  CONSTRAINT total_positive CHECK (total > 0)
);

CREATE TABLE IF NOT EXISTS archive (LIKE orders);   -- copy the shape, not the rows
CREATE TABLE archive2 (LIKE orders INCLUDING ALL);  -- also defaults, checks, keys, indexes
CREATE TABLE recent AS SELECT * FROM orders WHERE total > 100;
DROP TABLE IF EXISTS recent;
```

`CREATE TABLE ... AS` and `SELECT ... INTO` give each column the type of the value the query
returns: a column read straight from a table keeps its type, a count, a sum of `SMALLINT` or
`INTEGER` values, `row_number()` and `rank()` are `BIGINT`, and a character column is `TEXT`. A
`SMALLINT` or `INTEGER` column of the new table refuses a value outside its range (`22003`), as a
declared one does. A table made this way by a release before 0.1.0-beta.22 keeps its columns: an
`INTEGER` column of a count or a sum there takes any 64-bit value, as it did.

`LIKE` needs `SELECT` on the whole source table: a grant on some of its columns is not enough, since
the copy reads the definition of every column. The bare `LIKE` copies columns with their types,
widths and `NOT NULL`. The options add more:
`INCLUDING DEFAULTS` (a `SERIAL` column's default keeps drawing from the source's sequence, with the
inserting role's privileges on it; an identity column is not a default and is not copied by it),
`INCLUDING CONSTRAINTS` (user `CHECK`s), `INCLUDING INDEXES` (primary key, unique and exclusion
constraints and secondary indexes), `INCLUDING IDENTITY` (an identity column, `ALWAYS` or
`BY DEFAULT`, with a fresh sequence of its own),
`INCLUDING GENERATED`, and `INCLUDING ALL` for everything. `COMMENTS`, `STATISTICS`, `STORAGE`
and `COMPRESSION` are accepted with nothing to copy. Foreign keys are never copied.

A copied key or index is named after the new table, never after the source, whatever the source is
called now: `<table>_pkey`, `<table>_<columns>_key` for a unique constraint, `<table>_<columns>_idx`
for an index and `<table>_<columns>_excl` for an exclusion constraint, where `<columns>` are the key's
columns joined by `_` (an expression stands for the name of the function it calls, or `expr`). When
an index or constraint holds the name already, a copied `CHECK` included, a number follows the label
(`archive2_pkey1`). Outside the default schema the names start with the schema
(`app.archive2_pkey`), where a key `CREATE TABLE` declares itself is named after the bare table
name (see [Indexes](#indexes)). Names are not shortened. A copied
`CHECK` with a name the engine gave it when it was made unnamed (`orders_check1`, or
`orders_check` from `ALTER TABLE ... ADD CHECK`) is named after the new table (`archive2_check1`,
`archive2_check`), with a number added when the name is taken, also by a check the copy keeps
(`archive2_check11` beside a user's check the source names `archive2_check1`); one named by the
user keeps its name, whatever it starts with
(`orders_positive` stays `orders_positive`), so `ALTER TABLE archive2 DROP CONSTRAINT
orders_positive` drops the copy's. `LIKE` must be the only element of the column list: beside a
column, a constraint or a second `LIKE` it is refused with `0A000`.

A column may be named `key`, `index`, `fulltext` or `spatial` without quotes, in `CREATE TABLE` and
in `ALTER TABLE ... ADD [COLUMN]`: `CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT)`. An inline
index clause in the column list, such as `KEY k (id)` or `INDEX (id)`, is still refused with
`0A000`; create the index with `CREATE INDEX`.

`CREATE UNLOGGED TABLE` is accepted; the table is stored like any other. The keyword elsewhere
trades crash durability for write speed, and this engine's write-ahead log is its only durable
copy, so the table simply keeps full durability — queries behave identically.

Constraints available: `PRIMARY KEY`, `UNIQUE`, `NOT NULL`, `CHECK`, `FOREIGN KEY ... REFERENCES`
with `ON DELETE` / `ON UPDATE` `CASCADE`, `SET NULL`, `SET DEFAULT`, `RESTRICT`, `NO ACTION`; each
can be written at column or table level. A `PRIMARY KEY` makes its columns `NOT NULL`, whether
declared with the column, as a table constraint, or added later with `ALTER TABLE ... ADD`
(which refuses the key while a row holds a NULL in one of them, on a partitioned table in any of
its partitions); the columns stay `NOT NULL` after the key is dropped, until `ALTER COLUMN ...
DROP NOT NULL`. A `CHAR(n)` value is stored without its trailing blanks, so as a key `'x'` and
`'x  '` are the same value on every write path (`INSERT`, `COPY`, `UPDATE`, `MERGE`, upserts and
the rows a foreign key action rewrites), including against keys written by earlier releases (see
[Indexes over CHAR columns from earlier releases](#indexes-over-char-columns-from-earlier-releases)).
`CHECK` constraints, generated columns, triggers and `RETURNING` see the stored value, without
the blanks.
Generated columns are `STORED`. A generated column is computed from the values as they are stored,
on every write path: a range written as `'[1,5]'` is read as `[1,6)`, an `INET` host as
`10.0.0.1/32` once cast to `TEXT`, and `cardinality(tags)` counts the elements of an array written
as `'{a,b}'`. A unique form that treats NULLs as equal:

```sql
CREATE TABLE nnd (a INT, b TEXT, UNIQUE NULLS NOT DISTINCT (a));
INSERT INTO nnd (a) VALUES (NULL);
INSERT INTO nnd (a) VALUES (NULL);
-- ERROR 23505: with NULLS NOT DISTINCT, NULLs count as equal; plain UNIQUE allows both
```

`UNIQUE NULLS NOT DISTINCT` treats NULL keys as equal, so at most one NULL row exists per key; it
also works through `ALTER TABLE ... ADD`. `ON CONFLICT` compares keys the same way: a proposed row
whose key holds a NULL conflicts with the row holding the equal key, so `DO UPDATE` updates that
row and `DO NOTHING` skips the proposed one, whether the target names the columns or the
constraint (`ON CONFLICT ON CONSTRAINT`). Two proposed rows of one statement with the same NULL key
are a row affected twice for `DO UPDATE` (refused with `21000`, as for any two proposed rows with
the same key), and `DO NOTHING` keeps the first. Under the
default `NULLS DISTINCT` a key holding a NULL never conflicts, and the row is inserted.

```sql
CREATE TABLE h (id INT PRIMARY KEY, k INT NOT NULL, s TEXT, n INT NOT NULL,
  CONSTRAINT h_nat_key UNIQUE NULLS NOT DISTINCT (k, s));
INSERT INTO h VALUES (1, 1, NULL, 1);
INSERT INTO h VALUES (2, 1, NULL, 5) ON CONFLICT (k, s) DO UPDATE SET n = h.n + excluded.n;
-- row 1 now has n = 6
```

`ON DELETE SET NULL` may name the referencing columns it sets. The other columns of the key keep
their values, which suits a composite key that pairs a tenant column with a row id:

```sql
CREATE TABLE dept (org INT NOT NULL, d_id INT NOT NULL, name TEXT NOT NULL,
  PRIMARY KEY (d_id), UNIQUE (org, d_id, name));
CREATE TABLE vendor (v_id INT PRIMARY KEY, org INT NOT NULL, d_id INT, name TEXT,
  CONSTRAINT vendor_dept_fkey FOREIGN KEY (org, d_id, name)
    REFERENCES dept (org, d_id, name) ON DELETE SET NULL (d_id));
DELETE FROM dept WHERE d_id = 1;
-- each vendor of department 1 keeps org and name; only d_id becomes NULL
```

The list works at column level (`d_id INT REFERENCES dept ON DELETE SET NULL (d_id)`), at table
level and in `ALTER TABLE ... ADD CONSTRAINT`. Every listed column must be one of the key's
referencing columns (`42P10` otherwise, `42703` for a column the table lacks, `42701` for one named
twice). A column list is accepted on `ON DELETE` only; on `ON UPDATE` it is refused with `0A000`,
because setting part of a changed key would leave the rest pointing at a key that is gone. The
`SET DEFAULT (cols)` form is refused with `0A000` as well. A listed `NOT NULL` column fails the
delete with `23502`. The rewritten rows must satisfy the table's `CHECK` constraints and its unique
keys, including `UNIQUE NULLS NOT DISTINCT` constraints and unique indexes (`23505`, or at commit
for a deferred key), its row triggers fire, a partitioned table's partitions all follow the list,
and foreign keys that reference the rewritten columns run their `ON UPDATE` actions. A child left
with a NULL in its key references nothing, as with plain `SET NULL`.
`information_schema.referential_constraints.delete_rule` reports `SET NULL`. The list is kept
across restarts, follows a `RENAME COLUMN`, and goes with the key when one of its columns is
dropped.

`ON DELETE SET DEFAULT` and `ON UPDATE SET DEFAULT` are accepted in a definition, but a delete or
update that would run them is refused (`0A000`).

An `INSERT ... ON CONFLICT DO UPDATE` that changes a referenced key does what an `UPDATE` of the
conflicting row does: `NO ACTION` and `RESTRICT` refuse it with `23503` (a deferred `NO ACTION` at
commit), `CASCADE` and `SET NULL` rewrite the referencing rows, and `SET DEFAULT` is refused with
`0A000`. In a table that references itself, a row the same upsert inserts may not point at a key
its update arm moves away, whatever the `ON UPDATE` action: the action reaches only rows that
existed before the statement, so the upsert is refused with `23503`.

### Exclusion constraints

An `EXCLUDE` constraint says that no two rows may have every listed operator hold between them.
Each element is a column or an expression with `WITH =` (equal) or `WITH &&` (range overlap,
for `int4range`, `int8range`, `numrange`, `daterange`, `tsrange` and `tstzrange` values):

```sql
CREATE TABLE hist (
  hist_id    UUID PRIMARY KEY,
  k          INT NOT NULL,
  valid_from TIMESTAMPTZ NOT NULL,
  valid_to   TIMESTAMPTZ,
  CONSTRAINT hist_no_overlap
    EXCLUDE USING gist (k WITH =, tstzrange(valid_from, valid_to) WITH &&)
);
INSERT INTO hist VALUES (gen_random_uuid(), 1, '2024-01-01', '2024-02-01');
INSERT INTO hist VALUES (gen_random_uuid(), 1, '2024-02-01', NULL);   -- ok: [) bounds only touch
INSERT INTO hist VALUES (gen_random_uuid(), 1, '2024-01-15', '2024-01-20');
-- ERROR 23P01: conflicting key value violates exclusion constraint "hist_no_overlap": ...

-- Partial: only rows matching the parenthesized WHERE take part.
CREATE TABLE booking (room INT, during INT4RANGE, cancelled BOOL NOT NULL DEFAULT false,
  EXCLUDE (room WITH =, during WITH &&) WHERE (NOT cancelled));

ALTER TABLE booking ADD CONSTRAINT one_per_room EXCLUDE (room WITH =, during WITH &&);
```

The rules:

- A row with a NULL element, or an empty range, never conflicts. Bounds are respected: `[1,5)`
  and `[5,9)` do not overlap.
- `USING gist` and `USING btree` are both accepted and behave the same; `gist` is the default.
- The check runs on `INSERT`, `UPDATE`, `MERGE`, `COPY` and both upsert arms. `ON CONFLICT DO
  NOTHING` skips a row that would conflict with an existing row or with an earlier row of the same
  statement, as it does for a `UNIQUE` key; `ON CONFLICT ... DO UPDATE` needs a `UNIQUE` arbiter,
  and a row that still violates the exclusion constraint fails with `23P01`. An `UPDATE` that moves
  a row's range is checked against every other row.
- `ALTER COLUMN ... TYPE` checks the constraint again over the converted rows, since the new type
  can make distinct values equal (`1.4` and `1.2` as `INT`); a conflict refuses the change with
  `23P01`.
- `ALTER TABLE ... ADD CONSTRAINT ... EXCLUDE` checks the rows already in the table and fails with
  `23P01` if two of them conflict. `DROP CONSTRAINT` removes it.
- The check sees every committed row, whatever the isolation level. Two transactions writing rows
  with the same `=` values at the same time cannot both succeed: the second fails at once with the
  retryable `40001` (also when their ranges would not have overlapped), or with `23P01` once the
  first has committed. A constraint with no `=` element lets one writer at a time through. An
  `UPDATE` that changes a row's `=` values locks only the new values: the row's old version stays
  visible to everyone else until the update commits, so a writer conflicting with it is still
  refused.
- Elements and the `WHERE` predicate may call only immutable built-ins (see
  [Volatility](#volatility)); anything else is refused (`42P17`, or `0A000` for a user-defined
  function declared `IMMUTABLE`).
- Cost: the rows a statement writes are grouped by their `=` values and, with one `&&` element,
  swept in range order, so a group of `n` rows costs `O(n log n)` (with several `&&` elements a
  group is compared pairwise). When every `=` element is a plain column, a b-tree index over those
  columns, named after the constraint, is created with it and dropped with it, and each distinct
  `=` group of a statement reads only its own rows (all of them: the index narrows by `=` value,
  not by range, so writing into one very large group costs time in proportion to the group). `COPY` and a streamed `INSERT ... SELECT`
  take their locks batch by batch and check the whole statement once at the end, holding one key
  per written row in memory. Without such an index (a `=` element that is an
  expression or a floating-point or `NUMERIC` column, which may hold `NaN`, a column of a type that
  cannot be an index key (see [Indexes](#indexes)), or no `=` element at all) each writing statement
  reads the whole table once. If an index of the constraint's name
  already exists, the constraint leaves it alone and creates none (an index on exactly the `=`
  columns is still used).
- `information_schema.table_constraints` lists it with `constraint_type` `EXCLUDE`.
- When every element is a plain column `WITH =` and there is no `WHERE`, the constraint is exactly
  `UNIQUE` on those columns and is created as one:

```sql
CREATE TABLE bookings (room INT, day DATE, EXCLUDE (room WITH =, day WITH =));
```

Other operators, other access methods, `INCLUDE`, and an `EXCLUDE` on a partitioned table
(declare it on each partition) are refused with `0A000`. An exclusion constraint can be
`DEFERRABLE` (see [Deferrable constraints](#deferrable-constraints)).

### Deferrable constraints

A `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY` or `EXCLUDE` constraint may be declared `DEFERRABLE`, at
column or table level. Its check can then wait until the transaction commits, so a transaction may
pass through states that break the constraint as long as the state it commits keeps it:

```sql
CREATE TABLE slot (
  n    INT CONSTRAINT slot_n UNIQUE DEFERRABLE INITIALLY DEFERRED,
  name TEXT
);
INSERT INTO slot VALUES (1, 'a'), (2, 'b');
BEGIN;
UPDATE slot SET n = 2 WHERE name = 'a';   -- two rows hold 2 for now
UPDATE slot SET n = 1 WHERE name = 'b';
COMMIT;                                   -- checked here: fine

-- A key that points at its own table: the row it needs may arrive later in the transaction.
CREATE TABLE version (
  id   INT PRIMARY KEY,
  prev INT REFERENCES version (id) DEFERRABLE INITIALLY DEFERRED
);
```

- `NOT DEFERRABLE` (the default) checks the constraint in each statement that writes.
  `DEFERRABLE INITIALLY IMMEDIATE` does the same until the transaction defers it;
  `DEFERRABLE INITIALLY DEFERRED` (or just `INITIALLY DEFERRED`) starts each transaction deferred.
  `NOT DEFERRABLE INITIALLY DEFERRED` is a syntax error (`42601`). `CHECK` and `NOT NULL` are
  never deferrable. `ENFORCED` is accepted; `NOT ENFORCED` is refused with `0A000`.
- `SET CONSTRAINTS {ALL | name [, ...]} {DEFERRED | IMMEDIATE}` changes the mode for the rest of
  the transaction. A later name overrides an earlier `ALL`, and a later `ALL` replaces every
  earlier name. A name may be schema-qualified; without a qualifier it is looked up in the schemas
  of the `search_path`, and the name of a partitioned table's constraint reaches the copies on its
  partitions. An unknown name is `42704`, a constraint that is not deferrable `55000`. Outside a
  transaction block the statement only raises a warning.
- `SET CONSTRAINTS ... IMMEDIATE` checks what the named constraints deferred so far, at once. A
  violation fails the statement (and the transaction block, until `ROLLBACK` or `ROLLBACK TO
  SAVEPOINT`).
- A deferred check runs at `COMMIT` (and `END`), at `PREPARE TRANSACTION`, and at the end of an
  auto-committed statement. A violation then rolls the whole transaction back and reports the
  constraint's usual code: `23505` for a key, `23503` for a foreign key, `23P01` for an exclusion
  constraint. The check reads the state being committed, so a duplicate a later statement removed
  again, or a child whose parent arrived later, is fine.
- `ROLLBACK TO SAVEPOINT` forgets what was deferred after the savepoint and restores the
  `SET CONSTRAINTS` mode the savepoint had.
- For a foreign key, only the `NO ACTION` check is deferred: a child row may wait for its parent,
  and a parent `DELETE` or key `UPDATE` may leave children that a later statement fixes. `RESTRICT`
  is always checked at once, and the `CASCADE`, `SET NULL` and `SET DEFAULT` actions run when the
  parent row changes.
- `ON CONFLICT` cannot use a deferrable constraint as its arbiter (`0A000`). A bare
  `ON CONFLICT DO NOTHING` does not skip rows on account of a deferrable constraint: such a row is
  written, and the constraint checks it as usual.
- Concurrency is the same as for an immediate check: a deferred write takes its key locks when it
  writes, and keeps them to the end of the transaction. A second transaction writing the same key
  fails at once with `40001`; one that committed first is seen by the check at `COMMIT`. A child
  row holds its parent key, so a concurrent delete of that parent (or an insert of it) fails with
  `40001` until the child's transaction ends. `40001` can also be the answer to `COMMIT`.
- Cost: a deferred write keeps each key it wrote in memory until the transaction ends; past
  100,000 keys for one constraint it checks the whole table once at commit instead. At commit, each
  key is looked up through the constraint's index when there is one.
- `ALTER TABLE t ALTER CONSTRAINT name [NOT] DEFERRABLE [INITIALLY DEFERRED | INITIALLY IMMEDIATE]`
  changes the declared mode of a key, foreign key or exclusion constraint (and of its copies on a
  partitioned table's partitions). A `CHECK` is refused with `42809`.
- `information_schema.table_constraints` reports `is_deferrable` and `initially_deferred`
  (`YES` / `NO`) and `enforced` (always `YES`).

Temporary tables belong to the session that made them and disappear when the session ends.
`ON COMMIT DELETE ROWS` and `ON COMMIT DROP` are accepted. They live in the session's temporary
schema, `nusadb_temp_<n>`, which its first temporary table creates; an unqualified name (of a
table in any statement, including `GRANT`, or of a sequence in `nextval`, `currval` and `setval`)
is looked up there before the search path. A table the session creates by naming that schema, as
in `CREATE TABLE nusadb_temp_<n>.t (...)`, is one of its temporary tables too.

```sql
CREATE TEMP TABLE scratch (id INT) ON COMMIT DROP;
```

The rows in that schema are the session's alone, whatever the role of another session, and that
includes a second session of the same role, as a connection pool opens. That holds whether the
statement names the schema, reaches it through `search_path`, or runs a view or routine that names
it, and nothing derived from a permanent table takes them for its own: a materialized view may not
read a temporary table, an incrementally maintained one and a vector index follow their own table
and no other of the same name, and the graph of a vector index on a temporary table is kept in
memory only:

- A role that is not a superuser is refused as for a schema it has no access to (`42501`), for
  every statement, and its `search_path` passes over the schema, so a name that is only there is
  not found (`42P01`; a table-form `COPY` reports a table it does not find to such a role with
  `42501`, as it does any missing table). A table-form `COPY` passes over the schema for a
  superuser as well. `current_schema()` passes over it the same way, naming the first schema of the
  path the role may use, or `NULL` when the path names no other schema (the default schema an
  unqualified name falls back to does not count).
- A superuser is refused with `0A000` (`cannot access temporary tables of other sessions`) by
  every statement that reads or writes the rows there or changes how they are stored: queries,
  `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `TRUNCATE`, `COPY`, `EXPLAIN`, `CREATE TABLE ... AS`,
  `CREATE MATERIALIZED VIEW`, `CREATE INDEX`, `REINDEX TABLE` / `INDEX`, any `ALTER TABLE` other
  than a rename (`ALTER TABLE ... OWNER TO` included), and `nextval`, `currval`, `setval` and
  `ALTER SEQUENCE` on a sequence there.
- A superuser may change what is there in the catalog, as it may for any object: `DROP TABLE`,
  `DROP INDEX`, `DROP SCHEMA ... CASCADE`,
  `ALTER TABLE ... RENAME [COLUMN]`, `ALTER SCHEMA ... OWNER TO`, `GRANT` and `REVOKE` on the
  objects, the schema and `ALL TABLES IN SCHEMA`, `COMMENT ON`, `LOCK TABLE`, `ANALYZE` and
  `VACUUM` in every form (which leave another session's tables alone), `REINDEX SCHEMA` (which
  passes over them), and a view
  over a table there, which is refused with `0A000` when it is read. An index name is looked up
  in its schema as through the search path: a superuser finds an index of another session's
  temporary table by its bare name only when its `search_path` names that schema (`42704`
  otherwise). Creating a table, view or sequence in the schema is refused with `42P16`, as is a
  foreign key into one of its tables.
- The owning session sees such a change at its next statement: a dropped table is not found
  (`42P01`), a renamed one is found under its new name, and its `ON COMMIT` actions follow the
  table they were declared for, under whatever name it has, and never act on a later table that
  takes the old name. After a superuser drops the whole schema, the session's next temporary table
  makes it again. A role whose live session holds temporary tables cannot be dropped (`2BP01`)
  until those tables are dropped.
- A superuser's `DROP`, `ALTER` or `LOCK` of a table another session has written in its open
  transaction does not wait: it fails with `40001` and can be retried. When that transaction has
  only read the table, or holds a cursor on it, a `DROP TABLE` or a rename goes through, and the
  owning session gets `42P01` the next time it names the table.
- `information_schema` and `SHOW TABLES` list a session's own temporary tables, views, sequences
  and schema, and nothing of another session's, for a superuser too.

A temporary table may inherit from a permanent one. Another session's query, `UPDATE`, `DELETE` or
`TRUNCATE` on the permanent table passes over it and its rows; an `ALTER TABLE` there that would
change it too is refused like any use of it. A temporary table can be a partition only of a
temporary table, and a permanent one only of a permanent table (`42809`). A foreign key joins two
temporary tables or two permanent ones (`42P16`).

### Partitioned tables

A table can be split by ranges, by value lists, or by hash. The parent stores no rows: an insert
into it is routed to the matching partition, a query on it reads the partitions the `WHERE` clause
cannot rule out, and a row that fits no partition is refused.

```sql
CREATE TABLE events (id INT, region INT) PARTITION BY RANGE (region);
CREATE TABLE events_lo PARTITION OF events FOR VALUES FROM (0)   TO (100);
CREATE TABLE events_hi PARTITION OF events FOR VALUES FROM (100) TO (200);

INSERT INTO events VALUES (1, 50), (2, 150);      -- routed to events_lo / events_hi
SELECT id, region FROM events ORDER BY id;        -- reads both partitions
SELECT id FROM events WHERE region = 42;          -- prunes: only events_lo is scanned

INSERT INTO events VALUES (3, 500);
-- ERROR 23514: no partition of relation "events" found for the inserted row
INSERT INTO events_lo VALUES (4, 150);
-- ERROR 23514: the inserted row does not belong to partition "events_lo"
```

The three strategies, plus a catch-all partition:

```sql
CREATE TABLE traffic (id INT, region TEXT) PARTITION BY LIST (region);
CREATE TABLE traffic_asia PARTITION OF traffic FOR VALUES IN ('ID', 'SG', 'JP');
CREATE TABLE traffic_rest PARTITION OF traffic DEFAULT;
INSERT INTO traffic VALUES (1, 'ID'), (2, 'US'), (3, NULL);   -- 2 and 3 land in traffic_rest

CREATE TABLE loads (id INT, v TEXT) PARTITION BY HASH (id);
CREATE TABLE loads_0 PARTITION OF loads FOR VALUES WITH (MODULUS 3, REMAINDER 0);
CREATE TABLE loads_1 PARTITION OF loads FOR VALUES WITH (MODULUS 3, REMAINDER 1);
CREATE TABLE loads_2 PARTITION OF loads FOR VALUES WITH (MODULUS 3, REMAINDER 2);
```

A range key may span several columns, compared as a tuple, and a partition may itself be
partitioned:

```sql
CREATE TABLE metrics (y INT, mo INT, v TEXT) PARTITION BY RANGE (y, mo);
CREATE TABLE metrics_q2 PARTITION OF metrics FOR VALUES FROM (2026, 4) TO (2026, 7);

CREATE TABLE logs (y INT, mo INT) PARTITION BY RANGE (y);
CREATE TABLE logs_2026 PARTITION OF logs
  FOR VALUES FROM (2026) TO (2027) PARTITION BY RANGE (mo);
CREATE TABLE logs_2026_h1 PARTITION OF logs_2026 FOR VALUES FROM (1) TO (7);
```

An existing table with matching columns can be attached, and a partition detached into an
ordinary table:

```sql
CREATE TABLE events_archive (id INT, region INT);
ALTER TABLE events ATTACH PARTITION events_archive FOR VALUES FROM (200) TO (300);
ALTER TABLE events DETACH PARTITION events_archive;
```

Worth knowing:

- Range bounds are constant literals, half-open `[lo, hi)`, compared per tuple, so a multi-column
  key exactly on a boundary belongs to the upper partition. Overlap, `lo >= hi`, wrong bound
  arity, and a bound kind that does not match the parent's strategy are refused at creation, and
  `ATTACH` scans the table first and refuses if an existing row falls outside the bound.
- The `DEFAULT` partition takes every row no sibling accepts, including a NULL key (a NULL key
  with no default partition is refused, since no range, list or hash bound matches NULL). A hash
  parent takes no default, and a new sibling whose bound overlaps rows already in the default is
  refused.
- `UPDATE` and `DELETE` on the parent reach every partition; `ONLY` restricts them to the parent
  itself. An `UPDATE` through the parent that changes a row's partition key MOVES the row to the
  accepting partition (performed as a delete plus a routed insert: the destination enforces
  uniqueness, and the source's `DELETE` plus the destination's `INSERT` row triggers fire — never
  `AFTER UPDATE`). A direct `UPDATE` on a partition refuses the move (`23514`): the named target
  must keep the row, exactly like the reference engine. `ON CONFLICT DO UPDATE` may not move a
  row either.
- A row is built before it is routed, exactly as a plain table builds it: omitted columns and
  `DEFAULT` take their defaults, sequences advance, generated columns are computed and each value
  takes its column's type. The partition key may therefore come from a default too. The planner
  prunes partitions using `WHERE` conditions of the shape `key = / < / <= / > / >= constant` and
  `key BETWEEN a AND b`, which shows in `EXPLAIN` as fewer scanned partitions.
- `DROP TABLE` on the parent drops the whole partition tree with it, and `TRUNCATE` on the parent
  empties every partition. `TRUNCATE ONLY` on the parent is refused (`42809`), since the parent
  has no rows of its own; `TRUNCATE ONLY` on a partition empties that partition alone.
- Privileges are checked on the table a statement names. A role granted `SELECT`, `INSERT`,
  `UPDATE`, `DELETE` or `TRUNCATE` on the parent (or `SELECT` / `UPDATE` on some of its columns)
  reads and writes every partition through it, including `INSERT ... ON CONFLICT`, an `UPDATE`
  that moves a row to another partition, `COPY ... FROM` and a foreign key check, without any grant
  on the partitions. Naming a partition directly, anywhere in a statement, checks the partition's
  own grants: a grant on the parent does not open its partitions to direct access, and a grant on a
  partition does not open the parent.
- A partition takes the rows routed to its range and the parent's readers read it, so adding one is
  the owner's right: `PARTITION OF` needs ownership of the parent, and `ATTACH PARTITION` ownership
  of both tables (`42501`). No grant confers it.
- Row-level security works the same way: a statement on the parent applies the parent's policies to
  the rows of every partition, and a partition's own policies apply only when the partition is
  named directly. That includes a partition named inside a statement on the parent, such as in a
  subquery of an `UPDATE` on the parent or in one of the parent's policies: it is read under its
  own grants and policies.
- `COPY parent TO STDOUT` is refused (`42809`), since the parent stores no rows of its own; use
  `COPY (SELECT ... FROM parent) TO STDOUT`.
- Parent and partitions may live in different schemas; qualified names work everywhere.

A partition created with `PARTITION OF` takes everything the parent declares about its columns:
defaults, `SERIAL` and identity columns (drawing from the parent's sequence, so the whole table
shares one series), generated columns, enum, composite and domain types, and the limits of a
declared type such as `VARCHAR(n)` or `INT`. A row written straight into a partition is therefore
treated as one written through the parent. `ALTER TABLE parent ALTER COLUMN ... SET DEFAULT` and
`DROP DEFAULT` reach every partition. `ATTACH PARTITION` refuses (`42804`) a table whose column is
generated where the parent's is not, or the reverse; a generated column may use an expression of
the partition's own, which its rows then use. A table joined with `ATTACH PARTITION` keeps its own defaults:
they apply to rows written straight into it, while a row written through the parent, and an
`UPDATE` through the parent that sets a column to `DEFAULT`, take the parent's.

```sql
CREATE TABLE ledger (id SERIAL, region INT NOT NULL, status TEXT DEFAULT 'open')
  PARTITION BY LIST (region);
CREATE TABLE ledger_1 PARTITION OF ledger FOR VALUES IN (1);
INSERT INTO ledger (region) VALUES (1);     -- id 1, status 'open'
INSERT INTO ledger_1 (region) VALUES (1);   -- id 2, status 'open'
```

An index created on a partitioned table is built on each of its partitions, at every level of
sub-partitioning, and on every partition created (`PARTITION OF`) or attached (`ATTACH PARTITION`)
later, so a query through the parent reads each partition through its own index. A partial index
keeps its `WHERE` clause and an expression index its expressions. A partition's index is named as
an index of the partition created without a name is (see [Indexes](#indexes)), for example
`orders_q1_total_idx`, with a number appended when that name is taken (`orders_q1_total_idx1`). An attached table that already
has an equivalent index (same method, key, `WHERE` clause and `INCLUDE` columns) keeps it in place
of a new one.

```sql
CREATE TABLE orders (id BIGINT NOT NULL, placed DATE NOT NULL, total INT)
  PARTITION BY RANGE (placed);
CREATE TABLE orders_q1 PARTITION OF orders FOR VALUES FROM ('2026-01-01') TO ('2026-04-01');
CREATE INDEX orders_total ON orders (total);   -- also builds orders_q1_total_idx
CREATE TABLE orders_q2 PARTITION OF orders FOR VALUES FROM ('2026-04-01') TO ('2026-07-01');
                                               -- gets orders_q2_total_idx
DROP INDEX orders_q1_total_idx;
-- ERROR 2BP01: cannot drop index "orders_q1_total_idx" because index "orders_total" on
--              partitioned table "orders" requires it; drop "orders_total" instead
```

`DROP INDEX` on the partitioned table's index drops its partitions' indexes too, and `REINDEX
INDEX` / `REINDEX TABLE` on it rebuilds them. A detached partition keeps its indexes as its own.
The partitions' indexes are ordinary indexes of each partition in `information_schema.statistics`.
An index created on a partitioned table by an earlier release covers no partition: queries stay
correct but read the partitions by a scan, and a partition created or attached from now on gets
its index. Drop the index and create it again to build it on the existing partitions. A unique
index cannot be created on a partitioned table (declare a `UNIQUE` constraint instead). A
`USING hnsw` vector index on a partitioned table is not built on its partitions, so a nearest
neighbour query through it reads them by a scan: create the vector index on each partition.

A partitioned parent may declare a `PRIMARY KEY` / `UNIQUE` constraint. Each partition inherits it
at `CREATE TABLE ... PARTITION OF` and at `ATTACH PARTITION` (existing rows are validated first,
and a nullable primary-key column in the attached table is refused). When the key includes every
partition-key column, equal keys always route to the same partition and each partition's copy
enforces it alone. `INSERT ... ON CONFLICT` works on the parent: rows route to their partition
first, then the upsert action runs against that leaf. `ON CONFLICT ON CONSTRAINT` names the
parent's constraint, and each partition arbitrates on its own copy of it. A `DO UPDATE` that would
move the row out of its partition is refused; a plain `UPDATE` through the parent moves it (see the
partitioning section).

#### Keys across partitions

A key that leaves out a partition-key column (or any key of a table partitioned by an expression)
is accepted too, and enforced across every partition below the table: no two rows of any of its
partitions may share the key. Creating such a key raises a notice, because of what it costs: every
write of the key looks it up in every partition.

```sql
CREATE TABLE events (
  id         UUID PRIMARY KEY,
  created_at TIMESTAMP NOT NULL,
  payload    TEXT
) PARTITION BY RANGE (created_at);
-- NOTICE: unique constraint "events_pkey" on partitioned table "events" does not include every
--         partitioning column, so it is enforced across all of its partitions: every write of
--         its key probes every partition
CREATE TABLE events_2026_01 PARTITION OF events FOR VALUES FROM ('2026-01-01') TO ('2026-02-01');
CREATE TABLE events_2026_02 PARTITION OF events FOR VALUES FROM ('2026-02-01') TO ('2026-03-01');

INSERT INTO events VALUES ('6f1c8a52-0d0e-4d33-9a51-1f6b2a0c9e11', '2026-01-05', 'a');
INSERT INTO events VALUES ('6f1c8a52-0d0e-4d33-9a51-1f6b2a0c9e11', '2026-02-05', 'b');
-- ERROR 23505: duplicate key violates primary key constraint "events_pkey" on (id)
```

- Every way of writing a row is checked: `INSERT` through the parent or into a partition,
  `INSERT ... SELECT`, `COPY`, `MERGE` into a partition, an `UPDATE` that changes the key or moves
  the row to another partition, a foreign key's `ON UPDATE CASCADE` or `ON DELETE SET NULL` that
  rewrites the key, and statements inside functions, procedures and triggers.
- The check runs when the statement ends, so one statement may move keys between partitions: an
  `UPDATE` that swaps two keys held in different partitions succeeds when the result is valid. A
  statement inside a function or procedure is checked when it ends, so an `EXCEPTION` block catches
  the error.
- `ON CONFLICT DO NOTHING` skips a row whose key another partition holds. `ON CONFLICT (key) DO
  UPDATE` on such a key updates the conflicting row in the partition that holds it, through the
  parent or when the statement names a partition, whether the statement writes the key or a
  default fills it.
  A conflicting row the statement's snapshot cannot see (one committed after the snapshot, which
  under `REPEATABLE READ` and `SERIALIZABLE` is the transaction's) is never updated: the statement
  fails, with `23505` when that row sits in the partition the new row routes to, exactly as on a
  table that is not partitioned, and with `40001` when it sits in another partition. Either way
  the statement can be retried.
- `ALTER TABLE ... ADD` such a key checks the rows of all partitions together. `ATTACH PARTITION`
  checks the attached table's keys against the other partitions (and fails with `40001` while
  another transaction is writing one of them). `DETACH PARTITION` needs no check: the detached
  table keeps its own copy of the key.
- Sub-partitioned tables are covered: a key that includes the top-level partition key but not the
  key of a partition that is itself partitioned is enforced across that partition's partitions.
- `DEFERRABLE` works as for any key (see [Deferrable constraints](#deferrable-constraints)): a
  deferred key is checked across the partitions at `COMMIT` or `SET CONSTRAINTS ... IMMEDIATE`.
- Refused with `0A000`: such a key over a column the index cannot hold exactly (`FLOAT`, `REAL`
  and `NUMERIC`, whose equal values can differ in the index, and `INTERVAL`, array, `VECTOR`,
  `INET`, `CIDR`, `BIT`, `BIT VARYING`, range, geometry, `TSVECTOR`, `TSQUERY` and `XML`, which
  have no index form), and `NULLS NOT DISTINCT`. Rows with a NULL key column never conflict. A
  `FOREIGN KEY` still cannot reference a partitioned table.

Concurrent writers are kept apart by a lock on the key, taken for the whole partitioned table and
held to the end of the writer's transaction. A second transaction writing the same key into any
partition fails at once with `40001`, and one that committed first is seen by the check at every
isolation level, including in a partition created or attached after a `REPEATABLE READ`
transaction began.

The price is one index lookup per partition for each key written, plus one read of the partition
list per statement; a statement that writes many keys into a small partition reads that partition
once instead. A key that includes the partition key costs nothing extra, and neither does a table
that is not partitioned.

A `CHECK` or `FOREIGN KEY` on a partitioned parent holds for every partition the same way,
declared in `CREATE TABLE` or added later with `ALTER TABLE ... ADD CONSTRAINT`, which also checks
the rows already in the partitions (and refuses the statement when one breaks it). Each partition
carries a copy named after it (`fact_v_check` on `fact` is `fact_01_v_check` on `fact_01`): the
copy cannot be dropped on its own (`42P16`), dropping the constraint on the parent drops every
copy, and a partition that is detached keeps its copies as its own constraints. A violation names
the constraint as the parent declared it, whether the row is written through the parent or straight
into a partition, at any depth of sub-partitioning (`23514 new row for "fact_01" violates check
constraint "fact_v_check"`, and the same for a foreign key, on either side of it). The catalogs
(`information_schema.table_constraints` and the other constraint views) list each partition's copy
under its own name, the name `ALTER TABLE` on the partition and `COMMENT ON CONSTRAINT` use. A
table attached with an equivalent constraint of its own keeps it, and a violation names that one.
A `UNIQUE` or `PRIMARY KEY` copy is reported by its own name, the name of the partition's index
that found the duplicate. A `UNIQUE` or
`PRIMARY KEY` added this way that leaves out a partition-key column is enforced across the
partitions, as above.

A range bound element may be `MINVALUE` or `MAXVALUE` to leave that side open —
`FROM (MINVALUE) TO (0)` holds every key below zero, `FROM (10) TO (MAXVALUE)` everything from
ten up, and a multi-column bound can pin the leading column and leave the rest open
(`FROM (1, MINVALUE) TO (1, MAXVALUE)`). Every element after a marker must repeat that marker
(`42804`), and a bound whose lower side is not strictly below its upper is an empty range
(`42P17`).

A partition key part may also be a parenthesized expression — `PARTITION BY RANGE ((k % 10))`,
`HASH ((a + b))`, or mixed with columns as in `RANGE (a, (b * 2))`. The expression must be
immutable (a key that can change would route the same row differently each time; `42P17`, see
[Volatility](#volatility)), it reads the row after its defaults are filled in, and a unique
constraint never covers an expression key, so one declared on such a parent is enforced across its
partitions.

Not accepted: `LIST` with more than one key column, non-literal bounds, a partition declaring
its own columns, and a `FOREIGN KEY` that references a partitioned table.

### Inherited tables

`INHERITS` gives a table its parents' columns in front of its own, and a query on the parent also
reads every descendant. `ONLY` reads just the named table. Inheriting from a table needs ownership
of it (`42501`), since the parent's readers read the child's rows.

```sql
CREATE TABLE cities   (name TEXT, pop INT);
CREATE TABLE capitals (state TEXT) INHERITS (cities);   -- columns: name, pop, state

INSERT INTO cities   VALUES ('Bandung', 2500000);
INSERT INTO capitals VALUES ('Jakarta', 10000000, 'JK');

SELECT name FROM cities ORDER BY name;        -- Bandung, Jakarta
SELECT name FROM ONLY cities;                 -- Bandung

UPDATE cities SET pop = pop + 1;              -- reaches capitals too
UPDATE ONLY cities SET pop = 0;               -- just the parent's own rows
DELETE FROM cities WHERE pop = 0;             -- likewise propagates; ONLY restricts
UPDATE cities SET pop = 1 RETURNING *;        -- name, pop for every row, capitals included
UPDATE cities SET pop = 2 RETURNING row_to_json(cities);  -- the same two columns on every row
TRUNCATE cities;                              -- empties capitals too
TRUNCATE ONLY cities;                         -- just the parent's own rows
```

As for a partitioned table, a statement on the parent is checked against the parent's privileges
and applies the parent's row-level security policies to every descendant's rows; a child named
directly, even inside a statement on the parent, is checked against its own grants and policies.

A child may redeclare an inherited column only with the same type; `NOT NULL` holds only if every
copy has it. Dropping a parent that still has children is refused (`2BP01`); `DROP TABLE ...
CASCADE` drops the descendants with it. Row-level security applies per table, so each descendant's
policies govern its own rows.

### Altering

One action per `ALTER TABLE` statement.

```sql
ALTER TABLE orders ADD COLUMN note TEXT;
ALTER TABLE orders ADD COLUMN channel TEXT DEFAULT 'web' NOT NULL;
ALTER TABLE orders ADD COLUMN qty INT NOT NULL DEFAULT 1 CHECK (qty > 0);
ALTER TABLE orders ADD COLUMN region INT REFERENCES regions (id);
ALTER TABLE orders ADD COLUMN gross NUMERIC(12,2) GENERATED ALWAYS AS (total * 1.11) STORED;
ALTER TABLE orders ALTER COLUMN note SET DEFAULT '';
ALTER TABLE orders ALTER COLUMN note DROP DEFAULT;
ALTER TABLE orders ALTER COLUMN note SET NOT NULL;
ALTER TABLE orders ALTER COLUMN note DROP NOT NULL;
ALTER TABLE orders ALTER COLUMN note TYPE VARCHAR(200);
ALTER TABLE orders RENAME COLUMN note TO memo;
ALTER TABLE orders DROP COLUMN memo;
ALTER TABLE orders DROP COLUMN channel RESTRICT;   -- RESTRICT is the default
ALTER TABLE orders DROP COLUMN region CASCADE;
ALTER TABLE orders RENAME TO sales_orders;     -- also on a view or a materialized view
ALTER TABLE sales_orders RENAME TO orders;

ALTER TABLE orders DROP CONSTRAINT total_positive;
ALTER TABLE orders ADD CONSTRAINT total_positive CHECK (total > 0);
ALTER TABLE orders ALTER CONSTRAINT orders_customer_fkey DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE orders ADD CONSTRAINT orders_customer_fk FOREIGN KEY (customer) REFERENCES customers (id);
ALTER TABLE orders DROP CONSTRAINT orders_customer_fk;
ALTER TABLE orders DROP CONSTRAINT IF EXISTS orders_customer_fk;

ALTER TABLE orders ENABLE ROW LEVEL SECURITY;
ALTER TABLE orders DISABLE ROW LEVEL SECURITY;
ALTER TABLE orders FORCE ROW LEVEL SECURITY;
ALTER TABLE orders NO FORCE ROW LEVEL SECURITY;
```

Enabling, disabling and forcing row-level security belong to the table's owner, like the rest of
`ALTER TABLE`: the owner, a member of the owning role, or a superuser; any other role is refused
with `42501`. See [Access control](#access-control) for whom the policies apply to.

A column added with inline constraints (`CHECK`, `REFERENCES`, `UNIQUE`) gets them
as if each had been added with `ADD CONSTRAINT` right after the column: the existing rows, with the
column's `DEFAULT` filled in, must satisfy them, or the statement leaves nothing behind. An added
column keeps the limits of its type, as a column declared in `CREATE TABLE` does: the range of a
`TINYINT`, `SMALLINT`, `MEDIUMINT` or `INTEGER`, and the length of a `VARCHAR(n)` or `CHAR(n)`.

On a partitioned table, or a table with inheritance children, a column change (`ADD`, `DROP`,
`RENAME`, `TYPE`, `SET`/`DROP NOT NULL`, `SET`/`DROP DEFAULT`) applies to every table below it, so
their rows stay readable through it. A partition takes all its columns from its parent: adding,
dropping, renaming or retyping one on the partition is refused (`42P16`). An inheritance child may
add columns of its own, but cannot drop, rename or retype one its parent has, and neither kind of
child can drop a `NOT NULL` its parent declares. A column in a partition key (at any level) cannot
be dropped or retyped; renaming it renames it in the key too, unless the key is an expression
that names it.

`ALTER TABLE t DISABLE TRIGGER name` and `ENABLE TRIGGER name` are shown under [Triggers](#triggers).

`DROP COLUMN` also drops what the table itself defines over the column, whether the column is
its only one or one of several: indexes (including expression and partial indexes that read it),
`PRIMARY KEY`, `UNIQUE` and `CHECK` constraints, foreign keys whose own columns include it, a
`USING hnsw` vector index on it, its column-level grants, and generated columns computed from it.
A `SERIAL` or identity column's sequence goes with it. Without `CASCADE` (or with `RESTRICT`),
the drop is refused with `2BP01` while something outside the table still needs the column: a
foreign key on another table (or a self-referencing one) that references it, or a view,
materialized view, row-level-security policy or trigger (on this table or any other) whose SQL
reads it. A view that reads the table through `*`, `t.*` or a `NATURAL` join counts as reading
every column of it. With `CASCADE` those are dropped too; the referencing table itself and its rows
stay. A function or procedure whose body reads the column refuses the drop even with `CASCADE`:
replace or drop it first. Dropping the last column of a table, counting the generated columns that
would go with it, is refused (`42P16`).

`ALTER COLUMN ... DROP DEFAULT` on a `SERIAL` or identity column also drops the sequence it drew
from, and so do `DROP COLUMN` and `DROP TABLE` on such a column, unless another column's default
still uses it: a table made with `LIKE ... INCLUDING DEFAULTS` shares its source's sequence, and a
`DEFAULT nextval('...')` elsewhere may be bound to it. Such a sequence is kept, and the other
default goes on drawing from it; a default uses the sequence it was bound to when it was declared,
the same match `DROP SEQUENCE` makes, whatever quotes its name needed. Dropping a
`DEFAULT nextval('...')` leaves its sequence alone, since the column never owned it.

Dropping a sequence (directly or with its column or table) is transactional. Until the dropping
transaction ends, another transaction creating a sequence of the same name is refused with
`40001`, since a rollback would bring the dropped one back; retry once the dropper is done.

`ALTER COLUMN ... TYPE` replaces the range or length the old type enforced with the new type's:
widening `SMALLINT` to `INTEGER` or `BIGINT`, or `VARCHAR(10)` to `VARCHAR(50)` or `TEXT`, lifts
the old bound. Narrowing checks the rows already there, and a value the new type cannot hold
refuses the change (`22003` for an integer out of range, `22001` for a string that is too long).
A column filled from a sequence (`SERIAL`, `BIGSERIAL`, `SMALLSERIAL` or identity) is also refused
narrowing (`22023`) while its sequence has already handed out a value the new type cannot hold,
since every later row would be refused; reset the sequence with `setval` first.

`RENAME COLUMN` carries everything the table records under the column's name to the new name: its
`DEFAULT` (including a `SERIAL` or identity sentinel; the backing sequence keeps its name), its
type-range check, its indexes (plain, multi-column, expression and partial), `PRIMARY KEY`,
`UNIQUE` and `CHECK` constraints, foreign keys on either side, generated expressions that read
it, column-level grants, and its enum or composite type. A view, materialized view, policy,
trigger, function or procedure keeps its SQL as text, which the rename does not rewrite: while one
of them names the column, the rename is refused (`2BP01`) and the error names it. Drop that
object, rename, and recreate it.

Every column change is transactional: a `ROLLBACK` (or a `ROLLBACK TO SAVEPOINT`) restores the
column, its data and everything the change dropped or moved, sequences included.

`DROP CONSTRAINT` of a constraint the table does not have is an error (`42704`); with `IF EXISTS`
it does nothing.

`ALTER MATERIALIZED VIEW [IF EXISTS] name RENAME TO new` (or `ALTER TABLE` naming the materialized
view) renames a materialized view: its definition, incremental maintenance, comment and the record
of the relations it reads and the functions it calls go with it, so it refreshes under the new name
from the same relations with the same functions.
`ALTER MATERIALIZED VIEW [IF EXISTS] name OWNER TO role` gives it a new owner (see `ALTER ...
OWNER TO` below); these are the two actions it takes, and any other is refused (`0A000`). Either
named on a relation of another kind (a table, a view or a sequence) is refused (`42809`), also with
`IF EXISTS`; on a name that holds nothing it is `42P01`, or with `IF EXISTS` a notice.

`RENAME TO` keeps the table's schema and takes everything filed under the table's name with it:
ownership and grants (table- and column-level), row-level security and its policies, triggers,
column defaults (`DEFAULT`, `SERIAL`, `IDENTITY`, `GENERATED`) and the enum or composite type of
its columns. A table later created under the old name starts with none of them. The rename is
refused, naming the object, while a view, materialized view, function, procedure, policy predicate
or trigger body spells the table's name, while an incrementally maintained view or a vector index
is built on it, or while it is a partition, a partitioned parent, or part of an inheritance chain:
those find the table by name and would stop resolving. Drop that object, rename, and recreate it.
A definition that names the table with its schema holds up only that table; one that names it
without a schema holds up a permanent table of that name in any schema, but not a session's
temporary table, which only a policy or trigger on that temporary schema's tables can name so.

`ALTER VIEW [IF EXISTS] name RENAME TO new` (or `ALTER TABLE` or `ALTER INDEX` naming the view)
renames a view within its schema. It goes on reading the relations it read before, and its owner,
grants, comment, `INSTEAD OF` triggers and the record of the functions it calls go with it, so `DROP
FUNCTION` of such a function is refused naming the view by its new name. The session must own the
view, directly or as a member of the owning role, or be a superuser (`42501` otherwise). The new
name is written without a schema; one that a table, view, sequence or index of the schema already
holds is `42P07`. `ALTER VIEW` naming a table, a materialized view, a sequence or an index is
`42809`; a name that holds nothing is `42P01`, or with `IF EXISTS` a notice. As for a table, the
rename is refused (`2BP01`), naming the object, while a view, materialized view, function,
procedure, policy predicate or trigger body spells the view's name; drop that object, rename, and
recreate it. The rename is transactional: a `ROLLBACK` or `ROLLBACK TO SAVEPOINT` gives the view
back its old name. A statement prepared before the rename still names the old one and fails with
`42P01` until it is prepared again. Renaming a view's columns (`ALTER VIEW ... RENAME COLUMN`) is
refused with `0A000`.

A sequence or an index keeps the name it was created with: `ALTER SEQUENCE ... RENAME TO`,
`ALTER INDEX ... RENAME TO`, and `ALTER TABLE ... RENAME TO` naming a sequence or an index are
refused with `0A000` once the name is found and the session owns the object (the sequence, or the
index's table), and with `42501` when it does not. A name that holds nothing is `42P01`, or with
`IF EXISTS` a notice. `ALTER SEQUENCE` naming a table or a view is `42809`. `ALTER INDEX` naming a
table renames the table, as `ALTER TABLE` does.

`ADD COLUMN` of an enum or a domain type adds the column `CREATE TABLE` declares for it: an enum
column, or a column of the domain's base type under the domain's `NOT NULL` and checks, its length,
precision and range included (a domain over `NUMERIC(3, 1)[]` holds each element to
`NUMERIC(3, 1)`). The rows already in the table take the column's default, or its generated value,
checked as an `INSERT` checks it: a value longer than a `VARCHAR(n)` or `CHAR(n)` base type allows
is refused (`22001`), as is a value out of the range of a `NUMERIC(p, s)`, `SMALLINT` or `INTEGER`
base type or array element (`22003`), a bit string of another length than a `BIT(n)` (`22026`), a
label the enum does not have (`22P02`), a value a domain check refuses (`23514`) and a `NULL` a
`NOT NULL` domain refuses (`23502`). The default is read as the column's type as an `INSERT`
reads a value (`INT DEFAULT '0'` stores `0`, `BOOLEAN DEFAULT 't'` stores `true`), and it meets the
type's length, precision, range and labels even when the table has no rows. Two kinds of default
are checked only when a row takes them if the table is empty: a volatile one such as `random()`,
which gives each row a value of its own, and one that does not read as the column's type (a
timestamp's `'infinity'`, a date's `'today'`); with rows in the table they are checked at once.
The domain's checks and `NOT NULL` are checked against the rows there are. In `CREATE TABLE` a
quoted default is read as the column's type too, a quoted integer out of a `SMALLINT` or `INTEGER`
column's range is refused when the column is declared (`22003`), and the default and the generated
value are otherwise checked when a row takes them. A default or generation expression of another
type is refused when the column is declared (`42804`), in `CREATE TABLE` as in `ADD COLUMN`. An
array column's default has each element brought to the declared element, as an `INSERT` brings it:
a `NUMERIC(3, 1)[]` column stores `ARRAY[12.34]` as `{12.3}` and refuses `ARRAY[123.4]` with
`22003`, whether the table has rows or not.

A release before 0.1.0-beta.22 added such a column as a plain `TEXT` column, which keeps taking any
text. To make it a column of its type, add one, copy the values, and drop the old column:

```sql
ALTER TABLE orders ADD COLUMN status_new order_status;
UPDATE orders SET status_new = 'open' WHERE status = 'open';      -- one UPDATE per label
UPDATE orders SET status_new = 'closed' WHERE status = 'closed';
ALTER TABLE orders DROP COLUMN status;
ALTER TABLE orders RENAME COLUMN status_new TO status;
```

A row whose old value is no label of the enum keeps `NULL` in the new column; before dropping the
old one, `SELECT ... WHERE status_new IS NULL AND status IS NOT NULL` finds such rows. For a domain
column, `UPDATE orders SET qty_new = CAST(qty AS INT)` copies the values once every stored text
reads as the base type and passes the domain's checks; correct or clear the others first.

`ADD COLUMN ... GENERATED ALWAYS AS (expr) STORED` computes the column for every existing row as
part of the statement, and every later insert or update recomputes it; an explicit value for it is
refused (`428C9`). On a partitioned or inherited table the column is added to every partition and
child the same way. The expression follows the same rules as in `CREATE TABLE`: it reads only the
table's ordinary columns and calls only immutable functions.

Not accepted: `ADD COLUMN ... FIRST | AFTER`, `ADD COLUMN ... PRIMARY KEY` (add the column, then
`ADD CONSTRAINT ... PRIMARY KEY`), `ADD COLUMN` with `SERIAL` or `GENERATED AS IDENTITY` (`0A000`),
dropping several columns in one statement, `ADD CONSTRAINT ... NOT VALID`, `ALTER COLUMN ... TYPE ... USING <expr>`,
`ALTER COLUMN ... ADD GENERATED AS IDENTITY`, and a comma-separated list of actions.

### Indexes

```sql
CREATE INDEX orders_customer ON orders (customer);
CREATE INDEX orders_big      ON orders (customer) WHERE total > 1000;   -- partial
CREATE INDEX orders_lower    ON customers ((lower(email)));             -- expression
CREATE UNIQUE INDEX customers_email ON customers (email);
CREATE INDEX ON orders (placed_at);                        -- named orders_placed_at_idx
CREATE INDEX orders_desc     ON orders (total DESC);
CREATE INDEX IF NOT EXISTS orders_total ON orders (total) INCLUDE (customer);
CREATE INDEX orders_btree ON orders USING btree (customer);      -- btree is the default anyway
CREATE INDEX orders_nulls ON orders (total DESC NULLS FIRST);
CREATE UNIQUE INDEX orders_ref ON orders (ref) NULLS NOT DISTINCT;  -- at most one NULL ref
DROP INDEX IF EXISTS orders_desc;
```

An index created without a name is named `<table>_<part>[_<part>...]_idx`, with one part for each
key and `INCLUDE` column in order: a key column's name, the function's name for a key that calls a
function (`lower` for `(lower(email))`), the column's name for a cast of a column (`(code::text)`),
and `expr` for any other expression. A part that repeats in one index is numbered (`expr`, `expr1`).
The table name and the parts are shortened to keep the name within 63 bytes. When an index, a table,
a view or a sequence holds that name already, a number is appended to the suffix: `_idx1`, `_idx2`,
and so on. `CREATE INDEX IF NOT EXISTS` needs a name (`42601` without one).

An index takes its name in the schema of its table, as a table does. Indexes of one name may stand
in two schemas, while a second relation of that name in the same schema is refused with `42P07`
(`relation "ix" already exists`). `CREATE INDEX IF NOT EXISTS` looks only in the schema of the
table it names. `DROP INDEX app.ix` finds the index in `app` only, and a bare `DROP INDEX ix` takes
the first schema of the `search_path` (then the default schema) that holds an index of that name;
an index of any other schema is not found (`42704`, `index "ix" does not exist`). `COMMENT ON
INDEX` and `REINDEX INDEX` look an index up the same way. A `USING hnsw` vector index keeps a name no
other index of the database holds, in any schema: either index of such a pair is refused with
`42P07` (`relation "hv" already exists`), and `IF NOT EXISTS` passes over it with a notice.

A `PRIMARY KEY` or `UNIQUE` constraint declared without a name, in `CREATE TABLE` or `ALTER TABLE
... ADD`, is named after the bare table name, `<table>_pkey` and `<table>_<columns>_key`, and the
name is its index's, so it is kept in the schema of the table like any index name: `app.orders`
and `public.orders` each have an `orders_pkey`. Earlier releases put the schema in front of the
name outside the default schema (`app.orders_pkey`); such a name stays as it was and keeps working
under that spelling (`ALTER TABLE app.orders DROP CONSTRAINT "app.orders_pkey"`). The generated
names of foreign key, `CHECK` and `EXCLUDE` constraints, and the names `LIKE ... INCLUDING` gives
the keys it copies, still start with the schema outside the default schema.

```sql
CREATE SCHEMA app;
CREATE TABLE app.t (a INT);
CREATE TABLE t (a INT);
CREATE INDEX ix ON app.t (a);
CREATE INDEX ix ON t (a);            -- a second ix, in the default schema
CREATE INDEX ix ON t (a);            -- 42P07: relation "ix" already exists
DROP INDEX app.ix;                   -- drops the index of app.t only
```

`DROP INDEX` drops an index made with `CREATE INDEX`. The index a constraint holds goes only with
the constraint: the index of a `PRIMARY KEY` or `UNIQUE` constraint, the one an `EXCLUDE`
constraint creates, and the one a `FOREIGN KEY` keeps over its referencing columns (each named
after its constraint). `DROP INDEX` refuses such an index with `2BP01`, naming the constraint and
its table, also with `IF EXISTS` and inside a transaction block, and a list such as `DROP INDEX a,
b` that names one drops none of the others. Drop the constraint instead, which takes its index
with it:

```sql
DROP INDEX orders_pkey;                          -- 2BP01: constraint "orders_pkey" requires it
ALTER TABLE orders DROP CONSTRAINT orders_pkey;  -- drops the key and its index
```

`DROP INDEX ... CASCADE` is refused for every index (`0A000`). A data directory written by an
earlier release may hold a constraint whose index is gone; see
[Constraints without their index](#constraints-without-their-index).

Index methods: the scalar structure is always the B-tree. `USING btree` names it explicitly;
`USING hash` and `USING brin` record the declared method with the same tree answering the scans
(it covers at least what those methods promise); `USING gin`, `gist` and `spgist` are recorded
but build the same tree, which can serve only equality, range and order comparisons on the whole
key value, never `@>`, `<@`, `?`, `&&` or `@@`, and `CREATE INDEX` says so in a notice. An index on
a `json` or `jsonb` column, whatever its method, is not used by queries: `body @> '{"a": 1}'` and
`body = '{"a": 1}'` read the table. `USING hnsw` selects the vector index. An unknown method is an
error (`42704`). A per-key `DESC`, `NULLS FIRST` or `NULLS LAST` is accepted and kept in the
index's definition
(see `nusadb_indexes` under [Introspection](#introspection)); it does not change results, because
a query whose ordering column is nullable is served by an explicit sort that follows the query's
own `NULLS` clause. The planner picks an index from
collected statistics, so run `ANALYZE` after a large load (see [Maintenance](#maintenance)).

Some types cannot be an index key yet: `INTERVAL`, arrays, `VECTOR` (except under `USING hnsw`),
`INET`, `CIDR`, `BIT`, `BIT VARYING`, ranges, geometric types, `TSVECTOR`, `TSQUERY` and `XML`, and
a domain over one of them. An index whose key column, or whose key expression's value, has such a
type is refused with `0A000` when it is declared, whatever the access method and whether or not the
table has rows. That covers `CREATE INDEX`, a `PRIMARY KEY` or `UNIQUE` constraint in `CREATE TABLE`
or `ALTER TABLE` (with `ADD COLUMN ... UNIQUE` the column is not added either), `ALTER COLUMN ...
TYPE` on an indexed column, a partition taking its parent's key, and `LIKE ... INCLUDING INDEXES`.
Such a column may still be an `INCLUDE` column, and an exclusion constraint may still use it (see
[Exclusion constraints](#exclusion-constraints)). Earlier releases accepted these indexes on an empty
table. A database holding one still opens and reads normally, but the index is neither maintained
nor enforced reliably: a write whose value has its type when it is indexed (an `INTERVAL`, or a
value such as `ARRAY[1]` or `B'101'`) fails with `0A000`, while a value written as a string for an
`INET`, range, bit-string or array column is indexed under that text, so a unique index or primary
key on it does not stop a duplicate. Drop such an index, or the `PRIMARY KEY` or `UNIQUE` constraint
it backs, and the table takes writes normally.

An expression index serves a `WHERE` comparison against a constant on exactly the same expression
(`lower(email) = 'a@x.org'` uses `orders_lower` above; `upper(email) = ...` does not). There are no
statistics on an expression, so an equality is assumed selective and takes the index, while a range
on it is assumed to keep a third of the rows and, once the table is analyzed, runs as a sequential
scan. A key expression or predicate that calls a function which is not immutable, such as `now()`,
`random()` or `uuidv7()`, is refused when the index is created (`42P17`, see
[Volatility](#volatility)). An expression involving a `TIMESTAMPTZ` or `TIMETZ` value is accepted
but never used to answer a query, because the session's `TimeZone` setting changes its value
(`CAST(ts AS DATE)`, `extract(hour FROM ts)`), so the key stored when a row was written need not be
the value a later query computes. Index such a value through a stored generated column instead.

A list of values for an indexed column, `col IN (a, b, c)`, `col = ANY (ARRAY[a, b])`,
`col = ANY ('{a,b}'::int[])` or `col = a OR col = b`, is looked up through the index one value at a
time, after equalities on the columns before it in a composite index as well
(`a = 1 AND b IN (2, 3)` on an index over `(a, b)` reads two keys; `a IN (1, 2) AND b IN (3, 4)`
reads four). `EXPLAIN` shows the scan with the number of keys
(`IndexScan: orders using orders_customer (3 keys)`). Values bound as parameters of a prepared
statement count as constants, including an array bound to `col = ANY ($1)`. At most 256 keys are
looked up this way. A longer list, an `OR` over different columns, `NOT IN` and an `IN` list that
holds a column are read with a range or a full scan.

In a query whose joins are all inner or cross joins, a column the `WHERE` fixes to a constant also
fixes every column a join condition or another equality makes equal to it, when the two columns
have the same type: in `SELECT ... FROM orders o JOIN customers c ON c.id = o.customer WHERE c.id =
5`, `orders` is read through `orders_customer` for `o.customer = 5` before the join.

An inner join on one key column of a large table that an index leads with, whose other input
statistics estimate at no more than 256 rows, reads that other input first and then looks up its
distinct keys in the index, one at a time, instead of reading the large table in full: `EXPLAIN`
shows the large table as `IndexScan: big using big_pkey (keys from the other side)`. Both key
columns must have the same type, and both tables must have been analyzed. When the other input
turns out to hold more than 256 distinct keys, the large table is read in full after all.

A query whose `WHERE` fixes the leading columns of a composite index to one constant each, and
orders by the columns that follow them with a `LIMIT`, reads that part of the index in order and
stops once the `LIMIT` is filled, in either direction: `WHERE tenant = 1 ORDER BY id DESC LIMIT 10`
over an index on `(tenant, id)` reads 10 rows, with no sort. The `WHERE` may also bound the first
ordering column, from below, from above or both (`id >= 1000`, `id < 5000`,
`id BETWEEN 10 AND 90`, a constant on either side of the comparison); the bound becomes the start
or the end of the part of the index that is read, and the read still stops at the `LIMIT`. So
`WHERE tenant = 1 AND service > 'billing' ORDER BY service LIMIT 1` over an index on
`(tenant, service, ts)` reads one entry to find the next service. An `ORDER BY` may repeat a column
the `WHERE` fixes (`ORDER BY tenant, service`), which changes nothing. The ordering columns must be
`NOT NULL` and all sort in one direction. A second bound on the same side of a column
(`id > 5 AND id > 9`), a bound on a later ordering column, or any other condition in the `WHERE`
makes the rows be read and sorted instead, with the same result.

A constant compared with an index key counts as a value of the key's type when it converts to that
type exactly, the same way for every index read: an integer literal against a `BIGINT` or
`SMALLINT` key, a quoted string against a `UUID`, a date or a numeric key, and a cast such as
`5::bigint` or `CAST('...' AS uuid)`. A value the key cannot hold exactly, such as `1.5` against an
integer key, is compared row by row instead. Equality with `NULL` matches no row and reads none.

`BYTEA` keys, a `BYTEA` primary key included, answer equality, lists of values and range bounds
through their index like `TEXT` keys: `id = '\x8f14e4'::bytea`, `id >= '\x8f' AND id < '\x90'`.
Keys compare byte by byte, a shorter value that is a prefix of a longer one sorting first.

Before an index is chosen, a call to a built-in function whose result depends on its arguments
alone, over constants, is computed once and taken as the constant it returns: `trace_id =
lower('TR5')`, `id = md5('7')::uuid`, `h = decode('8f14e4', 'hex')` read through an index on the
column. These functions are the string functions (`lower`, `upper`, `initcap`, `substring`,
`replace`, `position`, `strpos`, `overlay`, `trim` and its variants, `left`, `right`,
`split_part`, `reverse`, `starts_with`, `translate`, `ascii`, `chr`, `length`, `octet_length`,
`bit_length`), `encode`, `decode`, `md5`, `sha224`, `sha256`, `sha384`, `sha512`, `to_hex`, `abs`,
`mod`, `div`, `gcd` and `lcm`, and casts between plain types. A volatile function such as
`random()` is never computed ahead, and neither is a function call over its result. A call that
fails (`decode('zz', 'hex')`) is left as written, so the error is raised where it was before: for
the first row that needs the value, and not at all when no row does. A parameter of a prepared
statement is a constant here too, so the call is computed again for each set of parameters.

Without statistics, the index a query uses is chosen the same way every time: an index whose
whole key the `WHERE` fixes by equality comes before one that fixes only a leading part of a
longer key, and between two indexes that serve the query equally well the one created first is
used. After `ANALYZE` the choice follows the statistics.

A list of constants in `IN` or `NOT IN` with eight or more members is held as a set and tested
with one lookup per row, so its cost does not grow with its length. The answer is the one the
comparisons with each member give: `NULL IN (...)` is `NULL`, a value found in no member is `NULL`
when the list has a `NULL` member, and `NOT IN` negates that. A value of another type than the
members (an integer tested against `numeric` members, for example) is compared with each member as
before.

A comparison of an indexed column with an expression that reads no column and calls stable
functions such as `now()` or `current_date` (`due_at < now() - interval '6 days'`,
`d = current_date`, `due_at BETWEEN now() AND now() + interval '1 hour'`) is weighed for an
index when the statement runs, with the value the expression has in that statement, just as the
same bound written as a constant is. `EXPLAIN` shows the index the statement reads through at that
moment. This applies to the scan of a single table under its `WHERE`, through indexes on plain
columns that hold every row; partial and expression indexes are not used for such a bound. A
`WHERE` that calls a volatile function, such as `clock_timestamp()` or `random()`, keeps the full
scan.

#### Partial indexes

A partial index keeps only the rows its predicate is true for. The planner reads through it only
when it can prove that every row the query may return is one of those, that is, when the query's
`WHERE` implies the predicate. Otherwise the index could miss rows, and it is not used.

```sql
CREATE UNIQUE INDEX users_email ON users (email) WHERE email IS NOT NULL;
CREATE INDEX jobs_due ON jobs (due_at) WHERE status = 'pending';

SELECT id FROM users WHERE email = 'a@x.org';           -- uses users_email
SELECT id FROM jobs WHERE status = 'pending' AND due_at <= now()
ORDER BY due_at LIMIT 10;                               -- uses jobs_due, no sort
SELECT id FROM jobs WHERE due_at <= now();              -- sequential scan
```

The predicate is split at its top-level `AND`s, and each part must follow from one `AND`-ed
condition of the `WHERE` (two conditions are not combined, so `x >= 5 AND x <= 5` does not prove
`x = 5`). A part follows from a condition when:

- the two are the same condition, with a constant on either side of a comparison
  (`'active' = status` proves `status = 'active'`);
- both compare the same expression with a constant and the condition's value lies inside the part:
  `x = 5` proves `x >= 3`, `x > 4`, `x <> 7` and `x IN (5, 6)`, `x > 10` proves `x > 5` and
  `x >= 10`, and `x IN (1, 2)` proves what both `x = 1` and `x = 2` prove. Integers are not treated
  as steps, so `x > 4` does not prove `x >= 5`;
- the part is `x IS NOT NULL` and the condition is any comparison with `x` on one side, or `x IN`
  or `x BETWEEN`, all of which are NULL rather than true when `x` is NULL;
- a boolean column `flag` stands for `flag = true` and `NOT flag` for `flag = false`;
- the part is `a OR b` and the condition proves `a` or proves `b`, or the condition is `a OR b`
  and both `a` and `b` prove the part.

Constants are compared only when both have one type among boolean, integer, `NUMERIC`, text,
`DATE`, `TIME`, `TIMESTAMP` and `UUID`, and the expression has that type too. Other conditions
(`IS TRUE`, `IS NOT DISTINCT FROM`, `LIKE`, a floating-point constant) prove a part only by being
the same condition. Text compares by byte value whatever the collation, so `COLLATE "C"` on a
condition changes nothing. A predicate involving a `TIMESTAMPTZ` or `TIMETZ` value is never used,
for the reason given above for key expressions.

The index must also serve the query as any index does: the `WHERE` bounds its leading key column
(or key expression of an expression index), or the query orders by its leading key columns with a
`LIMIT`. When the `WHERE` bounds no key of any index, a partial index keyed on columns whose
predicate it implies is read whole, since it holds exactly the rows the predicate accepts:
`WHERE status = 'pending'` alone can read all of `jobs_due`. With statistics this is done only
when the predicate keeps few enough rows that the index read beats the full scan, and of several
such indexes the one keeping the fewest rows is read. In the ordered case the order must be
ascending: the index is read in order under the
`WHERE`, with no sort, and the read stops once the `LIMIT` is filled, which is what a queue polled
with `WHERE status = 'pending' AND due_at <= now() ORDER BY due_at LIMIT n` needs. In a
`SERIALIZABLE` transaction an index read records every entry of its range, so there it reads all
the rows the index holds in the range before the first is returned. A descending order is served
this way only over a `NOT NULL` ordering column, and only when the `WHERE` implies the whole
predicate while holding nothing but conditions of the predicate and at most one constant bound on
each side of that column (the read is then capped at the `LIMIT` in either direction); otherwise it
keeps the sort. `WHERE status = 'pending'` over an index `WHERE status = 'pending' AND prio > 5`
does not imply the predicate, so it keeps the sort in either direction. A nullable ordering
column qualifies only when the `WHERE` or the predicate rules out NULL, since the index keeps NULL
first while an ascending `ORDER BY` puts it last. A `SELECT ... FOR UPDATE` or `FOR SHARE` keeps
its sort, as for any index.

With statistics (`ANALYZE`) the estimate counts only the rows the predicate keeps, so a partial
index holding a small share of the table beats a full index on the same key, while one that holds
most of the table loses to a sequential scan when the bound is wide. An `UPDATE` or `DELETE` whose
`WHERE` is an equality on the whole key of a partial unique index, and implies its predicate,
finds its row through it. A partition's own partial index serves that partition's part of a query
on the partitioned table. A prepared statement's parameters are bound before it is planned, so
`email = $1` uses `users_email` on every execution and `status = $1` uses a `status = 'pending'`
index when the value is `'pending'`. A plan over a table whose only indexes are partial is kept in
the plan cache until an index of that table is created or dropped; a plan over a table with any
other index is not kept.

The predicate means what it means for the table's columns as they are now. `ALTER COLUMN ... TYPE`
on a column the predicate reads evaluates it again for every row under the new type, so the rows
the index holds can change: `WHERE v > '5'` compares text while `v` is `TEXT` (`'10'` is not
greater than `'5'`) and numbers once it is `INT`, and `5.4 > 5` stops holding when `NUMERIC`
becomes `INT` and the value rounds to `5`. `RENAME COLUMN` renames the column in the predicate
too, so a column added later under the old name is not the one the index filters on,
and `DROP COLUMN` drops an index whose key or predicate reads the column.

#### Unique indexes and NULL keys

A unique index treats NULL keys as distinct by default (`NULLS DISTINCT`): any number of rows may
have a NULL in a key column, and only rows whose whole key is non-NULL can collide. With
`NULLS NOT DISTINCT`, NULL counts as a value like any other, so two rows with the same key collide
even when it holds a NULL. Combined with a `WHERE` predicate, only the rows the predicate accepts
take part. That gives "one active row per key, where the key may be NULL":

```sql
CREATE TABLE subscriptions (id UUID PRIMARY KEY, account TEXT, state TEXT NOT NULL);
CREATE UNIQUE INDEX subscriptions_one_active ON subscriptions (account)
  NULLS NOT DISTINCT WHERE state = 'active';

INSERT INTO subscriptions VALUES (gen_random_uuid(), NULL, 'active');
INSERT INTO subscriptions VALUES (gen_random_uuid(), NULL, 'ended');   -- fine: not active
INSERT INTO subscriptions VALUES (gen_random_uuid(), NULL, 'active');
-- ERROR 23505: duplicate key violates unique index subscriptions_one_active

INSERT INTO subscriptions VALUES (gen_random_uuid(), NULL, 'active')
ON CONFLICT (account) WHERE state = 'active' DO UPDATE SET state = 'replaced';
```

- A unique index created by an earlier release allowed only one NULL per key. It now follows
  `NULLS DISTINCT` like any other, so it accepts several NULLs. If you rely on a single NULL,
  drop the index and recreate it with `CREATE UNIQUE INDEX ... NULLS NOT DISTINCT`.
- `NULLS [NOT] DISTINCT` is only accepted on a `UNIQUE` index (`42601` otherwise).
- A unique index cannot be created on a partitioned table (`0A000`), because it could not see a
  duplicate across partitions. Declare a `UNIQUE` constraint on the partitioned table instead (it is
  enforced across all partitions, see [Keys across partitions](#keys-across-partitions)), or create the unique index on each partition.
- The index is checked on every write: `INSERT`, `INSERT ... SELECT`, `COPY`, `UPDATE` (including a
  row moving into or out of the predicate), `MERGE`, both upsert arms and foreign-key cascades.
  `CREATE UNIQUE INDEX` over existing rows refuses with `23505` when they already hold a duplicate.
- Each writer of a key takes a key lock held to the end of its transaction, so two transactions
  writing the same key never both commit, at any isolation level: the second one fails at once with
  `40001` (retry it) or, when the first has already committed, with `23505`. A row that leaves a key
  (its key changes, it leaves the predicate) keeps the key locked until its transaction ends, and a
  row deleted by a transaction still in progress keeps its key taken, so a rollback can never
  restore a duplicate.
- `ON CONFLICT (cols)` infers a full unique index over exactly those columns when no `PRIMARY KEY`
  or `UNIQUE` constraint matches. A partial unique index is inferred only from
  `ON CONFLICT (cols) WHERE pred`, when each `AND`-ed condition of the index's predicate also appears
  in `pred`. This works wherever the `INSERT` appears, including `PREPARE ... AS` and a
  data-modifying `WITH`. A bare `ON CONFLICT DO NOTHING` skips a row that would collide on any
  unique index, one keyed by an expression such as `lower(name)` included; a conflict target names
  columns only, so it never infers an index keyed by an expression.
  `ON CONFLICT ON CONSTRAINT` names a constraint, not an index.
- The setting is kept across restarts and dropped with `DROP INDEX`. `information_schema.statistics`
  lists the index with `non_unique = 0`; the setting itself is not shown there, as for a constraint.

### Views, sequences, domains, schemas, databases

```sql
CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 1000;
CREATE OR REPLACE VIEW big_orders AS SELECT * FROM orders WHERE total > 500;
CREATE VIEW my_orders WITH (security_invoker = true) AS SELECT * FROM orders;
ALTER VIEW big_orders RENAME TO large_orders;
DROP VIEW large_orders;

CREATE MATERIALIZED VIEW daily AS
  SELECT date_trunc('day', placed) AS d, count(*) AS n FROM orders GROUP BY 1;
REFRESH MATERIALIZED VIEW public.daily;
ALTER MATERIALIZED VIEW daily RENAME TO daily_orders;
-- DROP TABLE orders is now refused (2BP01); DROP TABLE orders CASCADE drops daily_orders too

CREATE SEQUENCE invoice_no START 1000 INCREMENT BY 5;
SELECT nextval('invoice_no'), currval('invoice_no');
SELECT setval('invoice_no', 5000);
ALTER SEQUENCE invoice_no INCREMENT BY 10 MAXVALUE 100000;
ALTER SEQUENCE invoice_no RESTART WITH 2000;    -- the next nextval is exactly 2000
ALTER SEQUENCE invoice_no RESTART;              -- back to its START
DROP SEQUENCE invoice_no;

CREATE DOMAIN positive_int AS INT CHECK (VALUE > 0);
DROP DOMAIN positive_int;

CREATE SCHEMA reporting;
CREATE TABLE reporting.facts (id INT);
DROP SCHEMA reporting CASCADE;          -- RESTRICT (the default) refuses a non-empty schema

CREATE DATABASE app;                    -- a separate physical database; connect to it by name
ALTER DATABASE app OWNER TO alice;      -- a superuser gives it to another role
DROP DATABASE app;
```

#### View dependencies

A view depends on the tables, views and materialized views its body reads, and so does a materialized
view:

- `DROP TABLE`, `DROP VIEW` and `DROP MATERIALIZED VIEW` without `CASCADE` (or with `RESTRICT`)
  refuse with `2BP01` while a view or materialized view reads the relation, and the message names
  them. `CASCADE` drops them first, and every view that reads one of them in turn, with a notice for
  each.
- `ALTER TABLE ... DROP COLUMN` refuses with `2BP01` for a column a view reads, and `DROP COLUMN
  ... CASCADE` drops the views. `ALTER TABLE ... ALTER COLUMN ... TYPE` is allowed under a view:
  a view is read again on each use, so it reads the column as its new type.
- What a view reads is found by reading its body the way a query does, so a view that only spells
  the name (as a column alias or in a string), or reads a same-named relation of another schema,
  does not depend on it. Nothing is stored for this: views made by earlier releases are covered the
  same way, with no step after upgrading. A view an earlier release let outlive its table still
  fails with "table not found" when read until it is dropped or redefined.
- A transaction that creates a view holds what the view reads (each table shared) until it ends, and
  a drop holds the relation exclusively before it looks for readers: of a view creation and a drop of
  what it reads, whichever comes second fails with `40001`.

#### Policies, triggers and routines that read what is dropped

A row-level security policy, a trigger or a routine reads the objects it was made over, never an
object made later under the same name. A `DROP` therefore never leaves one of them reading a name
whose object is gone:

- `DROP TABLE`, `DROP VIEW` and `DROP MATERIALIZED VIEW` without `CASCADE` refuse with `2BP01`
  while a policy of another table, or a trigger's `WHEN` or action statement on another table,
  reads the relation or a view or materialized view that goes with it. The message names
  them. `CASCADE` drops those policies and triggers too, with a notice for each. A policy or
  trigger of the dropped table itself goes with the table, as before.
- A function or procedure whose body reads the relation refuses the drop with `2BP01`, and
  `CASCADE` does not change that: a routine is never dropped by `CASCADE`, since a call to it may
  come from anywhere. Drop the routine first, or replace its body.
- `DROP SEQUENCE`, `DROP TYPE` and `DROP DOMAIN` refuse with `2BP01` while a view, a materialized
  view, a policy, a trigger or a routine names the sequence (a `nextval`, `currval` or `setval`
  literal) or the type (a cast to it), for `CASCADE` too.
  `DROP FUNCTION` and `DROP PROCEDURE` refuse the same way while a routine body or a trigger action
  calls the routine, and `DROP FUNCTION` still refuses for the views, policies, trigger conditions
  and defaults that call it. Functions dropped in one statement (`DROP FUNCTION f, g`) do not hold
  each other up.
- `DROP SCHEMA ... CASCADE` drops the policies and triggers outside the schema that read one of
  its relations, and refuses while a routine outside the schema reads one of its objects. A routine
  inside the schema goes with it, so it holds nothing up.

A definition reads a name when it was bound to that schema when it was made, or when its text spells
the name qualified (`app.flags`); a policy, view or materialized view is also read the way a query
reads it. The text is read as SQL tokens, so a name that only appears in a string literal or a
comment holds nothing up, apart from a sequence, which a `nextval('app.ids')` literal names: only a
literal that is the whole name a `nextval`, `currval` or `setval` call is given counts, so a
condition such as `WHEN (NEW.s = 'ids')` holds no sequence up. A sequence name a body computes
(`nextval('app' || '.ids')`) is looked up when the call runs, so it holds nothing up. A routine or
trigger an earlier release made is given a record of its bindings the first time this release opens
the database (see [Routines and triggers an earlier release
made](#routines-and-triggers-an-earlier-release-made)). One that still has none, on a standby or
under `--skip-upgrade-checks`, counts as reading every relation whose name appears in its text
outside literals and comments, in any schema.

A view, a materialized view, a policy, a trigger's `WHEN` condition and a column default note each
sequence they name with a constant (`nextval('ids')`, `nextval('app.ids'::regclass)`,
`"nextval"(('ids'))`, and any other spelling of the same call) when they are made, as that sequence
itself, not as its name: an unqualified name is resolved through the path of the role making the
definition. A materialized view keeps that binding, so `REFRESH` reads the same sequence whatever
the search path of the role refreshing it; a sequence name its query computes is looked up in the
path the view was made under, and read only when the view's owner, a superuser or the role
refreshing it owns the sequence it finds (`42501` otherwise).

`DROP SEQUENCE` and `DROP SCHEMA`, with or without `CASCADE`, are refused with `2BP01` while such a
definition reads the sequence, however its text spells it. So is a statement that would drop a
`SERIAL` or identity sequence along with what owns it: `DROP TABLE` (with `CASCADE` too), `ALTER
TABLE ... DROP COLUMN` and `ALTER COLUMN ... DROP DEFAULT`. A definition being made over a sequence
and a drop of that sequence in another transaction never both commit, in either order: the one that
comes second fails with `40001` and can be retried. So does a definition over a sequence another
transaction is still making, or whose name finds no sequence while another transaction is dropping
one of that name, so that a drop rolled back never leaves a definition reading the sequence without
noting it. A transaction prepared with `PREPARE TRANSACTION` keeps these holds until `COMMIT
PREPARED` or `ROLLBACK PREPARED`, also across a restart: a view it made over a sequence name that
found no sequence keeps that name held, and `CREATE SEQUENCE` of the name fails with `40001`
meanwhile.

A definition only ever reads the sequence it noted. A sequence is told apart from one made later
under the same name by the transaction that made it as well as by its id, since the engine can give
the id of a dropped sequence to a new one once it has written a checkpoint and restarted. Should the
noted sequence be gone and another be made under its name since, the definition fails with `42P01`
(`sequence app.ids that this definition was made over no longer exists`) instead of reading the new
one; replace the definition to read it.

A sequence that does not exist yet when a view or a policy is made, whether its text names it with
its schema (`nextval('app.ids')`, in any spelling) or without, is not noted, and holds nothing up.
The view or policy reads it by the name its text spells, checked at each read as a name it computes
is: it is read only when the owner of the view (of the table, for a policy), a superuser or the role
reading it owns the sequence the name finds, and refused with `42501` otherwise, also after a
restart. A view an earlier release made without such a note reads its sequences by name, as it did
there. A
materialized view or a trigger `WHEN` condition over such a name is refused when it is made
(`42704`): the first runs its query then, and the second looks up the sequences it names then.

All this holds while only this release opens the database. A database that an earlier release opened
in between is protected only as that release protects it: it lets a noted sequence be dropped and
made again under its name, possibly by another role and, after a checkpoint and a restart, under the
same id, which this release cannot then tell from the one noted. When this release opens the
database again, a definition whose noted sequence is gone fails with `42P01`, and a definition, a
trigger condition, a function or a procedure the earlier release made, replaced, renamed or changed
is noted again as it reads then: a line is logged at `WARN` for it, naming each sequence it reads
now however its text names it, and it is listed in `information_schema.nusadb_routine_foreign_reads`
when neither its owner (the owner of the table, for a trigger) nor a superuser owns that sequence.
After going back and forth between releases, review those lines and that listing.

`CASCADE` drops a policy or trigger only when it is known to read what is dropped: its analysis or
the record kept with it shows so, or its text names the relation with its schema right after `FROM`,
`JOIN`, `INTO`, `UPDATE`, `TABLE`, `ONLY`, `USING` or `TRUNCATE`. One found only by its text (a
qualified name elsewhere in it, or any name in a trigger that has no record) refuses the drop with
`2BP01` under `CASCADE` too, and the message names it; replace it or drop it first. Objects of a
session's temporary schema are left out: they go with the session.

A `CREATE POLICY`, `CREATE FUNCTION`, `CREATE PROCEDURE` or `CREATE TRIGGER` holds the schemas,
tables and views it reads until its transaction ends, the way a view being created holds what its
body reads. A `DROP` of one of them in another transaction at the same time fails with `40001`,
whichever of the two comes second, so a definition is never made over an object dropped beside it.
The same holds while one of those relations is being altered by another transaction, and for a
`CREATE INDEX` or `TRUNCATE` of one of them: those also fail with `40001` while a policy, routine or
trigger being made over the table is not yet committed. Retry the one that failed.

A policy an earlier release left reading a table or schema that no longer exists is found when the
server opens the database, and is logged once at `WARN`. From then on each of its expressions reads
as `false`, so it grants no row and lets no row through, even after an object of the name is made
again, by any role. `ALTER POLICY` with a new `USING` or `WITH CHECK`, or `DROP POLICY` and
`CREATE POLICY`, lets it go; a change of its roles or its name keeps it as it is. The policies found
so are listed in the internal catalog table `nusadb_dangling_policies`, which only a superuser can
read; it is not changed by hand. If the database cannot be searched for such policies as it opens,
it is not opened, and the next open tries again. A standby takes the primary's list through the log,
so upgrade the primary for it to be made.

`CREATE DATABASE` needs the `CREATEDB` attribute, or a superuser, and the role that runs it owns the
new database; `nusadb_databases` lists each database with its `owner`. `DROP DATABASE` and
`ALTER DATABASE` are for the database's owner or a superuser. `ALTER DATABASE ... RENAME TO` also
needs `CREATEDB`, and `ALTER DATABASE ... OWNER TO role` gives the database to another role, which
only a superuser may do; `role` must be a role of the database the session is connected to
(`42704` otherwise). `OWNER TO` moves only the database: the owner of `public` in that database
stays as it was, and `ALTER SCHEMA public OWNER TO role`, run while connected to that database
(where `role` must be a role too), moves `public`. Anyone else is refused with `42501`. A database that does not exist is
reported as such (`3D000`) to anyone, and `DROP DATABASE IF EXISTS` of one does nothing.

Roles are kept per database, so these statements look only at the database the session is
connected to. There, the role the session acts as counts with its own `SUPERUSER` and `CREATEDB`
attributes; a membership in a role that holds them does not lend them. A database is owned by the
role it records, matched against the name the session logged in as: a member of that role does not
own it, nor does a session that changed role with `SET ROLE`. An owner may connect to any database
to drop its own. While a role owns a database it cannot be dropped or renamed, and no role can be
renamed to its name (`2BP01`).

`CREATE DATABASE`, `DROP DATABASE` and `ALTER DATABASE ... OWNER TO` run outside a transaction
block only (`25001`, which fails the block). A database cannot be dropped while the session is connected to it or another
session uses it (`55006`), and the default database cannot be dropped. `ALTER DATABASE` forms other
than `OWNER TO` (`RENAME TO`, `SET`, `RESET`, `WITH ...`) are accepted and change nothing; inside a
transaction block, one refused fails the block like any other statement.

A database that an earlier release created has no recorded owner, and its `owner` is NULL: only a
superuser may drop or alter it until `ALTER DATABASE name OWNER TO role` gives it one.

A `DROP` of tables, views, materialized views, indexes, sequences, schemas or roles takes a list of
names (`DROP TABLE a, b`) and drops them in one transaction: without `IF EXISTS` a missing name
refuses the whole statement and nothing is dropped. Two names in the list that resolve to one
object, such as `DROP TABLE t, public.t` or a name given twice, drop it once.

Schema names starting with `nusadb_` are kept for the system, sessions' temporary schemas among
them: `CREATE SCHEMA` refuses such a name with `42939`, for a superuser too and with `IF NOT EXISTS`
as well. The prefix is matched as written, so a quoted `"NUSADB_x"` is an ordinary name. A `CREATE
SCHEMA` (with or without `IF NOT EXISTS`) of a schema another transaction is still creating or
dropping fails with `40001` and can be retried: until that transaction ends, the schema may yet not
exist.

A schema name may not contain a dot, and neither may the name of a plain view, a function or a
procedure of `public`: `CREATE SCHEMA "a.b"`, and `CREATE VIEW "a.v"`, `CREATE FUNCTION "a.f"()`,
`CREATE PROCEDURE "a.p"()` and `ALTER VIEW ... RENAME TO "a.v"` in `public`, are refused with
`42602`, for a superuser too and with `IF NOT EXISTS` as well (see [Names that hold a
dot](#names-that-hold-a-dot)).

`DROP SCHEMA` without `CASCADE` (or with `RESTRICT`) refuses a schema that still holds a table,
view, materialized view, sequence, routine, type or domain, with SQLSTATE `2BP01`. `DROP SCHEMA ... CASCADE` drops each object in the schema
the way its own `DROP ... CASCADE` would:

- every table, with its indexes, constraints, column defaults, triggers, policies, comments,
  ownership and grants, and the sequences of its `SERIAL` and identity columns;
- foreign keys that cross the schema boundary, in either direction. A table outside the schema
  that references a dropped table keeps its rows and loses only that foreign key, and a table
  outside the schema that a dropped table referenced no longer carries the dropped key;
- the partitions of a partitioned table in the schema, wherever they live, and a partition in the
  schema whose partitioned parent lives elsewhere (the parent stays, without that partition);
- the views and the standalone sequences created in the schema. A view or sequence of the
  default schema whose own name holds a dot (`CREATE VIEW public."z.v"`) is never treated as a
  member of schema `z`;
- the materialized views, functions and procedures of the schema;
- its enum types, composite types and domains, after its tables. A column or a composite field of
  another schema that still uses one of them refuses the statement (`2BP01`), and nothing is
  dropped; drop or change that column first.

A view or materialized view outside the schema that reads a dropped table is dropped with it, the
same as for `DROP TABLE ... CASCADE` (see [View dependencies](#view-dependencies)).

The whole statement is one transaction step: inside `BEGIN`, a `ROLLBACK` restores the schema and
everything in it. Dropping a foreign key takes the referenced table's lock without waiting, so a
transaction that is writing to a table outside the schema that a member table references makes
`DROP SCHEMA ... CASCADE` fail with `40001`; retry it once that transaction ends.

A transaction that creates a table, view, sequence or index in a schema, or renames a table there,
holds the schema until it ends. `DROP SCHEMA` fails with `40001` meanwhile, and so does such a
statement while another transaction is dropping the schema, or is creating it and has not
committed. Once the schema is gone, creating a table, view or sequence in it fails with `3F000`,
whatever the transaction's snapshot and whatever the schema is called. A statement on a table that
went with the schema (`CREATE INDEX`, renaming the table, `ALTER TABLE ... ADD PRIMARY KEY`, or
`CREATE TABLE ... PARTITION OF` it) fails with `42P01` instead, as the table no longer exists. A
`DROP SCHEMA` in a transaction whose snapshot predates a view or sequence another session has since
committed into the schema fails with `40001`; retried in a new transaction, it drops that object
with the rest. Under `REPEATABLE READ` or `SERIALIZABLE`, the retries can keep failing that way for
as long as other sessions go on creating in the schema, since each new snapshot can again predate
a create. Run such a `DROP SCHEMA` under `READ COMMITTED` (the default), or retry it once the
creates stop.

A data directory written by an earlier release may still hold foreign keys, constraints and
indexes of tables dropped through `DROP SCHEMA ... CASCADE`. The server removes them when it opens
the database (it reads the catalog only, so this costs nothing on a clean database) and logs each
removed foreign key at `WARN`. Until then, a foreign key whose table on the other end no longer
exists is skipped, with a `WARN` log line, instead of refusing the statement. Views and sequences
such a release left under a dropped schema are not removed automatically: that release did not
record which schema a dotted name belongs to, so such a name may be a default-schema object named
with a dot. Each is logged at `WARN` at open with the `DROP VIEW` or `DROP SEQUENCE` statement that
removes it. For the same reason, a view or sequence that release created in a schema that still
exists is not dropped by `DROP SCHEMA ... CASCADE` (nor counted by `RESTRICT`); drop it by name.

A view over a single table with no aggregate is auto-updatable: `INSERT`, `UPDATE` and `DELETE`
through it reach the base table, and the rows of its children when the table is an inheritance
parent or a partitioned table. A view defined over `FROM ONLY parent` covers the parent's own rows:
`UPDATE` and `DELETE` through it leave the children's rows alone, as a read through it does.
`ONLY` written on the view in the statement (`UPDATE ONLY v`) changes nothing, since the view's
definition decides which tables it covers. The statement names the view, in `WHERE` and in `RETURNING`
(`RETURNING row_to_json(v)`), and the base table's name means nothing there. With `WITH CHECK
OPTION`, a row written through the view must stay visible through it:

```sql
CREATE VIEW small_orders AS
  SELECT * FROM orders WHERE total < 100 WITH CHECK OPTION;
INSERT INTO small_orders (customer, total) VALUES (1, 500);
-- ERROR 44000: new row violates check option for view `small_orders`
```

The check applies to `INSERT` and `UPDATE` (a `DELETE` cannot make a row invisible-but-present).
`LOCAL` and `CASCADED` are both accepted and behave the same, since an updatable view sits on one
base table.

A view's unqualified names are bound when it is created, or last replaced with `CREATE OR REPLACE
VIEW`: the schema each relation name (a table, a view, a materialized view) resolved to under the
creator's `search_path`, and the schema of each sequence a `nextval`, `currval` or `setval` literal
names (or a name built from literals alone, such as `'app.' || 'ids'`), are recorded with the view,
and the name means that schema's object wherever the view is
read, whoever reads it and under whatever `search_path`. A relation of the same name created later
in another schema, by any role, is never read in its place, nor is a temporary table of the
reader's; a relation dropped since is not found (`42P01`), even when another schema holds one of
the name. A view over its creator's temporary table is bound to that table: other sessions are
refused it. The body of a function the view calls, SQL or NusaScript, resolves its own names where
it is called, through the reader's `search_path`, as it does when a statement calls the function
directly; the arguments the view passes it are bound with the view. A statement that inserts,
updates or deletes through an auto-updatable view reaches the table a read of the view reads, and
the view's filter and check option call the functions a read of it calls, whatever the writer's
`search_path` and temporary tables.
A view created by an earlier release resolves through its
reader's `search_path` until it is replaced. `ALTER TABLE ... DROP COLUMN` and `RENAME COLUMN` judge a
view by the relations it reads: a view that reads the column holds the change up (`2BP01`, or is
dropped with `DROP COLUMN ... CASCADE`), and a view that reads another table of the same name does
not. A view created by an earlier release is judged by what it reads under the default
`search_path`.

A materialized view holds the result of its last `REFRESH`. Incremental maintenance is opt-in with
`CREATE MATERIALIZED VIEW ... WITH (incremental = true) AS ...`; a body that cannot be maintained
incrementally is refused rather than silently downgraded.

A materialized view lives in a schema, as a table does: `CREATE MATERIALIZED VIEW app.mv` makes it
in `app` (with `CREATE` on it), and an unqualified name in the current schema. A temporary schema
holds none (`0A000`), and one of the default schema may not have a name holding a dot (`42602`);
one an earlier release made keeps working under its quoted name. Two schemas may each hold a
materialized view of one name. `COMMENT ON MATERIALIZED VIEW`, `REFRESH MATERIALIZED VIEW`,
`DROP MATERIALIZED VIEW` and `ALTER MATERIALIZED VIEW ... RENAME TO` / `OWNER TO` take its name bare
or as `schema.name`, either part quoted. A bare name resolves as it does in a `SELECT`: the
session's temporary table of that name, else the first schema of the `search_path` holding a
relation of the name. A name that resolves to a table or a plain view is refused with `42809`, and one that
resolves to nothing with `42P01`. `REFRESH` accepts `WITH DATA`, which is what it does anyway;
`CONCURRENTLY` and `WITH NO DATA` are refused (`0A000`). `DROP MATERIALIZED VIEW [IF EXISTS] a, b
[CASCADE | RESTRICT]` drops the views in order in one transaction; without `IF EXISTS` a missing
name refuses the whole statement and nothing is dropped.

A materialized view reads the tables and views its body named when it was created, directly or
through a view, which are recorded with the view: a table (another materialized view included) by
its identity, a view by its schema and name. `REFRESH` runs the body on behalf of the view's owner,
whichever session runs it: `CURRENT_USER` is the owner (`SESSION_USER` stays the role that logged
in), and the row-level security of a table the body reads is applied as it is for the owner. A name
that one of the recorded relations carries resolves to that relation alone, so a table or view of
the same name created later in a schema earlier on the creator's `search_path`, or a table created
again under the name after the original was dropped, is never read in its place. A view replaced
with `CREATE OR REPLACE VIEW` is still the one read, with its new body, and so is a materialized
view replaced with `CREATE OR REPLACE MATERIALIZED VIEW`. Other names resolve through the
`search_path` in effect at `CREATE`, and never through the refreshing session's temporary tables.
A function the body calls by its name alone is the one that `search_path` found at `CREATE` (or the
last `CREATE OR REPLACE`), at every `REFRESH` and in incremental maintenance alike, so a function of
the name created later in a schema earlier on that path, or found first by the refreshing session's
`search_path`, is never called in its place; the function cannot be dropped while the view calls it.
The body of that function resolves its own names as they were when the function was made (see
[Routines and triggers](#routines-and-triggers)), at every `REFRESH` and as the view is kept up to
date alike, whatever the path of the session refreshing it or writing the table. A function of the
same name that the writer's path finds first is not called, and a writer whose path does not find
the body's names writes the table all the same.
A table, view or materialized view that a materialized view reads, directly or through a view,
cannot be dropped while it does (`2BP01`, naming the materialized views), so no relation created
later under its name is read in its place; `DROP ... CASCADE` drops those materialized views too,
and the ones that read them in turn, each once (a `NOTICE` names each). So does `DROP SCHEMA ...
CASCADE` for the relations of the schema, and `DROP TABLE` of a partitioned table, whose partitions
go with it at any depth, only with `CASCADE` when a materialized view reads one of them. A
materialized view being created holds the relations its body reads until it commits, and such a drop
holds the relation it drops and every materialized view it drops with it, so the two never both
commit: while one of them runs, the other is refused (`40001`) and can be retried, as are two drops
that reach the same materialized view, and a creation over a materialized view being renamed. `ALTER TABLE ... DROP COLUMN ... CASCADE` names
in a `NOTICE` each view, materialized view, policy and trigger it drops with the column.
`CREATE OR REPLACE MATERIALIZED VIEW` refuses a body that reads the view itself, directly, through a
plain view or through materialized views that read it (`42P17`), and leaves the view as it was. A
plain view holds up the drop of what it reads in the same way (see [View dependencies](#view-dependencies)). A relation an earlier
release dropped is not refreshed from (`42P01`), and the view keeps its rows; drop the view and
create it again. For a view an
earlier release created, the relations are recorded as the database opens (see the deployment
guide), resolved through the default schema as that release's `REFRESH` resolved them, and never a
table created after the view; one whose relations could not be told is not refreshed (`55000`)
until it is created again.
An
incrementally maintained view follows
its base table itself: writes to another table of the same name, in another schema or a session's
temporary one, leave it alone, and dropping the base table ends the maintenance (the view keeps its
rows, and a later table of the same name does not feed it). It is kept up to date row by row only while
that gives what its owner's `REFRESH` would. When row-level security on the base table comes to
apply to the owner (it is enabled and the owner is not a superuser), or a permanent table comes to
inherit from the base or becomes a partition of it, the view is no longer maintained: it keeps its
rows, a `WARNING` says so to the session that caused it, writes to the base table go on, and
`REFRESH` brings the view up to date. Creating a view `WITH (incremental = true)` over a table whose
row-level security applies to its owner is refused (`0A000`). A session's temporary child of the
base table is that session's alone and changes nothing for the view, but that session may not
`REFRESH` it while the child exists (`0A000`). A body that reads a temporary table,
directly or through a view, is refused (`0A000`), since the view would hand that table's rows to
other sessions.

`CREATE SEQUENCE` without bounds counts up from 1 to the largest `BIGINT`, or with a negative
`INCREMENT` down from -1 to the smallest; `START` defaults to the bound it counts from. A zero
`INCREMENT`, a `MINVALUE` not below `MAXVALUE` and a `START` outside them are refused (`22023`).

`ALTER SEQUENCE` takes any mix of `INCREMENT [BY]`, `MINVALUE` / `NO MINVALUE`, `MAXVALUE` /
`NO MAXVALUE`, `START [WITH]`, `RESTART [[WITH] n]`, `CACHE n` (accepted, no effect) and
`CYCLE` / `NO CYCLE`, validates the merged definition, and `IF EXISTS` makes a missing sequence a
no-op. The change takes effect at once and a rollback of its transaction does not undo it, although
`information_schema.sequences` goes back to showing the old definition. `information_schema.sequences` lists each sequence a role owns or holds a privilege on with its bounds, under the schema
it was created in and its name there (a sequence created on an older release appears there after
its first `ALTER SEQUENCE`). The sequence of a `SERIAL` or identity column is dropped with its table.
`DROP SEQUENCE` on a sequence a column default draws from, a `SERIAL` or identity column's or a
`DEFAULT nextval('s')`, is refused with `2BP01` (`cannot drop sequence "s" because column default
of table "t" depends on it`). `DROP SEQUENCE s CASCADE` drops those defaults instead, with a notice
for each, and keeps the columns and their values; a `SERIAL` column stays `NOT NULL` and takes only
a value given for it from then on. `DROP SCHEMA ... CASCADE` drops a default of a table outside the
schema that draws from one of its sequences the same way. A default counts as drawing from the
sequence it was bound to when it was declared (an unqualified name stored by an earlier release
from the sequence that name reads as when a row takes the default), never from one the dropping
session's `search_path` finds, so dropping a sequence of the same name in another schema, by any
role, leaves the default alone. Sequence functions take the sequence
name as a text literal, which may be cast to `regclass` (`nextval('s'::regclass)`, `CAST('s' AS
regclass)`); `regclass` is accepted nowhere else (`0A000`). In a query they may only appear where
they are evaluated exactly once: the select list of a `SELECT` without `FROM` or a `VALUES` row. The
body of a SQL function follows the same rule: a body that is an expression may call them, and so may
the select list of a body query without `FROM`, while a call in its `WHERE`, `HAVING` or `ORDER BY`,
or in a query over a table, is refused (`0A000`), as it is in a statement. A column default is
evaluated for each row that takes it (see
[Column defaults that draw from a sequence](#column-defaults-that-draw-from-a-sequence)).

A sequence without `CYCLE` that has handed out its last value refuses the next `nextval` with
`2200H`, and so does every write that draws from it (an `INSERT`, `COPY`, `UPDATE ... SET col =
DEFAULT`, `MERGE` or `ON CONFLICT` filling a `SERIAL` or identity column, or a column whose default
calls `nextval`). The message names the
sequence and the bound: `nextval: reached maximum value of sequence "invoice_no" (100000)`, or
`minimum` for a descending one. Whether the sequence has run out is decided by the sequence
itself; when its recorded definition does not match where it stopped, the message names the
sequence without a bound (`nextval: reached the limit of sequence "invoice_no"`). The failed call
does not move the sequence. With `CYCLE` it wraps to the opposite bound instead. `setval` with a value outside `MINVALUE .. MAXVALUE` is refused with
`22003` (`setval: value 0 is out of bounds for sequence "invoice_no" (1..100000)`) and leaves the
sequence where it was.

`CREATE DOMAIN` accepts a base type and a `CHECK`; a `DEFAULT` or `COLLATE` on a domain is not
accepted yet. A domain's `CHECK` follows the same [volatility](#volatility) rule as a table's. A
column of a domain over `SMALLINT` or `INTEGER` refuses a value outside that range (`22003`), as a
column declared of the base type does; such a column made by a release before 0.1.0-beta.22 keeps
taking any 64-bit value, as it did. So does a column of a domain over `SMALLINT[]`, `INTEGER[]` or
`NUMERIC(p, s)[]` refuse an element its element type does not hold, and round a `NUMERIC` element to
its scale; one made by an earlier release keeps its elements as it did. A domain over
`VARCHAR(n)`, `CHAR(n)`, `NUMERIC(p, s)` or `BIT(n)` holds its columns to that length, precision or
range as the base type does.

### Comments

```sql
COMMENT ON TABLE orders IS 'One row per checkout';
COMMENT ON COLUMN orders.total IS 'Gross, including tax';
COMMENT ON COLUMN sales.orders.total IS 'Schema-qualified';
COMMENT ON CONSTRAINT orders_total_check ON orders IS 'No negative totals';
COMMENT ON INDEX orders_placed_idx IS 'Serves the daily report';
COMMENT ON TRIGGER orders_audit ON orders IS 'Writes the audit log';
COMMENT ON FUNCTION net_total(numeric) IS 'Total without tax';
COMMENT ON PROCEDURE close_day IS 'Run at midnight';
COMMENT ON VIEW sales.big_orders IS 'Orders over 1000';
COMMENT ON MATERIALIZED VIEW daily_totals IS 'Refreshed hourly';
COMMENT ON SCHEMA sales IS 'Order data';
COMMENT ON SEQUENCE sales.invoice_no IS 'Invoice numbers';
COMMENT ON TYPE order_state IS 'Lifecycle of an order';
COMMENT ON DOMAIN positive_amount IS 'Amounts above zero';
COMMENT ON TABLE orders IS NULL;        -- remove
```

Names resolve the way the object's own statements resolve them: a table (and the table of a
column, constraint or trigger) through the search path or an explicit schema, a view or sequence
in the current schema unless qualified, functions and procedures through the search path or an
explicit schema, and materialized views, types and domains in `public` (named bare or with
`public.`; another schema is `0A000`). An object that does not exist is refused with the SQLSTATE its `DROP` would
report: `42P01` for a table or view, `42703` for a column, `42704` for a constraint, index,
trigger, sequence, type or domain, `42883` for a function or procedure and `3F000` for a schema.
`IS NULL` or `IS ''` removes a comment, and setting one again replaces it. A materialized view
has one comment: `COMMENT ON TABLE` and `COMMENT ON MATERIALIZED VIEW` write the same one.

Commenting on an object needs its owner or a superuser, the same rule as dropping it (see
[Access control](#access-control)). A column, constraint, index or trigger follows its table. Only a
superuser comments on another session's temporary objects.

Function and procedure names are unique, so the name alone identifies one. An argument list, when
given, must have as many entries as the routine has parameters (a procedure may be named by its
`IN` parameters or by all of them); otherwise the statement names a routine that does not exist
and fails with `42883`. Parameter types are not recorded, so only the count is compared.
`COMMENT ON TYPE` also accepts a domain; the comment is the domain's under either statement.

A comment is part of the object. Renaming a table, a column or a trigger keeps it; dropping the
object removes it, including drops that happen by cascade (a dropped column takes the comments of
the indexes and constraints on it, `DROP TABLE` those of its columns, constraints, indexes and
triggers, `DROP SCHEMA ... CASCADE` those of its tables and the schema's own). Comments are
transactional: one written in an open transaction is invisible to other sessions until it
commits, and a rollback discards it. They are stored durably and survive a restart. Two
transactions writing the comment of one object, or one commenting on an object while another
drops or alters it, conflict: the second fails with `40001` and can retry.

Comments are read back from `information_schema.nusadb_comments`, one row per comment. A comment on
another session's temporary object is never listed. A comment on a table, view, materialized view,
function, procedure, sequence or schema, or on anything that belongs to a table, is listed to a
superuser and to a role the `information_schema` view of that object lists it to (see
[Introspection](#introspection)): a column's comment as `columns` lists the column, a constraint's
or a trigger's as `table_constraints` and `triggers` list them, and an index's as `statistics`
does. A comment on a type or a domain is listed to every role:

| Column | Meaning |
|---|---|
| `object_type` | `TABLE`, `COLUMN`, `CONSTRAINT`, `INDEX`, `TRIGGER`, `FUNCTION`, `PROCEDURE`, `VIEW`, `MATERIALIZED VIEW`, `SCHEMA`, `SEQUENCE`, `TYPE` or `DOMAIN` |
| `object_schema` | the schema the object lives in (`public` for functions, procedures, materialized views, types and domains) |
| `table_name` | the table a column, constraint, index or trigger belongs to (the table itself for a table comment), otherwise `NULL` |
| `object_name` | the object's own name (the column's name for a column comment) |
| `description` | the comment text |

```sql
SELECT object_name, description
FROM   information_schema.nusadb_comments
WHERE  object_type = 'CONSTRAINT' AND table_name = 'orders';
```

---

## Inserting and changing rows

```sql
INSERT INTO customers (email, country) VALUES ('ana@example.com', 'ID')
RETURNING id, joined;

INSERT INTO archive SELECT * FROM orders WHERE total < 10;

INSERT INTO customers (email) VALUES ('ana@example.com')
ON CONFLICT DO NOTHING;

INSERT INTO customers (email, country) VALUES ('ana@example.com', 'SG')
ON CONFLICT (email) DO UPDATE SET country = EXCLUDED.country
WHERE customers.country <> EXCLUDED.country;

-- AS gives the target an alias, which ON CONFLICT and RETURNING then use in place of its name.
INSERT INTO customers AS c (email, country) VALUES ('ana@example.com', 'SG')
ON CONFLICT (email) DO UPDATE SET country = EXCLUDED.country
WHERE c.country <> EXCLUDED.country
RETURNING c.id;

INSERT INTO tickets (id, note) OVERRIDING SYSTEM VALUE VALUES (99, 'imported');
-- without OVERRIDING SYSTEM VALUE, writing to a GENERATED ALWAYS identity column is ERROR 428C9.
-- OVERRIDING USER VALUE is the reverse: on a GENERATED BY DEFAULT column it ignores the supplied
-- value and takes the sequence's instead.

UPDATE customers SET country = DEFAULT WHERE country = '';

UPDATE orders o SET total = total * 1.1
FROM   customers c
WHERE  o.customer = c.id AND c.country = 'ID'
RETURNING id, total;

DELETE FROM orders USING customers c
WHERE  orders.customer = c.id AND c.country = 'XX';

CREATE TABLE stock    (sku TEXT PRIMARY KEY, qty INT);
CREATE TABLE shipment (sku TEXT, qty INT);
INSERT INTO stock    VALUES ('A', 1), ('B', 5), ('C', 2);
INSERT INTO shipment VALUES ('A', 3), ('B', 0), ('D', 7);

MERGE INTO stock t USING shipment s ON t.sku = s.sku
WHEN MATCHED AND s.qty = 0   THEN DELETE
WHEN MATCHED                 THEN UPDATE SET qty = t.qty + s.qty
WHEN NOT MATCHED             THEN INSERT (sku, qty) VALUES (s.sku, s.qty)
WHEN NOT MATCHED BY SOURCE   THEN UPDATE SET qty = 0;

SELECT * FROM stock ORDER BY sku;
--  sku | qty
-- -----+-----
--  A   |   4
--  C   |   0
--  D   |   7

TRUNCATE shipment;
TRUNCATE stock RESTART IDENTITY;
TRUNCATE customers CASCADE;      -- also empties tables that reference it
DROP TABLE shipment;
DROP TABLE stock;
```

`TRUNCATE` of a table that another table references through a foreign key is refused (`0A000`)
unless `CASCADE` is given, whether or not the referencing table holds rows. A table that references
itself may be truncated.

The source of `INSERT ... SELECT` may be a set operation (`INSERT INTO t SELECT ... UNION ALL
SELECT ...`). A bare `NULL` in the select list takes the type of the column it goes into, as in
`VALUES`, so `INSERT INTO t (id, parent) SELECT g, NULL FROM generate_series(1, 3) AS g` works on a
`BIGINT` column. In a set operation a bare `NULL` in one branch takes the other branch's type
(`SELECT NULL UNION ALL SELECT 5` is an integer column). A `NULL` that something else has already
typed is `TEXT`: one inside `CASE` or `COALESCE` with no typed branch, a scalar subquery, the column
of a derived table or CTE, and a set-operation column that is `NULL` in both branches. It goes
wherever a `TEXT` value may be stored, which is a text or vector column: a column of any other
type refuses it with `42804`, as it refuses `SELECT 1, NULL UNION SELECT 2, '2024-02-02'` into a
`DATE` column (the set operation makes both values text). Cast the `NULL` (`NULL::BIGINT`), or the
value (`'2024-02-02'::date`), to give it the column's type.

Every expression of a `SET` list reads the row as it was before the statement changed it, so the
assignments take effect together: `UPDATE t SET a = b, b = a` swaps the two columns, and `SET a =
a + 1, b = a` gives `b` the old `a`. This holds for `UPDATE`, `UPDATE ... FROM`, `ON CONFLICT DO
UPDATE` and `MERGE ... THEN UPDATE`, and what sees the new row (a `BEFORE UPDATE` trigger's `NEW`,
a generated column, a row-level security `WITH CHECK`, the partition the row moves to) sees the
values so computed.

A subquery in the `WHERE` or `SET` of an `UPDATE`, or in the `WHERE` of a `DELETE`, may be
correlated to the row being changed: `UPDATE t SET n = (SELECT max(s.n) FROM s WHERE s.id = t.id)`.
A subquery, correlated or not, and a `FROM` or `USING` source read the tables as they were before
the statement, the target and its partitions or children included. In a statement that also writes
the partitions or children of its target a correlated subquery is refused (`0A000`); name one
partition, or use `FROM` / `USING`. It is not accepted in `MERGE` yet either (`0A000`).

`SET column = DEFAULT` in an `UPDATE` or a `MERGE ... THEN UPDATE` assigns the column's default:
its expression, the next value of its sequence, NULL for a column without one, and for a generated
column (the only value it may be set to) its computed value. Through an auto-updatable view it
assigns NULL, since a view column has no default of its own. It is not accepted in `ON CONFLICT DO
UPDATE` yet (`0A000`).

`UPDATE ... FROM`, `DELETE ... USING` and `MERGE ... USING` take a single named table as the
extra source. `MERGE` into a partitioned table is refused (`0A000`); merge into its partitions.

### Bulk load and export

`COPY` streams rows in one exchange instead of a round trip per row. The only targets are
`STDIN` and `STDOUT`; in the shell the data travels on the command's own standard streams.

```bash
nusadb-cli -c "COPY customers FROM STDIN" < rows.tsv
nusadb-cli -c "COPY customers (email, country) FROM STDIN WITH (FORMAT csv, HEADER)" < rows.csv
nusadb-cli -c "COPY customers FROM STDIN WITH (DELIMITER '|', NULL '')" < rows.psv
nusadb-cli -c "COPY customers TO STDOUT" > out.tsv
nusadb-cli -c "COPY customers (email, country) TO STDOUT WITH (FORMAT csv, HEADER)" > out.csv
nusadb-cli -c "COPY (SELECT email FROM customers WHERE country = 'ID' ORDER BY email) TO STDOUT WITH (FORMAT csv)" > id.csv
nusadb-cli -c "COPY customers TO STDOUT (FORMAT binary)" > customers.bin
nusadb-cli -c "COPY customers FROM STDIN (FORMAT binary)" < customers.bin
```

Options: `FORMAT text | csv | binary`, `DELIMITER 'c'`, `NULL 'string'`, `HEADER`, and for CSV
only `QUOTE 'c'` and `ESCAPE 'c'`. The text format is tab-delimited with `\N` for NULL. The binary
format (also spelled `... FROM STDIN BINARY`) sends each value in its binary wire layout, framed by
length, and takes none of the other options; its stream layout is in the wire protocol
specification, section 12.4. Export takes a table (optionally with a column list) or a `(query)`;
the query form is `TO STDOUT` only and runs like any `SELECT` of the session: with the caller's
privileges and row policies, under its `SET` variables and time zone, and resolving unqualified
names through its `search_path`. Load takes a table only. An unqualified table name, in either
direction, resolves like any other in the session: a temporary table first, then the `search_path`
in order, and the privilege check is on the table it reaches. A load larger than `--copy-max-bytes`
is refused rather than buffered without bound. Columns a load leaves out take their defaults (a
default that calls `nextval` draws one value per row, a `SERIAL` or identity column likewise), and a
load runs as an `INSERT` of the session would: a default or a trigger sees the role it acts as, its
`SET` variables, `search_path`, time zone and block start time. Loading
into a partitioned table sends each row
to its partition, and a row no partition accepts refuses the whole load; loading into a partition
refuses a row outside its bound.

---

## Querying

### The SELECT statement

```text
SELECT [DISTINCT | DISTINCT ON (expr, ...)] projection
FROM   source [JOIN ...] [, lateral_source]
WHERE  predicate
GROUP  BY expr | ROLLUP (...) | CUBE (...) | GROUPING SETS (...)
HAVING predicate
WINDOW name AS (...)
ORDER  BY expr [ASC | DESC] [NULLS FIRST | LAST]
LIMIT  n OFFSET m           -- or: OFFSET m ROWS FETCH FIRST n ROWS ONLY
FOR    UPDATE | SHARE [OF table] [NOWAIT | SKIP LOCKED]
```

The counts of `LIMIT`, `FETCH FIRST` and `OFFSET` are integers written in the statement or
parameters, as in `PREPARE page (BIGINT, BIGINT) AS SELECT ... LIMIT $1 OFFSET $2` or a driver's
`LIMIT $1`. A parameter bound to `NULL` sets no limit (skips no rows), and a negative count is
refused with `2201W` for `LIMIT` and `2201X` for `OFFSET`.

### Joins, subqueries, set operations

```sql
SELECT c.email, count(o.id) AS orders
FROM   customers c
LEFT JOIN orders o ON o.customer = c.id
WHERE  c.country = 'ID'
GROUP BY c.email
HAVING count(o.id) > 2
ORDER BY orders DESC NULLS LAST
LIMIT 10 OFFSET 20;

SELECT id FROM orders WHERE total BETWEEN SYMMETRIC 200 AND 50;  -- bounds in either order
SELECT id, total FROM orders ORDER BY total USING >, id USING <; -- USING < is ASC, USING > is DESC

SELECT DISTINCT ON (customer) customer, total
FROM   orders ORDER BY customer, total DESC;          -- the biggest order per customer

SELECT * FROM customers c
WHERE EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id AND o.total > 500);

SELECT email FROM customers WHERE id IN (SELECT customer FROM orders WHERE total > 100);
SELECT email FROM customers WHERE spend > ALL (SELECT total FROM orders WHERE customer = 2);
SELECT (id, email) IN ((1,'a@x'), (2,'b@x')) AS matched FROM customers;

SELECT email FROM customers WHERE country = 'ID'
UNION      SELECT email FROM customers WHERE spend > 100
EXCEPT     SELECT email FROM customers WHERE email LIKE '%@blocked.example'
INTERSECT  SELECT email FROM customers;

SELECT c.email, o.total
FROM   customers c
CROSS JOIN LATERAL (SELECT total FROM orders WHERE customer = c.id ORDER BY total DESC LIMIT 1) o;

SELECT c.email, n
FROM   customers c
CROSS JOIN LATERAL generate_series(1, c.id::INT) AS n;   -- a set-returning function may correlate

SELECT * FROM (VALUES (1, 'one'), (2, 'two')) AS v(n, word);

CREATE TABLE profiles (id BIGINT, nick TEXT);
SELECT email, nick FROM customers NATURAL JOIN profiles;
SELECT email, nick FROM customers JOIN profiles USING (id);
```

Join types: `INNER`, `LEFT`, `RIGHT`, `FULL`, `CROSS`, `NATURAL`, `LATERAL`, and `USING (...)`.
`USING` and `NATURAL` read each column they join on from both sides, so a role needs `SELECT` on it
in both tables, however the output is used.
Subqueries may be scalar, `IN` / `NOT IN`, `EXISTS`, quantified (`ANY` / `SOME` / `ALL`), correlated,
and used in `FROM` as a derived table. The query of any of them may be a set operation, such as
`x IN (SELECT a FROM t UNION SELECT b FROM u)` or `EXISTS (SELECT 1 INTERSECT SELECT 2)`, with its
own `ORDER BY` and `LIMIT`. A set operation or `VALUES` list does not read the columns of an
enclosing query: `EXISTS (SELECT 1 FROM t WHERE t.a = c.id UNION ...)` is refused with 0A000;
join or filter outside the set operation instead. `IN (subquery)` and a quantified comparison take the same
pairs of types as `=`: integers of any width, an integer against `NUMERIC` or `REAL`, `DATE` against
`TIMESTAMP`, `TEXT` against `VARCHAR`. A pair `=` refuses, such as `INTEGER` against `TEXT`, is
refused with 42804; cast one side. Nothing is a member of an empty set, a `NULL` included: when the subquery or array
holds no value, `IN` and `= ANY` are false and `NOT IN`, `<> ALL` and `> ALL` are true, whatever
the left side is. Against a set that is not empty, a `NULL` on the left gives `NULL`.

### Pattern matching

```sql
SELECT email FROM customers
WHERE  email LIKE '%@example.com'
   OR  email ILIKE 'ANA%'                       -- case-insensitive
   OR  email SIMILAR TO '(ana|budi)@%'
   OR  email ~ '^[a-c]'                         -- regular expression, ~* for case-insensitive
   OR  email LIKE '50\%' ESCAPE '\';
```

### Window functions

```sql
SELECT country, email, spend,
       rank()       OVER w                         AS rk,
       row_number() OVER w                         AS n,
       sum(spend)   OVER (PARTITION BY country)    AS country_total,
       lag(spend)   OVER w                         AS previous,
       avg(spend)   OVER (ORDER BY joined ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS moving
FROM   customers
WINDOW w AS (PARTITION BY country ORDER BY spend DESC);

SELECT country, count(*) AS orders,
       sum(count(*)) OVER () AS total_orders          -- an aggregate may feed a window function
FROM   customers GROUP BY country;
```

Functions: `row_number`, `rank`, `dense_rank`, `ntile`, `cume_dist`, `percent_rank`, `lag`,
`lead`, `first_value`, `last_value`, `nth_value`, and `count` / `sum` / `avg` / `min` / `max`
over a window. Frames support `ROWS`, `RANGE`, `GROUPS` and the `EXCLUDE` clause.

### Common table expressions

```sql
CREATE TABLE staff (id INT, manager INT);
INSERT INTO staff VALUES (1, NULL), (2, 1), (3, 1), (4, 2);

WITH RECURSIVE chain AS (
  SELECT id, manager, 1 AS depth FROM staff WHERE manager IS NULL
  UNION ALL
  SELECT s.id, s.manager, c.depth + 1
  FROM staff s JOIN chain c ON s.manager = c.id
)
SELECT depth, count(*) FROM chain GROUP BY depth ORDER BY depth;
--  depth | count
-- -------+-------
--      1 |     1
--      2 |     2
--      3 |     1

WITH gone AS (
  DELETE FROM staff WHERE id = 4 RETURNING *
)
INSERT INTO profiles SELECT id, 'former staff' FROM gone;
```

A CTE runs according to how many times the query reads it. Read once, it is inlined where it
is read, as if its body were written there. Read more than once, it is computed once and every
reference reads the same rows. A CTE nothing reads does not run, unless it writes, which it does
exactly once. `AS MATERIALIZED` computes a CTE once even when it is read once, and `AS NOT
MATERIALIZED` inlines one read more than once, unless its body calls a volatile built-in function
such as `random()` or `nextval()` (a call of a user-defined function does not count as volatile
here, so such a CTE is inlined and the function runs once per read). A long chain of CTEs, each read once by the next, is inlined while the
queries it nests stay within 64 levels; a CTE past that is computed once and read from there. A
data-modifying statement with `RETURNING` can be used inside `WITH`.

A recursive walk over a graph that may loop uses `CYCLE` to stop instead of running forever:

```sql
CREATE TABLE edge (src INT, dst INT);
INSERT INTO edge VALUES (1,2), (2,3), (3,1);

WITH RECURSIVE walk(id, depth) AS (
  SELECT 1, 0
  UNION ALL
  SELECT e.dst, walk.depth + 1 FROM walk JOIN edge e ON walk.id = e.src
) CYCLE id SET is_cycle USING path
SELECT id, depth, is_cycle FROM walk ORDER BY depth;
--  id | depth | is_cycle
-- ----+-------+---------
--   1 |     0 | false
--   2 |     1 | false
--   3 |     2 | false
--   1 |     3 | true
```

The CTE needs an explicit column list; `CYCLE col SET mark USING path` appends two more columns to
it: `mark` (true on the row that revisits a value) and `path` (the array of visited values), and
recursion stops descending past a marked row. One cycle column only, and the boolean marker form
only.

A recursive term is checked like any other read: it needs `SELECT` on what it reads, gets the rows
the session's row-level security policies allow, and reads a view, a function or a partitioned table
as any query does. Its reference to the CTE itself needs no grant. A name declared in `WITH` belongs
to the text of its statement: it does not replace a table named in a view or in a policy that the
statement reads through.

### Grouping sets and aggregates with filters

```sql
SELECT country, date_trunc('month', joined) AS month, count(*)
FROM   customers
GROUP BY GROUPING SETS ((country), month, ());

SELECT country, count(*) FROM customers GROUP BY ROLLUP (country);

SELECT count(*) FILTER (WHERE spend > 100)             AS big,
       count(DISTINCT country)                          AS countries,
       string_agg(email, ',' ORDER BY email)            AS list,
       percentile_cont(0.5) WITHIN GROUP (ORDER BY spend) AS median,
       mode() WITHIN GROUP (ORDER BY country)           AS commonest,
       rank(500) WITHIN GROUP (ORDER BY spend)          AS where_500_would_rank
FROM   customers;
```

A `GROUP BY` key, in a plain list, `GROUPING SETS`, `ROLLUP` or `CUBE`, may be a position
(`GROUP BY 1`), an expression, or the name of an output column: its alias, or the name an item
without one reports (`lower(email)` reports `lower`). A column of the `FROM` clause of the same name
wins over an output column, and a name inside an expression (`GROUP BY month + 1`) is never an
output column; two output columns of the name with different expressions are ambiguous (`42702`).
A position or output column that is a constant is refused, as grouping by a constant groups
nothing. `DISTINCT ON` reads an output column's name first, as `ORDER BY` does. `HAVING` and
`WHERE` read only the columns of the `FROM` clause.

### Set-returning functions

A function that returns rows can be used in `FROM`, optionally with `WITH ORDINALITY`.

```sql
SELECT d::DATE FROM generate_series(DATE '2026-01-01', DATE '2026-01-07', INTERVAL '1 day') AS d;
SELECT n FROM generate_series(1, 5) AS n;
SELECT word FROM regexp_split_to_table('a b  c', '\s+') AS word;
SELECT part, i FROM string_to_table('x,y,z', ',') WITH ORDINALITY AS t(part, i);
SELECT unnest(ARRAY[30, 10, 20]) AS v ORDER BY v DESC;   -- the sort runs on the expanded rows
```

### Reading a plan (`EXPLAIN`)

```sql
EXPLAIN SELECT c.email, sum(o.total)
FROM   customers c JOIN orders o ON o.customer = c.id
WHERE  c.country = 'ID'
GROUP BY c.email;

EXPLAIN ANALYZE SELECT * FROM orders WHERE total > 100;   -- runs it, reports actual rows and time
EXPLAIN VERBOSE SELECT id FROM orders;                    -- adds each node's output columns
EXPLAIN (FORMAT JSON) SELECT id FROM orders;              -- one JSON document
```

The plan is an indented tree, one node per line:

```text
Project (2 column(s))
  GroupAggregate (1 key(s), 1 aggregate(s))
    HashJoin (Inner, 1 key(s))
      Filter
        SeqScan: customers
      SeqScan: orders
```

With `ANALYZE`, each node also reports what happened:

```text
Project (4 column(s)) (est. rows=4 cost=4.8) (actual rows=2)
  Filter (est. rows=4 cost=4.4) (actual rows=2)
    SeqScan: orders (est. rows=4 cost=4.0) (actual rows=4)
Execution: actual rows=2, total time=0.034 ms
```

`est. rows` and `cost` come from statistics, so they appear once the table has been analyzed (by
hand or by the background worker). Node names include `SeqScan`, `IndexScan`, `Filter`, `Sort`,
`HashJoin`, `NestedLoopJoin`, `GroupAggregate`, `Limit`, `Window` and `VectorKnn`; a vector query
that cannot use an HNSW index says so (`exact scan, no HNSW index for vector_l2_ops`).

A subquery in the select list or the `WHERE` shows under the node that evaluates it, as `SubPlan
(once)` when it reads nothing of the outer row and `SubPlan (for each outer row)` when it does. A
subquery of the second kind is planned again for each outer row with that row's values in its own
`WHERE`, so a comparison of an indexed column with an outer column (`=`, `<`, `<=`, `>`, `>=`,
`BETWEEN`, `IN (...)`) reads the matching rows through the index instead of the whole table:

```text
Project (2 column(s))
  SubPlan (for each outer row)
    Project (1 column(s))
      ScalarAggregate (1 aggregate(s))
        Filter
          IndexScan: orders using orders_customer
  SeqScan: customers
```

The plan shown is the one for a typical outer row; statistics can choose a full read of the inner
table for an outer value that matches most of it.

A plain `UPDATE` or `DELETE` (with no `FROM` or `USING`) shows under its node how it finds the rows
it changes. When its `WHERE` gives whole keys of a unique index, the rows are looked up in that
index: one key (`id = 5`), a list of up to 256 keys (`id IN (5, 7, 9)`, `id = ANY (ARRAY[5, 7])`,
shown as `(3 keys)`), or the keys an uncorrelated subquery returns (`id IN (SELECT ...)`, shown as
`(keys from a subquery)`; the subquery runs once, before the rows are found, and more than 256
keys are read with a full scan). Otherwise it reads through the index a `SELECT` with the same
`WHERE` would use, over the plain columns of the table: a range (`ts >= 500 AND ts < 600`), the
leading columns of a composite key (`tenant = 1 AND ts < 600` over `(tenant, ts)`), or a list of
keys of an index that is not unique. Constants are taken as described under [Indexes](#indexes):
`id = 5::bigint`, a quoted `uuid` and `lower('A')` find the key as in a `SELECT`. The whole `WHERE`
is still tested on each row found, and the rows are changed in the order a full scan would meet
them, so row triggers and `RETURNING` see them in the same order either way. Under `SERIALIZABLE`
only the unique-key lookups above are used, and any other `WHERE` reads the table in full, which
is what lets a concurrent insert into the range be caught. When no index serves the `WHERE`, the
table is read in full (`SeqScan`):

```text
Update big (1 assignment(s), filtered)
  IndexScan: big using big_pkey (keys from a subquery)
  SubPlan (once)
    Project (1 column(s))
      SeqScan: small (project 1/3 cols)
```

```text
Delete from events (filtered)
  IndexScan: events using events_tenant_ts
```

---

## Full-text search

Text is turned into a `tsvector` (a sorted list of lexemes with positions) and matched against a
`tsquery` with `@@`. Three configurations exist: `simple` lower-cases words; `english` (the default)
also removes stop words and stems; and `indonesian` removes Indonesian stop words and applies a
dictionary-free, rule-based Indonesian stemmer, so inflected forms of one root match each other
(`membaca`, `dibaca`, `bacaan` all reduce to `baca`). Being dictionary-free, the Indonesian stemmer
cannot always recover a root that was formed by consonant elision (`memakan`) or one that merely
looks affixed (`sekolah`); it reduces such words consistently regardless, which keeps matching sound.

```sql
CREATE TABLE articles (id INT PRIMARY KEY, body TEXT);
INSERT INTO articles VALUES
  (1, 'The quick brown fox jumps over the lazy dog'),
  (2, 'A slow red fox');

SELECT to_tsvector('simple', 'The quick brown fox');
-- 'brown':3 'fox':4 'quick':2 'the':1

SELECT to_tsvector('english', 'The quick brown foxes');
-- 'brown':3 'fox':4 'quick':2

SELECT id FROM articles
WHERE  to_tsvector('english', body) @@ to_tsquery('english', 'quick & fox');
--  id
-- ----
--   1

SELECT id, ts_rank(to_tsvector(body), plainto_tsquery('red fox')) AS score
FROM   articles
WHERE  to_tsvector(body) @@ plainto_tsquery('red fox')
ORDER  BY score DESC;
```

Query operators: `&` and, `|` or, `!` not, `<->` / `<N>` phrase (followed-by at exactly N
positions), with parentheses. `to_tsquery` takes that syntax; `plainto_tsquery` takes plain words
and ANDs them; `phraseto_tsquery` takes plain words and chains them into a phrase whose distances
mirror the word positions (`phraseto_tsquery('the cat and the rat')` is `'cat' <3> 'rat'`).
`tsquery_phrase(a, b [, distance])` and `a <-> b` join two queries into a phrase. Phrase matching
is position-accurate: `to_tsvector('a b c') @@ 'a <2> c'` holds, `'a <-> c'` does not, and a
`strip()`-ed vector never matches a phrase. Ranking: `ts_rank`, `ts_rank_cd`, each a `REAL` that
compares and computes with integers and numerics like any `REAL` (`ts_rank(v, q) > 0`,
`ORDER BY ts_rank(v, q) * 2`). Both take `([weights,] vector, query [, normalization])`: `weights`
is an array `{D, C, B, A}` of the weight of each class (default `{0.1, 0.2, 0.4, 1.0}`; a negative
element keeps its class's default, fewer than four elements is `2202E`, a `NULL` among them
`22004`, a weight above 1 `22023`), and `normalization` is the bit mask that divides the rank by
the document's length (1: log of the length plus one, 2: the length), by the mean distance between
covers (4, `ts_rank_cd` only), by the number of unique words (8) or by the base-2 log of that
number plus one (16), and 32 maps the rank to `rank / (rank + 1)`. For a query with `!`, the
words the query excludes count for nothing: `ts_rank` ranks the document by the query's other
words, and `ts_rank_cd` counts only the stretches of the document that hold the wanted words and
none of the excluded ones.
`setweight(vector, 'A')` marks lexemes, `strip(vector)` drops positions. Other configurations
and prefix matching are refused with a clear error rather than approximated.
For hybrid search over a vector index and a text match, `rrf_score(rank [, k])` fuses two rankings.

---

## Routines and triggers

### Functions

A function is `LANGUAGE SQL` (the default) or NusaScript (`LANGUAGE nusascript`; `plpgsql` is
accepted as an alias). A SQL body is a `SELECT` of a single expression without `FROM`. A body that
is the expression alone, `SELECT <expression>`, is inlined at each call site (a `STRICT` function's
call may run per row instead, see below). A body may also have `WHERE`, `GROUP BY`, `HAVING`,
`ORDER BY`, `LIMIT`, `FETCH FIRST`, `OFFSET`, `DISTINCT` and a `WITH` clause, and its expression may
aggregate, compute over a window or return a set; such a body is a query, and each call runs all
of it (see [SQL function bodies that are queries](#sql-function-bodies-that-are-queries)). A
NusaScript body
is a `BEGIN ... END` block whose `RETURN <expr>` produces the value, coerced to the declared
`RETURNS` type; it may run several statements, branch, loop, and
recurse. In an expression the result behaves as a column of that type would: a `REAL` result
meets an integer (`f() > 0`), a `CHAR(n)` result a text literal. Parameters are available by name and as `$1..$n`.

In a SQL body a parameter is read wherever it is named, also inside the body's subqueries, common
table expressions and derived tables, at any depth. Inside one of those, a column of a table the
body reads wins over a parameter of the same name, as a sort, grouping or `DISTINCT ON` key and
as an output name too. To read the parameter there, write it as `$n` or qualify it with the
function's name (`granted.owner` in a function `granted(owner TEXT)`). A table or an alias with
the function's name that is in scope there wins over the parameter, as a column does.
`CREATE FUNCTION` raises a notice for each parameter a column takes the place of in this way.

The body reads nothing else of where it is called. A name that is neither a parameter nor a
column of a table the body names is refused with `42703` when the function is called, also when
the query calling it has a column of that name, and a table the body names is the table of the
database even when the query calling it has a common table expression of that name, recursive
or not. An argument is read where the call is. When the body reads a parameter inside a subquery
and its argument is more than a value read there (an aggregate such as `max(v)`, a window
function, a subquery, a call of a volatile function such as `random()`, or of a user-defined
function other than a SQL function inlined as such a value), the argument is computed once,
where the call is, and the body runs over its value: `f(count(*))` counts the caller's rows, and
`f(random())` is one value for the whole call.

After `RETURNS`, in any order with `LANGUAGE` and `AS`, a function may declare:

- `IMMUTABLE`, `STABLE` or `VOLATILE` (the default): how far its result may change for the same
  arguments. It is recorded with the function and decides where the function may be called (see
  [Volatility](#volatility)). It is not checked against the body.
- `STRICT`, also written `RETURNS NULL ON NULL INPUT`: a call with a `NULL` argument returns `NULL`
  without running the body. `CALLED ON NULL INPUT`, the default, runs the body for any arguments.
  How a `STRICT` SQL function's call runs is described below.
- `SECURITY INVOKER` (also `EXTERNAL SECURITY INVOKER`), `NOT LEAKPROOF` and `PARALLEL SAFE`,
  `RESTRICTED` or `UNSAFE`: accepted with no effect, since a function always runs with the rights
  of its caller, is never treated as leakproof, and a statement does not run in parallel workers.
- `SECURITY DEFINER` and `LEAKPROOF` are not accepted (`0A000`).

A SQL function's call is inlined: the body takes its place, with each argument expression where
the body reads the parameter, and the value has the type of the body's expression (the declared
`RETURNS` type is not applied). A function that is not `STRICT` is always inlined, so an argument
whose parameter the body reads twice is evaluated twice: with a body `SELECT x + x`,
`f(nextval('s'))` takes two values of the sequence. A `STRICT` function also tests each argument
for `NULL`, so its call is inlined only when every argument is safe to evaluate more than once. A
call with an argument that may give another value each time or runs a query (`nextval('s')`,
`random()`, a call of a user function, a subquery) instead evaluates each argument once, returns
`NULL` if one is `NULL`, and then runs the body over the values as a small statement of its own,
once for each row. The body's names resolve as in the inlined call with one difference: a name
that is neither a parameter nor a column of a table the body reads fails with `42703`, where the
inlined call would read the caller's column of that name. Such a call is slower,
about as slow as running that statement for each row, and its value is converted to the declared
`RETURNS` type, so a value that does not fit fails (`22003` for a `SMALLINT` result too large)
where the inlined call would return it. To have such an argument evaluated once, declare the
function `STRICT` when a `NULL` result for a `NULL` argument suits it.

Each kind of attribute may be given once: a second one, or two that contradict each other such as
`CALLED ON NULL INPUT STRICT`, is `42601`. A function made by an earlier release reads as
`VOLATILE` and `CALLED ON NULL INPUT`, and an earlier release ignores the attributes of a function
this one made.

```sql
CREATE FUNCTION with_tax(amount NUMERIC) RETURNS NUMERIC
LANGUAGE SQL AS 'SELECT $1 * 1.11';

CREATE OR REPLACE FUNCTION greet(name TEXT) RETURNS TEXT AS $$ SELECT 'hello, ' || $1 $$;

CREATE FUNCTION norm(t TEXT) RETURNS TEXT LANGUAGE SQL IMMUTABLE STRICT AS 'SELECT lower(trim($1))';

CREATE FUNCTION fact(n INT) RETURNS INT LANGUAGE plpgsql AS $$
BEGIN
  IF n <= 1 THEN
    RETURN 1;
  END IF;
  RETURN n * fact(n - 1);
END
$$;

SELECT with_tax(100), greet('ana'), fact(5);
--  with_tax | greet      | fact
-- ----------+------------+------
--    111.00 | hello, ana |  120

DROP FUNCTION greet;          -- by name, without a parameter list
DROP FUNCTION IF EXISTS with_tax(NUMERIC), fact(INT);   -- with the parameter types, a list
```

A function or procedure lives in a schema: `CREATE FUNCTION app.f() ...` makes it there, an
unqualified name makes it in the current schema (the first of `search_path`), and creating one
needs `CREATE` on the schema (`42501`). A call names it as `app.f()` / `CALL app.p()`, or
unqualified, which takes the routine of the first schema of `search_path` that has one of the name
(a temporary schema is never searched for a routine). Calling one needs `USAGE` on its schema
(every role has it on `public`) and `EXECUTE` on the routine, which every role holds until it is
revoked from `PUBLIC`; a call in a stored definition needs `EXECUTE` only (see below):

```sql
REVOKE EXECUTE ON FUNCTION app.f() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION app.f() TO reporting;
GRANT EXECUTE ON PROCEDURE app.p TO reporting;
```

A name holds one routine per schema: there is no overloading by parameter types, so `CREATE
FUNCTION` of a name the schema already has a function of is refused (`42723`) unless it is
`CREATE OR REPLACE`. Only the owner (or a superuser) replaces or drops a routine. `DROP FUNCTION` /
`DROP PROCEDURE` take a list, each entry with or without its schema and its parameter types
(`IF EXISTS`, `CASCADE`, `RESTRICT`). Listed types must be the routine's input parameters' types
(for a procedure they may instead be every parameter's, `OUT` ones too, in order), else the routine
is not found (`42883`). A listed type names a parameter whatever its length, precision or scale:
`varchar` names a `VARCHAR(10)` parameter, `numeric` a `NUMERIC(10,2)` one, and `char`, `bpchar` or
`character(7)` a `CHAR(3)` one; `text` names a `TEXT` parameter only. `ALTER FUNCTION` / `ALTER
PROCEDURE`, `GRANT` / `REVOKE ... ON FUNCTION | PROCEDURE` and `COMMENT ON FUNCTION | PROCEDURE`
name a routine the same way, with or without its schema.

A function cannot be dropped (`2BP01`, `CASCADE` included) while a stored definition calls it: a
view, a materialized view, a row-level security policy, a trigger (its `WHEN` condition or its
function), a column default, or a table or domain `CHECK` (an index key, an index predicate and
a generated column may not call a user-defined function, see [Volatility](#volatility)). When such
a definition is made or replaced, the engine analyzes its text
and records each function the analysis resolves in the catalog `nusadb_dependencies`; the refusal
names every definition that calls the function. Drop or change what calls it first. A trigger
whose `WHEN` names a function that does not exist, in a database an earlier release wrote, keeps
working as it did (it fails while the function is missing); the server log names it once, as the
database opens, and the functions its `WHEN` calls are recorded, and held, as soon as it analyzes,
which is checked again whenever a function is created. The same holds for a view, a materialized
view or a policy in such a database that names a function that does not exist. The server logs that
line at the `warn` level, which it prints when `RUST_LOG` enables it: the image sets
`RUST_LOG=info`, and a server started without `RUST_LOG` prints errors only. The body of a
function or procedure holds nothing: dropping a function a routine's body calls is not refused, and
the body fails when it runs (`42883`). `DROP SCHEMA`
refuses a schema that holds routines (`2BP01`) and `CASCADE` drops them with it, under the same
rule (what the schema drops with them holds nothing). An unqualified `CREATE FUNCTION` / `CREATE
PROCEDURE` whose current schema the role holds no `USAGE` on is refused (`3F000`, no schema
selected to create in).

A routine's body resolves its unqualified names as they were when the routine was made, wherever it
is called from and whoever calls it. `CREATE FUNCTION` and `CREATE PROCEDURE` keep with the routine
the schemas of the `search_path` in force, with `"$user"` read for the role making it, leaving out a
temporary schema and any schema that does not exist then. `"$user"` names the schema called after
that role only when the role, or a superuser, owns it: a role with `CREATEDB` may make a schema of
any free name, so one called after another role is left out of the record. The body is also analyzed
then, every clause of a SQL function's body, each statement of a NusaScript body or of a procedure,
and each expression a NusaScript body evaluates, and each unqualified table, view, sequence (the
name a `nextval`, `currval` or `setval` literal gives), function and type it resolves is bound to
the schema it was found in, `public` included. A parameter, a variable a body declares, a loop
variable, a `SELECT ... INTO` target, a field of `NEW`, `OLD` or of a record variable, and the
variables of a trigger function (`TG_OP` and the rest) are read as values there, as they are when
the routine runs, and every table and view a statement names is looked up, in each subquery and
after a name the analysis could not resolve as well, so no table name of the body is left unbound
because something before it was not understood. A table the body finds in the session's temporary
schema is not bound: that schema's name is another session's once this one ends. When the routine
runs, a bound name means that schema's object and nothing else: if the object has been dropped
since, the call fails, naming the routine (`table app.gate bound by function allowed() when it was
created no longer exists`, `42P01` for a table or view, `42883` for a function, `42704` for a type),
and another schema's object of the name never stands in for it. A name that named nothing when the
routine was made is looked up in the kept schemas, in order, at each call, and read as described
below. The `search_path` of the calling session plays no part. Its temporary tables and sequences
are looked in after the kept schemas when the session calls the routine itself: a procedure a `CALL`
runs, a function a statement of the session calls directly, and a routine such a body calls in turn.
Such a body works with a scratch table as the session would, whether it drops and makes it on each
call, makes it with `CREATE TEMP TABLE IF NOT EXISTS` and empties it, shares its name with another
function, or reads one the function that called it made. A function that runs for another role is
protected instead: one a row-level security policy calls, one a view calls (a materialized view as
it is refreshed included, and the filter and `WITH CHECK OPTION` of a view a statement inserts,
updates or deletes through), a trigger's action or `WHEN` and anything a function called there calls
in turn, also when the statement that reaches the policy or the view is itself inside a body the
session called directly. Such a body reads only a temporary table the same call made with `CREATE
TEMP TABLE`, and a temporary table of a caller that runs as the function's owner or as a superuser:
a `CREATE TEMP TABLE IF NOT EXISTS` that finds the table already there makes nothing, so the call
does not read it (`42P01`), and a `DROP TABLE` of a bare name drops only a table the call made,
never the caller's. The statement `CREATE TRIGGER` keeps as a trigger's action reads no temporary
table at all. Without this, a caller's temporary table could decide what a policy or a view returns
to that caller. A temporary table never hides an object the kept schemas hold. A routine is never
looked up in a temporary schema, and neither is a type, which no temporary schema holds.

A routine may be made before the objects its body reads, as a dump that writes functions before
tables. `CREATE` then raises a `NOTICE` naming each table, view, sequence, function or type the body
reads that does not exist yet (`function report() reads table totals, not found yet: ...`). Such a
name, unqualified or written with its schema, is looked up at each call, and the object found is
read only when it is one the routine's owner can vouch for: one its owner (the owner of the
trigger's table, for a trigger action) or a superuser owns. Who owns the schema it is in does not
count, since a schema's owner may have let other roles create there or been given a schema holding
their objects. A name in a schema another role made or was given since the routine was made is
refused first, with `42P01`, as described below. Any other object is refused: the call fails with
`42501`, naming the routine and the object (`function report() reads table public.totals, which
mallory owns; ...`), since whoever makes an object of that name, in `public` say, where every role
may create by default, would otherwise decide what the body reads for every caller. The same holds
when such a role makes its object first: the routine's owner can no longer make one of the name
there, and every call is refused until that object is dropped, or the routine is replaced once the
object it should read exists. This covers a sequence named in the text of a `nextval`, `currval` or
`setval` call, with its schema (`'app.ids'`, `'"app"."ids"'`) or without, as it does a table: one
found when the routine is made is recorded and holds up its `DROP`, and one found only by a call is
read only when the routine's owner, a superuser or the role calling the routine owns it. A name the
body builds from its own literals (`'app.' || 'ids'`, `lower('APP.IDS')`, `('app.' ||
'ids')::regclass`) is bound and recorded as a literal would be, in a SQL function as in a NusaScript
body. Any other name a `nextval`, `currval` or `setval` call is given while a routine body runs,
however it was produced (a parameter, a variable, a value read from a table, `concat()` or
`format()`), is the routine's to resolve too: one without a schema is looked up in the routine's
path, never the caller's `search_path`, and the sequence found is read only when the routine's owner
(the owner of the table, for a trigger action), a superuser or the role calling the routine owns it,
else the call fails with `42501`. A caller that hands a routine the name of its own sequence gets
nothing it could not get by calling `nextval` itself, while a third role's sequence is refused. This
holds for a SQL function whose body is inlined into the calling statement, wherever the call is
reached from (a statement, a trigger's `WHEN`, a NusaScript function or a trigger function): every
sequence call of the body is judged by the function's own record, never by the routine or trigger it
was reached from, so a helper of another role reading the sequence of its own schema works for every
caller, as it does when it is not inlined. It holds too for a sequence name a view or a row-level
security policy computes, or names as a literal, with its schema or without, that no sequence had
when the view or policy was made, which is held to the owner of the view or of the policy's table:
a sequence made under the name later is read only when that owner, a superuser or the role reading
owns it, also in a schema the owner named but another role owns. A view or a policy keeps no path,
so a name without a schema means the default schema's sequence. The condition of a
trigger's `WHEN` is held the same way, to the owner of the trigger's table (see Triggers). A call in
an inlined body that names its sequence by a literal runs where the same call written in the
statement would, once, before the rows are read, and is refused where that call is (`0A000`, in a
query over a table, say). Any other such call in an inlined body, a view or a policy runs once for
each row that reaches it, as a call of a NusaScript function does, also in a query over a table. The
default of a column the body writes, a `SERIAL` or identity column's included, is the table's text,
not the routine's: it resolves as the writer's own statement would, without these checks. A call
writes nothing about what it found, so it adds nothing to its caller's transaction (a `SERIALIZABLE`
one commits as if the routine had been made after the object), and nothing found by a call holds up
a `DROP` or is read on trust later: once the object is dropped, the next call looks the name up
again. A function that a row-level security policy, or a view running with its owner's rights, calls
should still qualify every name it reads (`app.gate`), and the role making it should leave out of
the path in force any schema it does not trust others not to create in. A `DROP` refuses only for an
object a routine's record binds or records as reached; a name the record binds to nothing leaves the
drop free. A body cannot pick a schema at run time: there is no statement built from text in a body,
so a routine meant to work on each tenant's schema is made once per schema, under that schema's
path, or the work is done by a view per tenant, a plain statement or a `DO` block, which resolve
through the session's path. Inside a body, `current_schema()` reports the first kept schema, where
an unqualified `CREATE` in the body creates, and `current_setting('search_path')` reports the kept
schemas, not the caller's path.

That holds for the body of a function a statement calls directly or through a view (one that runs
with its owner's rights included), a materialized view as it is refreshed or kept up to date, a
row-level security policy (its `USING` and its `WITH CHECK`) or a trigger's `WHEN`; for a trigger
function, whoever's write fires it; for a procedure a `CALL` runs; for prepared statements and
statements run again in a session alike; and for every routine a body calls in turn, each by its own
record. A column default and a `CHECK` constraint cannot call a user function (`42883` when a row is
written), so no routine runs there. An unqualified `CREATE` in a procedure's or a NusaScript body
creates in the first kept schema. A name the body qualifies (`app.helper(v)`) means that schema's
object, as anywhere. A sequence name a NusaScript body or a procedure computes as it runs
(`nextval(seq_name)`) is looked up in the kept schemas too; one a SQL function's body computes is
looked up through the path of the session that calls it, so qualify such a name.

A trigger's action statement (an `INSERT`, `UPDATE`, `DELETE` or `SELECT` rather than `EXECUTE
FUNCTION`) runs for whoever writes the table, and resolves its names the same way, by a record
`CREATE TRIGGER` keeps: the schemas of the `search_path` in force, read as for a routine, and the
schema each unqualified table, view, sequence, function and type of the statement was found in then,
outside a temporary schema, with `NEW` and `OLD` standing for rows of nulls. A writer's path, own
schema and temporary tables never decide what the action writes: a trigger that writes `audit` keeps
writing the `audit` it was made over, and once that table is dropped the write that fires the
trigger fails (`42P01`). A trigger whose action reads a table or view that does not exist when it is
made reads the one each firing finds, as a routine does, when the owner of the trigger's table or a
superuser owns it. An
`INSTEAD OF` trigger's action is bound the same way, with `NEW` and `OLD` standing for rows of the
view's columns. `CREATE OR REPLACE TRIGGER` keeps the path in force then
and binds the statement again. A trigger an earlier release made keeps no record: its action
resolves its names as if made under the default path, `"$user", public`, with the owner of the
trigger's table as `"$user"` (the schema of that name counts only when the owner, or a superuser,
owns it). The function a trigger runs is the one `EXECUTE FUNCTION` named when the trigger was
created, and its body resolves its names by the function's record.

A routine and a trigger's action also keep, for each schema they name (on the kept path, in a
binding, or qualified in the text), the role that owned it when they were made. A schema is the same
one later only while it is owned by that role, by the routine's owner (the owner of the trigger's
table, for a trigger), or by a superuser. A schema dropped and made again under the name by another
role, or given to another role with `ALTER SCHEMA ... OWNER TO`, is not: it leaves the kept path, a
name bound to it is not found there, and a qualified name of it finds nothing, so the body never
reads or writes what that role put there. A call that needs it fails with `42P01`, naming the
schema. `CREATE OR REPLACE`, or `ALTER FUNCTION ... OWNER TO` / `ALTER PROCEDURE ... OWNER TO`,
notes the owners as they are then, which is the way to keep a routine working after a schema it
reads changes hands. Renaming the role that owns the schema (`ALTER ROLE ... RENAME TO`) changes
no hands: the routines and triggers that noted it note its new name, and keep reading the schema,
while a new role given the old name is another role. A schema that did not exist when the routine
or trigger was made counts only while its owner (the table's owner, for a trigger) or a superuser
owns it, so one another role makes later under the name is passed over.

#### Routines and triggers an earlier release made

An earlier release kept no record of what a routine's body or a trigger's action reads. The first
time this release opens such a database as a primary, before any session, it reads each of them as
it was made: under the `search_path` an earlier release gave it (`"$user", public` for the routine's
owner, or for the owner of the trigger's table), recording the objects its names find and the
owners of the schemas they name, as `CREATE` does now. From then on it behaves like a routine or
trigger made by this release, so one that reads a schema of another role keeps working while that
role owns it.

A trigger's `WHEN` condition is given its record the same way: the owners of the schemas it names,
so a condition calling a function or reading a sequence of another role's schema keeps working for
every writer while that role owns the schema. A sequence the condition names without a schema,
which an earlier release looked up through the `search_path` of the role writing the table, is
bound to the sequence of that name in the table's schema, else in the default schema, the way an
earlier release reads a column default's, and the condition is stored naming it with its schema
(`nextval('aseq')` becomes `nextval('app.aseq')`). Each one bound outside the default schema is
logged at `WARN` as the database opens, naming the trigger, and so is each found in neither schema,
which is left as written and reads the default schema's sequence of the name once one exists. A
function or procedure made by an earlier release whose body names a sequence without a schema that
its path does not find reads the sequence of that name in the routine's own schema, when there is
one, and the open logs a `WARN` line naming the routine and the sequence.

What the names of a routine or trigger find at that moment is trusted and bound, as for one made
now, whoever owns it: the upgrade keeps every routine reading what it read before. A name that
finds nothing then, such as one of a table dropped before the upgrade, is looked up at each call,
which reads the object found only when the routine's owner (the owner of the trigger's table, for a
trigger) or a superuser owns it, whoever owns its schema, and is refused with `42501` otherwise, as
for a routine made now. A routine or trigger whose text cannot be read as SQL is left frozen: each
call or firing fails with `42601`, naming it. Frozen routines and triggers are logged at `WARN` as
the database opens and listed in `information_schema.nusadb_frozen_routines` (`routine_schema`,
`routine_name`, `routine_type` of `FUNCTION`, `PROCEDURE` or `TRIGGER`, `table_name` for a trigger,
and `reason`); a superuser sees every row, any other role the routines it owns and the triggers of
its tables. `CREATE OR REPLACE` (`CREATE OR REPLACE TRIGGER` for a trigger), or
`ALTER FUNCTION ... OWNER TO` / `ALTER PROCEDURE ... OWNER TO`, records the routine again as it is
then and lets it go.

An unqualified name that resolves at the upgrade to an object that neither the routine's owner (the
owner of the trigger's table, for a trigger) nor a superuser owns, in whatever schema, is bound all
the same, since a routine reading another role's table by design is common. Such an object may also
have been made under the name by another role before the upgrade, so that every caller reads it;
that cannot be told apart from a table made for the routine, and it is not refused. These routines
and triggers are listed for review in `information_schema.nusadb_routine_foreign_reads`
(`routine_catalog`, `routine_schema`, `routine_name`, `routine_type`, `table_name` for a trigger,
and `reads`, naming the objects, such as `table public.cfg`), visible as `nusadb_frozen_routines`
is, and the open logs one `WARN` line counting them. The sequence a routine body is bound to in the
routine's own schema, and the one a trigger's `WHEN` is bound to in the table's schema or the
default schema, are listed the same way when another role made it (a `TRIGGER` row of a condition
names `sequence app.ids`), and the `WARN` line logged for that binding names the role that owns the
sequence. Review each one: if it should read another object, replace it under the path it is meant
to use, which records it again and takes it off the list. A name the body writes with its schema
(`app2.items`) is not listed: as for a routine made now, the object it finds when the record is made
is recorded and read as it is, whoever owns it. The record is kept in a column the release before
this one does not read, so the data format does not change, and a second open finds nothing more to
do.

A standby does not do this itself: it takes the records from the primary through the log, so upgrade
the primary first. Until a routine or trigger an earlier release made has its record, on a standby
or under `--skip-upgrade-checks` (see the [deployment guide](deployment.md#upgrades)), each call or
firing of it fails with `55000`.

A `DO` block is the session's own text and runs with the session's rights, so it resolves its
names through the session's `search_path` and its temporary tables first, as a statement does,
except that a `DO` block run from a routine's body resolves them as that body does.

`CREATE OR REPLACE FUNCTION` and `CREATE OR REPLACE PROCEDURE` keep the path in force then and bind
the body again. `ALTER FUNCTION ... OWNER TO` and `ALTER PROCEDURE ... OWNER TO` bind the body
again through the path the routine keeps, to what its names resolve to at that time. A routine an
earlier release made is given its record the first time this release opens the database, as
described above, under the default path, `"$user", public`, with the routine's owner as
`"$user"`; here too the schema called after the owner counts only when the owner, or a superuser,
owns it.

A stored definition keeps calling the function it resolved when it was made: a later `search_path`
(another role's schema put in front, say), or a function of the name made since in a schema ahead
of it, does not change which function it calls. That holds for a view and a policy as they are
read, a trigger's `WHEN` as the trigger fires, and a materialized view's body at every `REFRESH`
and as it is kept up to date incrementally: a function the text calls by its name alone is the one
the `search_path` of the session making it found. In a definition an earlier release made, a
function called by its name alone is the default schema's. These are the definition's own calls:
the body of a function it calls resolves its names by the function's own record, as above.
A call in a stored definition needs `EXECUTE` on
the function for the role whose statement reads the definition (the reader of a view or of a table
with a policy, the writer a trigger fires for, the owner refreshing a materialized view) and no
`USAGE` on the function's schema, which only a call a statement writes needs, to look the name up.

A NusaScript function whose body ends without reaching a `RETURN <value>` fails with `2F005`. A
function may call itself, directly or through other functions, triggers and views, as deep as the
stack its statement runs on holds; a recursion that goes deeper is refused with `54001` (stack
depth limit exceeded), and the session goes on. A SQL function cannot call itself: a call of one
inside its own body or its own argument, directly or through other SQL functions (`f(f(1))`
included), is refused with `54000`, whether the call is inlined or evaluates its arguments first
(see [Functions](#functions)). Expanding deeply nested SQL function calls can take long. A
statement stops at its statement timeout or on a cancel request also while its calls are being
expanded, when it is sent as a simple query and in the execute step of the extended protocol. The
describe step of the extended protocol, which drivers send before running a statement with
parameters, is stopped by neither, nor by closing the connection: the expansion keeps one server
thread busy until it ends, without slowing other sessions. An earlier release stopped the expansion
in neither protocol.

#### SQL function bodies that are queries

A SQL function whose body is more than `SELECT <expression>` is never inlined. Each call evaluates
its arguments once, then runs the whole body with their values in place of the parameters, as a
scalar subquery: no row gives `NULL`, one row gives its value converted to the declared `RETURNS`
type, and more than one row is `21000`. A call runs once for each row it is called for, wherever it
is: the select list, `WHERE`, `GROUP BY`, `RETURNING`, a view, a policy or an aggregate's argument.

```sql
CREATE FUNCTION may_read() RETURNS BOOLEAN AS $$
  SELECT true WHERE EXISTS (SELECT 1 FROM grants WHERE who = current_user)
$$;
SELECT may_read();     -- NULL while grants holds no row for the caller

CREATE FUNCTION positive(x INT) RETURNS INT AS $$ SELECT x WHERE x > 0 $$;
SELECT positive(5), positive(-5);   -- 5, NULL

CREATE FUNCTION top_of(n INT) RETURNS INT AS $$
  SELECT generate_series(1, n) ORDER BY 1 DESC LIMIT 1
$$;
SELECT top_of(4);      -- 4
```

`SELECT 1 LIMIT 0` and `SELECT 1 OFFSET 1` are `NULL`, `SELECT x GROUP BY x HAVING x > 1` is `NULL`
for `x = 1`, and an aggregate computes over the call's one row: a body `SELECT sum(x)` returns `x`,
and `SELECT count(*) WHERE false` returns `0`. A `STRICT` function still returns `NULL` for a `NULL`
argument without running the body. The parameters are replaced in all of the body, by name and as
`$1..$n`, as described for every SQL body above. A parameter that is a whole key of `ORDER BY`,
`GROUP BY` or `DISTINCT ON` is its value, never the position of an output column. A body that
calls a volatile function (`random()`, `nextval`, ...) runs on each call, and a statement that
calls a function whose body is a query is treated as volatile itself.

A body is refused with `0A000` when the function is made if it takes its own `LIMIT` or `OFFSET`
from a parameter (`LIMIT $1`; a subquery of the body may), holds an `INSERT`, `UPDATE`, `DELETE` or `MERGE` in its `WITH` clause (a
function call does not write; a procedure can), locks rows with `FOR UPDATE` or `FOR SHARE`, or
uses `FETCH ... WITH TIES` without `ORDER BY`. A set operation (`UNION`, `INTERSECT`, `EXCEPT`) or
`VALUES` is not accepted as the body either.

Such a call costs about as much as running its query once for each row. When the expression alone
can give the answer, write it so and the call is inlined: `SELECT EXISTS (SELECT 1 FROM grants
WHERE who = current_user)` instead of `SELECT true WHERE EXISTS (...)`, and `SELECT CASE WHEN x > 0
THEN x END` instead of `SELECT x WHERE x > 0`.

An earlier release ran only the expression of such a body and left its other clauses out, so a
policy calling `may_read()` above showed every row. A function it made runs its whole body under
this release, with nothing to change, and a call may now return `NULL`, or fail with `21000`, where
it returned the expression.

The same release did not put a parameter in a subquery of the body: the name was read from a
column of the query calling the function when it had one. A policy `USING (granted(current_user))`
on a table with an `owner` column, over `granted(owner TEXT)` with the body `SELECT EXISTS (SELECT 1
FROM grants WHERE who = owner)`, compared each row's own `owner` and so showed rows to everyone. The
parameter is read now. A function it made whose body reads a name from the query that calls it,
in a subquery or outside one, is refused with `42703` when it is called, rather than read the
caller's column.

A function it made that this release refuses when made fails with `0A000` when it is called: one
with a `LIMIT` or `OFFSET` taken from a parameter, one whose `WITH` clause holds an `INSERT`,
`UPDATE`, `DELETE` or `MERGE` (the earlier release never ran that statement, and this one does not
start to), and one that locks rows or uses `WITH TIES` without `ORDER BY`. Replace such a function
with `CREATE OR REPLACE FUNCTION`, or move the writes to a procedure.

### Procedures and `CALL`

A procedure body is a `$$ ... $$` block of statements. A plain sequence of SQL statements is fine;
a body that starts with `BEGIN` is a NusaScript block with variables and control flow. The input
parameters (`IN`, the default, and `INOUT`) are available by name and as `$1..$n`, counting input
parameters only; in a SQL statement a column of the same name wins over the parameter. `CALL` runs
the procedure inside the caller's transaction. `nusadb-cli` keeps
`$$ ... $$` bodies intact when splitting a batch, so these work from the shell and from any driver.

```sql
CREATE TABLE audit (what TEXT, n INT);

CREATE PROCEDURE classify(v INT) AS $$
BEGIN
  DECLARE label TEXT;
  IF $1 > 100 THEN
    SET label = 'big';
  ELSIF $1 > 10 THEN
    SET label = 'medium';
  ELSE
    SET label = 'small';
  END IF;
  INSERT INTO audit VALUES (label, $1);
END
$$;

CREATE PROCEDURE countdown(start INT) AS $$
BEGIN
  DECLARE i INT DEFAULT $1;
  WHILE i > 0 LOOP
    INSERT INTO audit VALUES ('tick', i);
    SET i = i - 1;
  END LOOP;
END
$$;

CREATE PROCEDURE guarded(v INT) AS $$
BEGIN
  IF $1 < 0 THEN
    RAISE 'negative input';
  END IF;
  INSERT INTO audit VALUES ('ok', $1);
EXCEPTION WHEN OTHERS THEN
  INSERT INTO audit VALUES ('failed', $1);
END
$$;

CALL classify(500);
CALL countdown(3);
CALL guarded(-1);
SELECT * FROM audit ORDER BY what, n;
--   what  |  n
-- --------+-----
--  big    | 500
--  failed |  -1
--  tick   |   1
--  tick   |   2
--  tick   |   3

DROP PROCEDURE countdown;
```

`CALL loud(-1)` on a body without a handler reports `P0001: raised exception: negative input` and
the caller's statement fails.

A parameter is `IN` (the default), `OUT` or `INOUT`. `CALL` passes an argument for every
parameter, `NULL` (or any value) for an `OUT` one; a wrong count is `42883`. A procedure with
output parameters (`OUT`, `INOUT`) returns them as one row, a column per parameter named after it:
from a NusaScript body, their values when it ends; from a SQL body, the first row of its last
statement, which must return rows (`42P13` at `CREATE PROCEDURE` otherwise; `XX000` "procedure
returned null record" when it returns none). Over the extended protocol, `Describe` of a `CALL`
portal reports that row.

```sql
CREATE PROCEDURE double_it(INOUT x INT) LANGUAGE SQL AS 'SELECT x * 2';
CALL double_it(3);                 -- x = 6

CREATE PROCEDURE stats(IN lo INT, OUT n INT, OUT total INT) LANGUAGE SQL AS $$
  SELECT count(*), sum(v) FROM t WHERE v >= lo
$$;
CALL stats(10, NULL, NULL);        -- one row: n, total

DROP PROCEDURE stats(INT);         -- the input parameters identify it, or all of them:
                                   -- DROP PROCEDURE stats(INT, INT, INT)
```


A routine body (a procedure, a `DO` block, a NusaScript function or a trigger function) runs in the
transaction of the statement that invoked it, so it cannot end or nest that transaction: `COMMIT`,
`ROLLBACK`, `BEGIN` / `START TRANSACTION`, `SAVEPOINT`, `RELEASE SAVEPOINT`, `ROLLBACK TO
SAVEPOINT` and the two-phase commands are refused with `0A000` when the body reaches them. So are
the statements that work on the connection's own state: `SET`, `SHOW`, `PREPARE`, `EXECUTE`,
`DEALLOCATE` and the cursor statements. The invoking statement fails as a whole, so nothing the body
wrote before the refusal is kept, and inside a transaction block it counts as any other failed
statement there. An `EXCEPTION WHEN OTHERS` handler catches the refusal like any other error. Commit or
roll back after the `CALL`, from the client.

NusaScript statements: `DECLARE name TYPE [DEFAULT expr]`, `SET name = expr` (or `name := expr`),
`IF ... THEN ... [ELSIF ...] [ELSE ...] END IF`, `WHILE cond LOOP ... END LOOP`,
`FOR i IN low TO high LOOP ... END LOOP`, `RAISE` (see below), `RETURN`,
`PERFORM expr` (evaluate and discard, for a call made for its side effects),
`SELECT ... INTO [STRICT] target [, ...]`, and any SQL data statement. An `EXCEPTION WHEN OTHERS
THEN` handler rolls the body's writes back to a savepoint and runs in their place. Variables may
be referenced by name inside embedded SQL; a column of the same name wins. `LANGUAGE SQL` is the
only language.

Inside a block, `SELECT ... INTO` assigns the columns of the query's first row to the targets in
order; it does not create a table, as it does at the top level. The clause may come right after
the select list or at the end of the query. A target is a declared variable, a parameter, or a
`NEW.col` field in a trigger function; any other name fails with `42601` (`"x" is not a known
variable`) before the query runs. No row sets every target to `NULL`, and more than one row takes
the first. A target past the last column is set to `NULL`, and a column past the last target is
ignored. With `STRICT`, no row fails with `P0002` and more than one with `P0003`. The value is
assigned as the query returned it; the variable's declared type is not applied.

```sql
CREATE FUNCTION order_total(o INT) RETURNS NUMERIC LANGUAGE nusascript AS $$
BEGIN
  DECLARE total NUMERIC;
  DECLARE n INT;
  SELECT sum(amount), count(*) INTO total, n FROM order_lines WHERE order_id = o;
  IF n = 0 THEN
    RAISE 'order has no lines';
  END IF;
  RETURN total;
END
$$;
```

`RAISE level 'format' [, value ...]` fills each `%` in the format with the next value (`%%` is a
literal `%`, `NULL` shows as `<NULL>`, and the counts must match, `42601` otherwise). `EXCEPTION`
aborts like `RAISE 'message'`; `NOTICE`, `INFO` and `WARNING` send the message to the client as a
notice and carry on; `LOG` and `DEBUG` carry on and send nothing.

```sql
DO $$
BEGIN
  RAISE NOTICE 'archived % rows into %', 12, 'audit_2026';
  RAISE WARNING 'quota at %%: %', 95;    -- WARNING: quota at %: 95
END
$$;
```

#### Naming the condition a `RAISE` reports

A `RAISE` reports `P0001` unless it names its own condition, so an application can tell its errors
apart by SQLSTATE:

```sql
RAISE 'quota exceeded' USING ERRCODE = 'MA001';
RAISE EXCEPTION 'quota % of %', used, allowed USING ERRCODE = 'MA001', HINT = 'ask for more';
RAISE SQLSTATE '22023' USING MESSAGE = 'amount must be positive';
RAISE unique_violation USING MESSAGE = 'email already registered';
RAISE EXCEPTION USING MESSAGE = 'no seat left', ERRCODE = 'check_violation';
RAISE NOTICE 'retrying' USING ERRCODE = 'MA900';
```

The grammar, where `level` is `EXCEPTION` (the default), `WARNING`, `NOTICE`, `INFO`, `LOG` or
`DEBUG`:

```
RAISE [ level ] 'format' [, value ...] [ USING option = expr [, ...] ]
RAISE [ level ] condition_name [ USING option = expr [, ...] ]
RAISE [ level ] SQLSTATE 'code' [ USING option = expr [, ...] ]
RAISE [ level ] USING option = expr [, ...]
RAISE expr [ USING option = expr [, ...] ]
```

The options are `MESSAGE`, `DETAIL`, `HINT` and `ERRCODE`, written with `=` or `:=`, each an
expression evaluated when the `RAISE` runs. `ERRCODE` takes a code of five digits or upper-case
letters (`'22023'`, `'MA001'`) or a condition name in lower case. A condition name is one of the
standard names of an error condition, such as `unique_violation` (`23505`), `foreign_key_violation`
(`23503`), `not_null_violation` (`23502`), `check_violation` (`23514`), `invalid_parameter_value`
(`22023`), `division_by_zero` (`22012`), `insufficient_privilege` (`42501`),
`serialization_failure` (`40001`), `no_data_found` (`P0002`), `too_many_rows` (`P0003`) and
`raise_exception` (`P0001`); the names of warnings and of successful completion are not among them.
When no message is given, the condition as written is the message (`RAISE unique_violation`
reports the message `unique_violation`). The code travels with the error itself, so every code a `RAISE`
names reaches the client exactly, and nothing one session raises changes what another's errors
report. An embedded session reads it with `Error::code`; `Error::sqlstate`, which returns a
`&'static str`, reports `P0001` for a code outside the standard list.

The error's message reads `raised exception: <message>`, as for a plain `RAISE`. `DETAIL` and
`HINT` travel with the error to an embedded session (`Error::RaisedWith`) and with a notice
(`Notice::detail`, `Notice::hint`); the wire protocol's `Error` and `NoticeResponse` frames carry
only the code and the message, so a client connected over the network does not receive them.

Checked when the routine is created, `42601` or `42704`: a `SQLSTATE` code that is not five
digits or upper-case letters, a condition name after a level that is not a known one, and an
option other than the four. Checked when the `RAISE` runs, whatever its level (`LOG` and `DEBUG`
included): an `ERRCODE` that is neither a code nor a known name (`42704`, `unrecognized exception
condition`; names and codes are case-sensitive, so `'ma001'` and `'Unique_Violation'` fail), an
option that is `NULL` (`22004`), and an option given twice, `MESSAGE` beside a format, or
`ERRCODE` beside a condition (`42601`, `RAISE option already specified`).

An error cannot report success: `ERRCODE = '00000'` on an `EXCEPTION` reports `P0001`. A code of
the warning class `01` on an `EXCEPTION` is still an error, with that code. On `NOTICE`, `INFO` and
`WARNING` the named code replaces the notice's own (`00000`, `00000` and `01000`). An `EXCEPTION
WHEN OTHERS` handler catches a named condition like any other error; `SQLSTATE` and `SQLERRM` are
not available inside it. A `BEFORE` trigger that raises a named condition fails the `INSERT`,
`UPDATE`, `COPY` or `MERGE` that fired it with that code, and the statement leaves no row behind.
A `RAISE` that names `40001` or `40P01` is the routine's own decision, so the server's automatic
retry of an auto-commit statement that met a conflict does not run it again; the client sees the
error at once.

Without a level and without values, `RAISE 'text'` takes the text as it is: a `%` in it stays a
`%` (`RAISE '50%% off'` reports `50%% off`). With a level, or with values after the text, `%`
takes the next value and `%%` is a single `%`. A bare word after `RAISE` is a condition only when
it names one and ends the statement or is followed by `USING`; otherwise it is an expression, so
`RAISE msg` still raises the value of a variable `msg`, and an unknown word there fails when the
`RAISE` runs, as an unknown column (`42703`).

Notices reach a client that negotiated protocol 1.3 (see the
[wire protocol](wire-protocol.md#94-notices-protocol-13)); an embedded session returns them from
`Session::take_notices`. At most 1000 are kept per statement (and, in an embedded session, between
two calls to `take_notices`); the rest are dropped and counted by one closing `WARNING`. Besides
`RAISE`, the server sends one for every `IF EXISTS` that found nothing to drop
(`NOTICE: table "t" does not exist, skipping`) and every `IF NOT EXISTS` that found the object
already there (`NOTICE: relation "t" already exists, skipping`, code `42P07`).

### `DO` blocks

The same body grammar, run once without parameters:

```sql
DO $$
BEGIN
  DECLARE n INT DEFAULT 3;
  WHILE n > 0 LOOP
    INSERT INTO audit VALUES ('do', n);
    SET n = n - 1;
  END LOOP;
END
$$;
```

### Triggers

A trigger runs one SQL statement when a table is written. `NEW.col` and `OLD.col` refer to the
affected row, with the column's type, and a `NULL` there is never stricter than the column's
values. For a date/time, interval, boolean, numeric, floating-point, `UUID`, enum, `JSON`/`JSONB`
or MAC address column, and a domain over one, the `NULL` has the type the values have, so `NEW.a +
INTERVAL '1 day'` on a `TIMESTAMPTZ` column is a `NULL` timestamp when `a` is `NULL`, not a type
error. An integer column's `NULL` is an `INT` whatever its declared width, as its values are. A
column of a type written as a string (an array, a range, `INET`, `CIDR`, `BIT`, `BIT VARYING`,
`BYTEA`, `VECTOR`, a geometric type, `TSVECTOR`, `TSQUERY` or `XML`) has its own type, value and
`NULL` alike, also in an `INSERT` that wrote the value as a string: `cardinality(NEW.tags)`,
`NEW.during && OLD.during` and `NEW.during @> now()` are `NULL` when the column is. Such a value
stored into a `TEXT` column becomes its text form (`10.0.0.1/32` for an `INET` host). A `TEXT`,
`VARCHAR` or `CHAR` column gives an untyped `NULL`, which takes the type it meets, as its values
do: they are string literals (`NEW.code = 1`, or inserting it into a `BIGINT` column).

```sql
CREATE TABLE stock (sku TEXT PRIMARY KEY, qty INT);
CREATE TABLE stock_log (sku TEXT, before INT, after INT, at TIMESTAMPTZ DEFAULT now());

CREATE TRIGGER stock_changes
AFTER UPDATE ON stock
FOR EACH ROW
WHEN (NEW.qty <> OLD.qty)
INSERT INTO stock_log (sku, before, after) VALUES (OLD.sku, OLD.qty, NEW.qty);

INSERT INTO stock VALUES ('A-77', 10);
UPDATE stock SET qty = 8 WHERE sku = 'A-77';
SELECT sku, before, after FROM stock_log;
--  sku  | before | after
-- ------+--------+-------
--  A-77 |     10 |     8

ALTER TABLE stock DISABLE TRIGGER stock_changes;
ALTER TRIGGER stock_changes ON stock RENAME TO log_stock;
DROP TRIGGER log_stock ON stock;
```

Syntax: `CREATE [OR REPLACE] TRIGGER name {BEFORE | AFTER} {INSERT | UPDATE | DELETE} [OR ...] ON
[schema.]table FOR EACH {ROW | STATEMENT} [WHEN (condition)] <action>`. A table named with its
schema is looked up in that schema only, so `public.t` is the default schema's `t` whatever the
`search_path`; a bare name resolves to the session's temporary table of that name, else through the
`search_path`. `DROP TRIGGER name ON [schema.]table`, `ALTER TRIGGER name ON [schema.]table RENAME
TO new_name`, `ALTER TABLE [schema.]table {ENABLE | DISABLE} TRIGGER {name | ALL}` and `COMMENT ON TRIGGER name
ON [schema.]table` find the table the same way and reach only its triggers: tables of one name in
two schemas each keep their own, and one trigger name may be used on both. The `WHEN` condition may not
contain a subquery (`0A000`), and it is analyzed when the trigger is created, or replaced with `OR
REPLACE`: a function it calls must exist (`42883`), found through the `search_path` of the session
creating the trigger, and a column it reads must exist (`42703`). It may name only the rows its
trigger has: a trigger that fires on `INSERT` has no `OLD` row, one that fires on `DELETE` no `NEW`
row, and a statement-level trigger has neither, so a condition naming one is refused (`42P17`); an
`UPDATE` row trigger has both. A database an earlier release wrote keeps any trigger it holds with
such a condition. The trigger calls the functions its condition names whenever it fires, whatever the `search_path` of the statement that fires it; the body of such a
function resolves its own names as they were when the function was made. A sequence the condition
names as a literal in a `nextval`, `currval` or `setval` call must exist when the trigger is made
(`42704`): it is found through the `search_path` of the session creating the trigger and stored with
its schema, as a column default's is (`nextval('ids')` is kept as `nextval('app.ids')`, which
`information_schema.triggers` shows), so the condition reads that sequence whoever writes the table.
A literal joined to more text (`nextval('app.' || 'ids')`) is refused (`0A000`), as in a column
default. The condition keeps the owner of each schema it names when the trigger is made: one of
another role (a function of a shared schema it calls) is read for every writer while that role, the
owner of the trigger's table or a superuser owns it; once another role owns it, a sequence there is
refused with `42P01` and a function there is not found (`42883`), as for a routine.
A sequence name the condition computes as it runs means the default schema's sequence without a
schema, and the sequence found is read only when the owner of the trigger's table, a superuser or
the role writing owns it, else the write fails with `42501`. A condition an earlier release stored
is completed as the database opens (see [Routines and triggers an earlier release
made](#routines-and-triggers-an-earlier-release-made)). The writer's `search_path` never decides
which sequence the condition reads. The action is one `INSERT`,
`UPDATE`, `DELETE` or `SELECT` statement, or `EXECUTE FUNCTION name()` naming a NusaScript
function, so several triggers can share one body. The action's statement and the function's body
resolve their unqualified names as they were when the trigger or the function was made, whoever's
statement fires it, never through that statement's `search_path` or temporary schema (see
[Routines and triggers](#routines-and-triggers)):

```sql
CREATE FUNCTION log_stock() RETURNS trigger LANGUAGE nusascript AS $$
BEGIN
  INSERT INTO stock_log (sku, before, after) VALUES (OLD.sku, OLD.qty, NEW.qty);
  RETURN NEW;
END
$$;

CREATE TRIGGER stock_fn AFTER UPDATE ON stock FOR EACH ROW
WHEN (NEW.qty <> OLD.qty) EXECUTE FUNCTION log_stock();
```

The function must take no parameters and have a `BEGIN ... END` body; that is checked when the
trigger is created, not on first fire. `EXECUTE PROCEDURE` is a synonym. Function arguments in
the trigger (`EXECUTE FUNCTION f('x')`) are not accepted.

Inside the body, `OLD.col` and `NEW.col` read the rows of the firing; the row an event does not
have (`OLD` in an `INSERT`, `NEW` in a `DELETE`, both in a statement trigger) reads as `NULL`,
typed by the same rule. So does a `NEW` field the body sets to `NULL`.
These variables describe the firing:

| Variable | Value |
| --- | --- |
| `TG_OP` | `INSERT`, `UPDATE` or `DELETE` |
| `TG_NAME` | the trigger's name |
| `TG_WHEN` | `BEFORE`, `AFTER` or `INSTEAD OF` |
| `TG_LEVEL` | `ROW` or `STATEMENT` |
| `TG_TABLE_NAME`, `TG_RELNAME` | the table the row is in (the partition, for a trigger on a partitioned table) |
| `TG_TABLE_SCHEMA` | that table's schema |
| `TG_NARGS` | `0` |

A column of a table the body queries shadows a variable of the same name.

In a `BEFORE ... FOR EACH ROW` trigger the body decides the row the write goes on with. It can
assign `NEW` fields (`NEW.col := expr` or `SET NEW.col = expr`; the value is converted to the
column's type) and then `RETURN NEW`; `RETURN OLD` writes the old row instead (for an `UPDATE`,
the row stays as it was); `RETURN NULL` skips the row: it is not written, not counted, and no
later trigger fires for it. In a `DELETE`, `NEW` is null, so `RETURN NEW` also skips the row. A
body that ends, or stops at a bare `RETURN`, without naming a row goes on with `NEW` as assigned
(for a `DELETE`, the row is deleted). A rewritten row is checked like any written row: generated
columns are recomputed, and `NOT NULL`, `CHECK`, unique and foreign keys apply to the new values.
The order is: column defaults are filled, the `BEFORE` triggers run, then `NOT NULL` and `CHECK`
are checked once, on the row the triggers return. So a trigger may fill a `NOT NULL` column that
the statement left out or set to `NULL`, in an `INSERT` (with `VALUES` or `SELECT`), `COPY FROM`,
an `UPDATE`, either arm of `ON CONFLICT DO UPDATE`, and a row routed into a partition. A row that
is still `NULL` there after the triggers is refused with `23502`. In `ON CONFLICT`, a proposed row
that conflicts with an existing one is not inserted and its `BEFORE INSERT` triggers do not run,
but it is still checked against `NOT NULL` and `CHECK` as proposed, whatever the `WHERE` of `DO
UPDATE` decides.
Returning anything else is an error (`42804`). The return value of an `AFTER` or statement
trigger is ignored. A `BEFORE` trigger on a referencing table may change other columns of a row
an `ON DELETE` or `ON UPDATE` action writes (its `CHECK` constraints still apply), but skipping
that row or changing its foreign or unique key columns is refused (`27000`), since the action
computed them. So is a `BEFORE DELETE` trigger that keeps in place a row moving between partitions
when other rows reference it: they already follow its new key.

```sql
CREATE FUNCTION stamp() RETURNS trigger LANGUAGE nusascript AS $$
BEGIN
  IF TG_OP = 'DELETE' THEN
    RAISE 'rows are never deleted';
  END IF;
  NEW.changed_at := now();
  RETURN NEW;
END
$$;
```

The action runs in the same transaction as the triggering statement; an error in it
aborts that statement. Cascading triggers are bounded by the stack their statement runs on: a
cascade that would go deeper is refused with `54001`, and the statement is rolled back.

On a partitioned table, a row-level trigger runs for the rows of every partition below it,
whether the statement names the parent or the partition, and also for a partition created or
attached later. A partition that is detached stops running it. Disabling or dropping the trigger on
the parent applies to every partition; dropping it on a partition is refused (`2BP01`), and a
partition cannot have a trigger with the same name as one of its parent's row triggers (`42710`).
A statement-level trigger fires for the table the statement names: an `INSERT`, `UPDATE` or
`DELETE` through the parent fires the parent's statement triggers once, after every row in every
partition is written, and not the partitions' own. Moving a row between partitions with an
`UPDATE` runs the `DELETE` row triggers of the old partition and then the `INSERT` row triggers of
the new one. A plain `INHERITS` child does not run its parent's triggers.

`INSTEAD OF` triggers attach to a view and REPLACE the write: DML on the view fires the trigger
per row (with `NEW` as the proposed view row and `OLD` as the current one) and touches nothing
else — whatever the trigger's action does is the write. They win over the auto-updatable rewrite,
are row-level only, take no `WHEN` condition, and `RETURNING` projects `NEW` (INSERT/UPDATE) or
`OLD` (DELETE). `BEFORE`/`AFTER` on a view and `INSTEAD OF` on a table are refused (`42809`).

```sql
CREATE VIEW active AS SELECT id, v FROM items WHERE NOT hidden;
CREATE TRIGGER active_ins INSTEAD OF INSERT ON active
  FOR EACH ROW INSERT INTO items VALUES (NEW.id, NEW.v, false);
INSERT INTO active VALUES (1, 'a');            -- runs the trigger's INSERT instead
```

---

## Prepared statements and cursors

### Prepared statements

Drivers prepare through the wire protocol: a statement is parsed once and run with values for
`$1..$n`.

```python
cur.execute("SELECT email FROM customers WHERE country = $1 ORDER BY email", ["ID"])
```

The SQL spellings work too, on any connection, which is how the shell binds parameters:

```sql
PREPARE by_country AS SELECT email FROM customers WHERE country = $1 ORDER BY email;
EXECUTE by_country('ID');
EXECUTE by_country('SG');
DEALLOCATE by_country;       -- or DEALLOCATE ALL
```

A name stays taken until `DEALLOCATE` frees it: `PREPARE` of a name already prepared on the
connection is refused (`42P05`). A protocol-level Parse is not a `PREPARE`: it replaces the
statement an earlier Parse made under the same name.

A `$n` may stand wherever a value may: in `VALUES`, in the `SELECT` of an `INSERT ... SELECT`,
in the `SET` and `WHERE` of an `ON CONFLICT ... DO UPDATE`, and in `RETURNING`, as well as in the
clauses of `SELECT`, `UPDATE` and `DELETE`:

```sql
PREPARE upsert (INT, TEXT) AS
  INSERT INTO accounts (id, name) VALUES ($1, $2)
  ON CONFLICT (id) DO UPDATE SET name = $2;
EXECUTE upsert(1, 'renamed');
```

A prepared statement lives for the connection and survives transaction ends. Only a runnable
query may be prepared (`SELECT`, set operation, `INSERT`, `UPDATE`, `DELETE`). A quoted literal an
`INSERT` or `UPDATE` assigns to a column is read as the column's type when `PREPARE` prepares
the statement, so one that does not read is refused then, as every run would refuse it:
`PREPARE p AS UPDATE t SET n = 'x' WHERE id = $1` on an integer `n` is `22P02`, and nothing is
stored under `p`. A statement a driver prepares over the extended protocol is read when its portal
is described or executed, which refuses such a literal with the same code. A value bound to `$n`
is read when the statement runs. Executing an
unknown or deallocated name is `26000`; the wrong number of arguments is `42883`;
`EXECUTE ... USING` is not accepted.

### Cursors

A cursor reads a result in pieces. Its rows are captured when the cursor is declared, so it pages
through a stable snapshot. A `SELECT` result larger than `work_mem` is kept on disk rather than in
memory (a `UNION`, `INTERSECT` or `EXCEPT` result is still held in memory). The query may start
with `WITH`, and may be a `UNION`, `INTERSECT` or `EXCEPT` with its own `ORDER BY` and `LIMIT`. A
`WITH` that changes data (`INSERT`, `UPDATE` or `DELETE ... RETURNING`) is refused with `0A000`,
before anything runs.

```sql
BEGIN;
DECLARE c CURSOR FOR SELECT id, email FROM customers ORDER BY id;
FETCH 2 FROM c;
FETCH NEXT FROM c;
FETCH ALL FROM c;
CLOSE c;
COMMIT;
```

`MOVE` takes the same directions as `FETCH` and positions the cursor exactly as that `FETCH` would,
but returns no rows. Its command tag is `MOVE <count>`, where the count is the number of rows the
`FETCH` would have returned.

```sql
MOVE FORWARD 100 IN c;   -- skip ahead; the tag says how many rows were passed over
MOVE ABSOLUTE 0 IN c;    -- back to before the first row
```

The directions are `NEXT`, `PRIOR`, `FIRST`, `LAST`, `ABSOLUTE n`, `RELATIVE n`, a bare count `n`,
`ALL`, `FORWARD [n | ALL]` and `BACKWARD [n | ALL]`. With no direction the statement means `NEXT`,
and the `FROM` or `IN` before the cursor name may be left out. Every cursor can move in any
direction, whether or not it was declared `SCROLL`.

Counts are signed:

- `ABSOLUTE n` goes to the n-th row from the start; a negative `n` counts from the end, so
  `ABSOLUTE -1` is the last row and `ABSOLUTE -2` the one before it. `ABSOLUTE 0` goes to before
  the first row and returns nothing.
- `RELATIVE n` moves `n` rows from the current one, backward when `n` is negative.
- A negative count in `FETCH n` or `FORWARD n` reads backward, and a negative `BACKWARD n` reads
  forward. A count of `0` (and `RELATIVE 0`) re-reads the current row.
- Asking for a row before the first or after the last returns nothing and leaves the cursor
  before the first row or after the last one; the next `FETCH NEXT` or `FETCH PRIOR` starts from
  there. A count that runs off either end returns the rows it found and stops in the same place.

Backward reads return rows nearest first.

A cursor belongs to the transaction that declares it:

- Without `WITH HOLD`, the cursor closes when that transaction ends, by `COMMIT` or `ROLLBACK`,
  and fetching from it afterwards is `34000`. Such a cursor can only be declared inside
  `BEGIN ... COMMIT`; outside a transaction block `DECLARE` is refused with `25P01`.
- With `WITH HOLD`, the cursor stays open after its transaction commits, until `CLOSE` or the end of
  the session. It may be declared outside a transaction block. If its transaction rolls back, the
  cursor is closed with it.
- `ROLLBACK TO SAVEPOINT` closes every cursor declared since that savepoint, with or without
  `WITH HOLD`, and fetching from it afterwards is `34000`. A cursor declared before the savepoint
  stays open, at the position the last `FETCH` or `MOVE` left it; a `CLOSE` is not undone.

```sql
DECLARE recent CURSOR WITH HOLD FOR SELECT id FROM orders ORDER BY id DESC;
FETCH 50 FROM recent;
CLOSE recent;
```

Declaring a name that is already open is refused with `42P03`, and the open cursor keeps its rows
and position. Fetching from, moving or closing an unknown cursor is `34000`.

A `DECLARE` sent through the extended query protocol may use `$n` parameters in its query. The bound
values are substituted when the cursor is declared, so the rows it returns are fixed then. Over that
protocol a `FETCH` is described with its cursor's columns, and it can be read in pieces with a row
limit or in binary result format like any other query.

---

## Transactions and locking

The full model, including what to do on a conflict, is in [transactions](transactions.md). The
statements:

```sql
BEGIN;                                             -- or START TRANSACTION
BEGIN ISOLATION LEVEL SERIALIZABLE;
SET TRANSACTION ISOLATION LEVEL REPEATABLE READ;   -- before the transaction's first query
SAVEPOINT s1;
ROLLBACK TO SAVEPOINT s1;
RELEASE SAVEPOINT s1;
SET CONSTRAINTS ALL DEFERRED;                      -- see Deferrable constraints
COMMIT;                                            -- or END
ROLLBACK;
COMMIT AND CHAIN;                                  -- end it and begin the next one at once
ROLLBACK AND CHAIN;

SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE;   -- session default

BEGIN READ ONLY;                                   -- or START TRANSACTION READ ONLY
SET TRANSACTION READ ONLY;                         -- at any point of the open transaction
SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY;   -- session default

PREPARE TRANSACTION 'gid';      -- two-phase commit: keep the transaction, prepared
COMMIT PREPARED 'gid';          -- from any connection, outside a transaction block
ROLLBACK PREPARED 'gid';
```

The default isolation level is `READ COMMITTED`. `REPEATABLE READ` and `SERIALIZABLE` read from
one snapshot taken when the transaction begins. `SERIALIZABLE` also fails the transaction with
`40001` at `COMMIT` when a transaction that committed after that snapshot wrote what it read: any
row of a table it scanned in full, and any key in a range it read through an index, including a
lookup that found nothing. An ordered read whose `LIMIT` is pushed into the index read covers the
keys up to where it stopped; one sorted after the index read covers the whole range. The full rules
are in [transactions](transactions.md#what-serializable-checks). A statement outside `BEGIN` runs
in its own transaction. `SET TRANSACTION` configures the open transaction: an isolation level, and
a switch back to `READ WRITE`, must come before its first statement (`25001` after it), while
`READ ONLY` can be set at any point; outside a transaction it is refused (`25P01`).
`COMMIT AND CHAIN` and `ROLLBACK AND CHAIN` (also `END AND CHAIN`) end the transaction and begin a
new transaction block at once, with the isolation level and access mode of the one that ended,
including those `SET TRANSACTION` gave it. Its savepoints, `SET LOCAL` values and cursors without
`WITH HOLD` end with it, and a `COMMIT` that fails begins nothing. `AND NO CHAIN` is the plain form.
Outside a transaction block, and in the implicit transaction of a query of several statements or
of a pipeline, `AND CHAIN` is refused with `25P01`.
`SET SESSION CHARACTERISTICS AS TRANSACTION` sets the default for transactions begun later. A
read-only transaction refuses every write with `25006`, including the writes of the functions,
procedures and triggers it runs; what it allows is listed in
[transactions](transactions.md#read-only-transactions).
After an error inside a transaction block, every further statement is refused with `25P02` until
`ROLLBACK` (or `ROLLBACK TO SAVEPOINT`); `COMMIT` then rolls the block back. Any error counts,
including one from `SET`, `RESET` or `SHOW` (an unknown parameter, a read-only one, a bad value)
and a statement the server refuses before it runs, and the refused statements include the ones the
server answers itself, such as `SET`, `SHOW`, `LISTEN` and `BEGIN`. The one exception is a query
that holds no statement (empty, only `;` or only comments): it gets `42601`, since the protocol has
no message for an empty query, but leaves the block as it was. Over the extended protocol, where
the server skips the messages after an error up to `Sync`, it fails the block after all when the
server skips any message after it but `Sync` and the `Describe`, `Execute` or `Close` of a
statement or portal that holds nothing (for a `Describe` or `Execute`, one that no `Close` sent
before it in the same pipeline closed; a `Close` the server skipped in an earlier pipeline is not
taken into account; see
[wire protocol](wire-protocol.md#93-several-statements-in-one-query)). `ROLLBACK TO SAVEPOINT` or
`RELEASE SAVEPOINT` of a name the transaction does not hold is such an error, `3B001`. Two-phase commit, its error codes and the
`nusadb_prepared_xacts` view are described in [transactions](transactions.md#two-phase-commit).

Several statements sent as one simple query (`INSERT ...; UPDATE ...`) run as one transaction
unless they are already inside one: an error rolls back all of them. A `BEGIN` among them opens an
ordinary transaction block instead. The full rules are in the
[wire protocol](wire-protocol.md) §9.3. `COPY` inside a transaction block is part of it and is
undone by its `ROLLBACK`.

### Row and table locks

Locks never wait. A row someone else has locked fails immediately with `40001`, a serialization
failure a client may retry. With `NOWAIT` the same row fails just as fast but with `55P03`
(`could not obtain lock on row in relation "orders"`), which says the row is locked and is not
retried for you. `SKIP LOCKED` steps over such rows instead, which is the usual shape for a job
queue.
A held row lock also blocks writers: an `UPDATE` or `DELETE` that touches the locked row fails
with the same immediate `40001` until the locking transaction ends. With `LIMIT n`, only the
first `n` rows in query order are locked — a `LIMIT 1 ... SKIP LOCKED` claim takes one row and
leaves the rest for other workers.

```sql
SELECT * FROM orders WHERE id = 1 FOR UPDATE;      -- also on an inheritance parent (locks
                                                   -- matched rows in parent and children)
SELECT * FROM orders ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED;   -- claim one job
SELECT * FROM orders FOR UPDATE OF orders NOWAIT;
SELECT * FROM orders FOR SHARE;

LOCK TABLE orders IN ACCESS EXCLUSIVE MODE;        -- inside a transaction
LOCK TABLE orders, customers IN ACCESS SHARE MODE;
```

A row lock of any strength needs `UPDATE` on the table it names, table-wide or on some column, as
well as `SELECT` on the columns it reads: a role that may only read cannot hold another's write
back. `LOCK TABLE` accepts `ACCESS SHARE` and `ACCESS EXCLUSIVE`; the other modes are refused.

### Advisory locks

An advisory lock is a cooperative lock named by an integer key you choose; the engine attaches no
meaning to the key, so it is up to the application to agree on what a key stands for. A lock is held
by a session and is released automatically when the session ends. Acquiring never waits, matching
the engine's no-wait locking: it either takes the lock or reports that another session holds it.

```sql
SELECT nusadb_try_advisory_lock(42);        -- true if taken (or already held by this session)
SELECT nusadb_try_advisory_lock(1, 2);      -- two int keys combine into one bigint key
SELECT nusadb_advisory_unlock(42);          -- release one hold; true if this session held it
SELECT nusadb_advisory_unlock_all();        -- release every advisory lock this session holds
```

A session may take the same lock more than once; an equal number of unlocks releases it. A lock
call must be evaluated exactly once, so it is written as a `SELECT` without `FROM` and is refused in
a per-row position (a scan, `WHERE`, or an `UPDATE` assignment). The blocking `nusadb_advisory_lock`,
the shared-mode `..._shared`, and the transaction-scoped `..._xact_...` variants are not built and
are refused with a clear message.

---

## Notifications

`LISTEN` subscribes a connection to a channel; `NOTIFY` from any connection in the same database
delivers to every listener. Inside a transaction the notification is queued and sent at `COMMIT`
(and dropped on `ROLLBACK`); in autocommit it is sent at once. A listener receives notifications
between its own statements, which is how the drivers surface them.

```sql
-- session 1
LISTEN orders_changed;

-- session 2
NOTIFY orders_changed, 'order 42 shipped';

-- session 1
UNLISTEN orders_changed;
UNLISTEN *;
```

---

## Maintenance

```sql
ANALYZE customers;        -- refresh planner statistics for one table
ANALYZE;                  -- every table
VACUUM;                   -- reclaim row versions no snapshot can see
VACUUM (FULL, ANALYZE) orders;
VACUUM ANALYZE "Orders", app.items (sku);
REINDEX TABLE orders;     -- check every index of the table against its rows (see below)
CLUSTER orders;           -- accepted for compatibility; rows are already clustered by row id, so it is a no-op
CREATE EXTENSION IF NOT EXISTS vector;   -- accepted for compatibility; installs nothing, every type is built in
CHECKPOINT;               -- fold the log into an image and truncate it; needs a quiet engine
```

### Indexes over CHAR columns from earlier releases

An index whose key or `WHERE` clause reads a `CHAR(n)` column holds each value without its
trailing blanks, as the row stores it. Earlier releases wrote the value as the statement gave it,
so an index they built may hold `'x  '` for a row that reads back as `'x'`. Such an index stays
correct with this release: every uniqueness, foreign key and exclusion check, and every query
that reads through the index, still finds a key however it was written. It is slower, though: a
lookup tries each way the value may have been padded, an ordered read through it with `LIMIT`
keeps only the rows it returns, and a unique index keyed on an expression over such a column, or
with a `WHERE` clause that reads one, is checked against the table's rows (read once per
statement). A query does not use an expression index over such a column at all until it is
rebuilt.

Rebuilding the index makes it as fast as one built by this release:

```sql
REINDEX INDEX orders_code_key;   -- one index
REINDEX TABLE orders;            -- every index of a table, and of the partitions below it
REINDEX SCHEMA app;              -- every table of a schema
REINDEX DATABASE mydb;           -- every table of the database
```

`REINDEX INDEX` and `REINDEX TABLE` need the table's owner (or a superuser), as `CREATE INDEX`
does; `REINDEX SCHEMA` and `REINDEX DATABASE` rebuild the tables the role owns and skip the others
(a superuser's covers every table). `REINDEX DATABASE name` must name the connection's database,
and `REINDEX SYSTEM` is the same as `REINDEX DATABASE`. Only those older indexes are rebuilt from
scratch. Every other index the statement covers keeps its identity and is brought in line with the
table's rows in place: each row the index should hold gets its entry under its current key, and a
partial index stops holding a row its predicate does not accept under the columns' current types.
An entry taken out this way stays visible to a transaction that started before the `REINDEX`, so
such a transaction keeps reading what it read before. A rebuild streams the table's rows (the index of a `PRIMARY KEY` or
`UNIQUE` constraint reads them a second time, to check that no key is held twice), and keeps
everything the index was declared with: its key, `WHERE` clause, `NULLS [NOT] DISTINCT`, the
constraint it backs with its timing, the foreign keys that reference it, and comments.

`REINDEX INDEX` and `REINDEX TABLE` run in one transaction, and may run inside a transaction
block; `REINDEX SCHEMA` and `REINDEX DATABASE` commit each table on its own, so they are refused
inside a transaction block (`25001`), and stopping one part way keeps the tables already done.
Either way an interrupted rebuild leaves that index as it was. A rebuild needs its table to itself:
while another transaction is writing it, `REINDEX TABLE` and `REINDEX INDEX` fail at once with
`40001` (retry when the table is quiet), and `REINDEX SCHEMA` and `REINDEX DATABASE` retry each
table a few times before giving up with the same error. When a server opens such a database it
logs how many of these indexes there are.

An earlier release could let two rows hold one key of a unique index or constraint once trailing
blanks are ignored (`'a  '` and `'a'`). `REINDEX` then fails with `23505`, naming the key (its
value only for a role that may read the table), and leaves the index as it was, still enforced;
remove one of the rows and run it again.

### Constraints without their index

Releases up to 0.1.0-beta.20 let `DROP INDEX` remove the index of a `PRIMARY KEY`, `UNIQUE`,
`FOREIGN KEY` or `EXCLUDE` constraint on its own, leaving the constraint in place. A data directory
such a release wrote opens normally, and a table in that state keeps working: reads and writes
work, and the constraint is still enforced, by reading the table where the index would have been
used, so writes to a large table are slower. A write is checked for the keys it writes: a key no
other row holds goes in, and a key another row holds is refused with `23505`, also when the write
rewrites a row whose key another row holds too (change or delete the extra rows first). A
transaction that writes more than 100,000 keys of one deferrable constraint of such a table is
checked against every row of the table at `COMMIT`, so it is refused with `23505` while the table
holds a key twice. `DROP TABLE`, `DROP SCHEMA ... CASCADE`, `ALTER TABLE ... DROP CONSTRAINT` and
dropping one of the key's columns work on it, and leave the indexes of other tables as they are.
`TRUNCATE` and renaming one of the key's columns work too and declare the constraint again over a
new index, so like `REINDEX` below they fail with `42P07` while another index holds the
constraint's name, and a rename fails with `23505` while a key is held twice.

This query lists the primary key, unique and foreign key constraints whose index is gone:

```sql
SELECT c.table_schema, c.table_name, c.constraint_name, c.constraint_type
FROM   information_schema.table_constraints c
WHERE  c.constraint_type IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')
  AND  NOT EXISTS (SELECT 1 FROM information_schema.statistics s
                   WHERE s.table_schema = c.table_schema
                     AND s.table_name = c.table_name
                     AND s.index_name = c.constraint_name);
```

The query does not list a constraint whose index name an index created since has taken, as the
catalog shows that index under the constraint's name. `REINDEX DATABASE` reports each of those
with `42P07`.

`REINDEX` builds each such index again, from the table's rows, under the constraint's name:
`REINDEX TABLE orders` for the constraints of one table, `REINDEX INDEX orders_pkey` naming the
constraint, or `REINDEX SCHEMA` / `REINDEX DATABASE` for every table the role owns. A primary key or
unique constraint is checked for a key held twice first (across every partition, for a key unique
across the partitions of a partitioned table), and the foreign keys that reference it are rebuilt
with it. `REINDEX SCHEMA` and `REINDEX DATABASE` take one table at a time: when a table
fails, the tables done before it keep their new indexes, and the statement stops there.

- If an index created since holds the constraint's name, `REINDEX` fails with `42P07`, naming the
  constraint and its table, and changes nothing for that table. Drop that index (create it again
  under another name if it is still needed) and run `REINDEX` again.
- If two rows hold the same key, `REINDEX` fails with `23505`, naming the constraint and the key
  (its value only for a role that may read the table), and changes nothing for that table. A table
  whose index name was taken may hold such keys. For a key unique across partitions, the
  constraint named is the partitioned table's, and the two rows may sit in two partitions. List
  them with a query over the key's columns on the constraint's table, delete or change every row
  but one for each key, then run `REINDEX` again:

  ```sql
  SELECT id, count(*) FROM orders GROUP BY id HAVING count(*) > 1;
  DELETE FROM orders WHERE id = 17 AND note = 'copy';  -- the extra row, told apart by another column
  REINDEX TABLE orders;
  ```

  Rows equal in every column can be deleted together and one of them inserted again, in one
  transaction. While a foreign key references the key, it may refuse the delete (`23503`); drop
  that foreign key first and add it again after `REINDEX`.

Run `REINDEX DATABASE` in each database until it succeeds; the query then lists nothing. An
`EXCLUDE` constraint whose index is gone is not listed by the query and not rebuilt by `REINDEX`;
it stays enforced, and dropping it and adding it again gives it a new index.

A background worker re-analyzes tables whose statistics have gone stale, so `ANALYZE` by hand
matters mainly right after a large load. The worker gives way to checkpoints (see
[deployment](deployment.md#checkpoints-backup-and-restore)), so under a heavy write load a table's
statistics can arrive a sweep or two late. Version reclamation also runs in the background; `VACUUM`
triggers it now. `VACUUM FULL` by a superuser also asks the next checkpoint to write the database's
live pages afresh, so the disk space of dropped and deleted data returns at the second checkpoint
after it (see [deployment](deployment.md#table-data-a-page-cache-over-the-checkpoint-image));
another role's `VACUUM FULL` is a plain `VACUUM` with a warning. Reclamation covers every table at
once, so a table list (`VACUUM [FULL] [ANALYZE] a, b` or `VACUUM (FULL, ANALYZE) a, b`) only names
tables that must exist: each name, quoted, schema-qualified or bare as in `ANALYZE`, resolves
through the `search_path` or is refused with `42P01`, and a column list (`VACUUM ANALYZE t (a, b)`,
which needs `ANALYZE`) names columns of the table. A name that resolves to a view is passed over
with a `WARNING`. The options are `FULL` and `ANALYZE`, in the parenthesized form with an optional
boolean value (`VACUUM (ANALYZE true, FULL off)`); any other option, such as `VERBOSE` or `FREEZE`,
is refused with `0A000` naming it. `CHECKPOINT` is for a superuser (any other role is refused with
`42501`), and it refuses while any transaction is in flight, including one on the connection that
issues it and the short reads of the background statistics worker; see
[deployment](deployment.md#checkpoints-backup-and-restore).

---

## Introspection

```sql
SHOW TABLES;                          -- table names, without other sessions' temporary tables
SHOW COLUMNS FROM customers;          -- column, type
DESCRIBE customers;                   -- same as SHOW COLUMNS

SELECT table_schema, table_name, table_type FROM information_schema.tables ORDER BY 1, 2;
SELECT column_name, data_type, is_nullable
FROM   information_schema.columns WHERE table_name = 'orders';
SELECT * FROM information_schema.table_constraints WHERE table_name = 'orders';
SELECT * FROM information_schema.key_column_usage;
SELECT * FROM information_schema.statistics;          -- indexes
SELECT * FROM information_schema.views;
SELECT * FROM information_schema.schemata;
SELECT * FROM information_schema.table_privileges;
SELECT * FROM information_schema.column_privileges;   -- per column, from column or table grants
SELECT * FROM information_schema.schema_privileges;   -- USAGE and CREATE on schemas
SELECT * FROM information_schema.view_table_usage;    -- tables and views each view reads
SELECT * FROM information_schema.view_column_usage;   -- table and view columns each view reads
SELECT * FROM information_schema.applicable_roles;
SELECT * FROM information_schema.enabled_roles;

SELECT constraint_name, unique_constraint_name, update_rule, delete_rule
FROM   information_schema.referential_constraints;    -- foreign keys and their rules
SELECT constraint_name, check_clause FROM information_schema.check_constraints;
SELECT routine_name, routine_type, data_type, external_language, is_deterministic, is_null_call
FROM   information_schema.routines;                   -- functions and procedures
SELECT specific_name, ordinal_position, parameter_mode, parameter_name, data_type
FROM   information_schema.parameters;                 -- their parameters
SELECT sequence_name, start_value, increment, cycle_option
FROM   information_schema.sequences;
SELECT udt_name, attribute_name, ordinal_position, data_type
FROM   information_schema.attributes;                 -- fields of composite types
SELECT * FROM information_schema.user_defined_types;  -- composite types
SELECT * FROM information_schema.nusadb_comments;     -- COMMENT ON comments
SELECT trigger_name, event_manipulation, event_object_table, action_timing, action_statement
FROM   information_schema.triggers;                   -- one row per trigger and event
SELECT * FROM information_schema.nusadb_policies;     -- row-level security policies
SELECT * FROM information_schema.nusadb_matviews;     -- materialized views and their queries

SELECT * FROM nusadb_databases;       -- every database in this server, with its owner
SELECT * FROM nusadb_prepared_xacts;  -- prepared transactions (transaction, gid, prepared, owner, database)
SELECT * FROM nusadb_sessions;        -- the server's sessions and what each runs
SELECT * FROM nusadb_triggers;        -- likewise nusadb_roles, nusadb_policies, nusadb_procedures,
                                      -- nusadb_functions, nusadb_matviews, nusadb_rls,
                                      -- nusadb_role_members, nusadb_dependencies

SELECT version(), current_user, current_database(), current_schema();
SELECT nusadb_typeof(1.5), nusadb_typeof(now());
```

`information_schema.tables` has one row per table (`table_type` `BASE TABLE`), per materialized
view (`MATERIALIZED VIEW`) and per view (`VIEW`) the session may see; a view is listed to the same
roles `information_schema.views` lists it to.

`version()` returns `NusaDB` and the release version, `NusaDB 0.1.0-beta.22` for this release, and
`SHOW server_version` the release version alone; `nusadb-server --version` and `nusadb-cli --version`
print the same version after the program's name. The published image and release archives report
the version of their release tag. A server built from source reports the workspace version
(`0.1.0`) unless the build sets the release version through the variable `NUSADB_VERSION`
(`NUSADB_VERSION=0.1.0-beta.22 cargo build --release`); a value that is not the workspace version,
alone or followed by `-` and a pre-release part, fails the build.

`information_schema.tables` lists each table with `table_type` `BASE TABLE` and each materialized
view with `MATERIALIZED VIEW`; plain views are listed in `information_schema.views`. In
`information_schema.columns`, a `VECTOR(n)` column has `data_type` `vector` and its dimension `n` in
`character_maximum_length`, the column that holds the length a type is declared with, as it holds
`VARCHAR(n)`'s.

A superuser sees every row of every `information_schema` view. Any other role sees an object when
it owns it (itself, or through a role it is a member of and inherits from) or holds a privilege on
it, a grant to `PUBLIC` included; a privilege on the object is what counts, not `USAGE` on its
schema. Which privileges count depends on the view:

| View | Rows a role that is not a superuser sees |
| --- | --- |
| `tables` | the tables and materialized views it owns or holds any privilege on, on the table or on one of its columns |
| `columns` | each column of a table or view it owns, or on which it holds `SELECT`, `INSERT`, `UPDATE` or `REFERENCES`, on the table or on that column |
| `views` | the views it owns or holds a privilege on; `view_definition` is `NULL` unless it owns the view |
| `routines`, `parameters` | the functions and procedures it owns or may call (`EXECUTE`, which `PUBLIC` holds until it is revoked); `routine_definition` is `NULL` unless it owns the routine |
| `sequences` | the sequences it owns or holds `USAGE`, `SELECT` or `UPDATE` on |
| `schemata` | `public`, `information_schema`, its own temporary schema, and the schemas it owns or holds `USAGE` or `CREATE` on |
| `table_constraints`, `referential_constraints` | the constraints of the tables it owns or holds `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `REFERENCES` or `TRIGGER` on, or `INSERT`, `UPDATE` or `REFERENCES` on one of their columns (`SELECT` alone is not enough) |
| `key_column_usage` | each key column that `columns` lists to it |
| `statistics` | each index key column that `columns` lists to it |
| `check_constraints` | the CHECK constraints of the tables it owns |
| `triggers` | the triggers of the tables and views whose constraints `table_constraints` lists to it; `action_condition` is `NULL` unless it owns the table, and so is `action_statement` for an action written in place rather than as `EXECUTE FUNCTION` |
| `nusadb_policies` | the policies of the tables `tables` lists to it |
| `nusadb_matviews` | the materialized views `tables` lists to it; `view_definition` is `NULL` unless it owns the materialized view |
| `nusadb_comments` | the comments on what the views above list to it, and every comment on a type or a domain |
| `user_defined_types`, `attributes` | every composite type: types carry no privileges |

A definition (a view's or materialized view's query, a routine's body, a CHECK clause, a trigger's
`WHEN` condition or action) is read at the transaction's snapshot, and shown to a role that owns its
object both as last committed and at that snapshot. In a `REPEATABLE READ` or `SERIALIZABLE`
transaction, an object dropped since the snapshot and made again by another role is listed under
its new owner's rules with its definition `NULL`.

`information_schema.triggers (trigger_catalog, trigger_schema, trigger_name, event_manipulation,
event_object_catalog, event_object_schema, event_object_table, action_order, action_condition,
action_statement, action_orientation, action_timing, action_reference_old_table,
action_reference_new_table, action_reference_old_row, action_reference_new_row, created)` has one
row for each event a trigger fires on, so `BEFORE INSERT OR UPDATE` gives an `INSERT` row and an
`UPDATE` row. `action_order` is the trigger's place, from 1, among the triggers of its table that
fire on the same event with the same `action_timing` (`BEFORE`, `AFTER` or `INSTEAD OF`) and
`action_orientation` (`ROW` or `STATEMENT`), in the order of their names. `action_condition` is the `WHEN` condition and `action_statement` the action, such as
`EXECUTE FUNCTION note()`; the `action_reference_*` columns and `created` are `NULL`.

`information_schema.nusadb_policies (table_catalog, table_schema, table_name, policy_name,
permissive, roles, command, using_clause, check_clause)` has one row per row-level security
policy: `permissive` is `PERMISSIVE` or `RESTRICTIVE`, `roles` the roles it applies to as a text
array (`{public}` for every role), `command` `ALL`, `SELECT`, `INSERT`, `UPDATE` or `DELETE`, and
`using_clause` and `check_clause` its `USING` and `WITH CHECK` expressions, `NULL` when it has none.
Only the table's owner or a superuser may create a policy; this view lets the roles that work
with a table read the policies on it. `information_schema.nusadb_matviews (table_catalog, table_schema,
table_name, view_definition)` has one row per materialized view, with its query.

`schemata.schema_owner` names each schema's owner (`nusadb-root` for `information_schema`, for a
schema no role was made owner of, and for `public` unless the database was created with another
owner of it, see [Access control](#access-control)). The privilege views, `view_table_usage`,
`view_column_usage`, `applicable_roles` and `enabled_roles` follow the rules given with each below.
The `nusadb_*` catalogs are read by superusers only, except `nusadb_sessions` (see below) and
`nusadb_settings`, which any role reads (see [Session settings](#session-settings)).

`information_schema.column_privileges (grantor, grantee, table_catalog, table_schema, table_name,
column_name, privilege_type, is_grantable)` lists each privilege on a column: one granted on the
column (`GRANT SELECT (email) ON customers TO auditor`) and, for each column of its table, one of
`SELECT`, `INSERT`, `UPDATE` or `REFERENCES` granted on the whole table. A grant on a column is not
listed in `information_schema.table_privileges`. `information_schema.schema_privileges (grantor,
grantee, catalog_name, schema_name, privilege_type, is_grantable)` lists `USAGE` and `CREATE`
granted on schemas, and the `CREATE` on `public` that `PUBLIC` holds in a database that gives it to
every role, until `REVOKE CREATE ON SCHEMA public FROM PUBLIC` (grantor `nusadb-root`, or the role
that ran `GRANT CREATE ON SCHEMA public TO PUBLIC`). A grant to `PUBLIC` has grantee `public`, as in
`table_privileges`. Like `table_privileges`, both list to a
superuser every grant, and to any other role the grants to `PUBLIC`, to a role it acts as (itself
or a role it is a member of), and the ones such a role made. The owner of a table or view holds
every privilege on it without a grant, and `table_privileges` lists each of them (`SELECT`,
`INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `REFERENCES`, `TRIGGER`) with the owner as both grantor
and grantee and `is_grantable` `YES`; `column_privileges` lists the owner's `SELECT`, `INSERT`,
`UPDATE` and `REFERENCES` on each column the same way. These rows are listed to the owner, to a
role that inherits the owner's privileges, and to a superuser: a role that holds the owner without
inheriting it (`NOINHERIT`) sees them only after `SET ROLE` to the owner, which is also when it may
use them. A grant an owner made to itself is folded into these rows. A materialized view is not
listed.

`information_schema.view_table_usage (view_catalog, view_schema, view_name, table_catalog,
table_schema, table_name)` lists each table and view that a plain view's own text reads, and
`information_schema.view_column_usage` (the same columns and `column_name`) each column of a table
or view it reads, by name or through `*`. Both are worked out from the view's text the way the
engine reads the view, so a name resolves to the schema it reads (`app.t` and `public.t` are told
apart) and a dropped view or table takes its rows with it; what a view reads through another view
is that view's. A row is shown to the owner of the table or view it names as used (and to a role
that is a member of that owner), whoever owns the view; a superuser sees all. A materialized view
that a plain view reads is listed like a table it reads; the query of a materialized view itself
is not listed.

`information_schema.routine_table_usage (specific_catalog, specific_schema, specific_name,
routine_catalog, routine_schema, routine_name, table_catalog, table_schema, table_name)` lists no
rows: a function's or procedure's body is text the engine reads each time the routine runs, so no
table is recorded as one it depends on, and a table its body reads can be dropped (a later call then
fails with `42P01`).

Every `*_catalog` column of `information_schema` (`table_catalog`, `constraint_catalog`,
`sequence_catalog`, `catalog_name`, ...) holds the database the session is connected to, as
`current_database()` names it.

`information_schema.columns` lists the columns of tables, materialized views and plain views, each
to the roles that may see it (see above). After `column_default` it has `udt_catalog`, `udt_schema`
and `udt_name`, which name the column's type: a built-in type by its short name (`int4`, `int8`,
`varchar`, `bpchar`, `numeric`, `text`, `bool`, `timestamptz`, `_int4` for `INT[]`, ...) with
`udt_schema` `NULL`, as built-in types belong to no schema, and an enum by its own name and schema
(with `data_type` `USER-DEFINED`). A column of a domain is listed with the domain's base type.
`is_identity` is `YES` for a `GENERATED ALWAYS AS IDENTITY` or `GENERATED BY DEFAULT AS IDENTITY`
column, with `identity_generation` `ALWAYS` or `BY DEFAULT`, and `NO` (`identity_generation`
`NULL`) for every other column, a `SERIAL` one included; an identity column's `column_default`
still shows the `nextval('<sequence>')` it draws from. A plain view's column has the type of its
expression (a count, a sum of integers, `row_number()` and `rank()` are `bigint`), the declared
type of the table column it reads directly (`VARCHAR(5)` with its length, an enum with its name),
or the type a `CAST` computing it names, with its length, precision and scale, and `is_nullable`
`YES`. A column it reads directly from another view, a materialized view or a derived table has
that column's type, the length, precision and scale a `CAST` gave it included, through any depth
of views. `SHOW COLUMNS FROM` a view lists the same types.

`information_schema.parameters` lists one row per parameter of each function and procedure a role
may call (`EXECUTE`, which every role holds on every routine until it is revoked from `PUBLIC`) or
owns: `specific_schema` and `specific_name` (the routine's schema and name, unique in its schema),
`ordinal_position` from 1, `parameter_mode` (`IN`, `OUT` or `INOUT`), `parameter_name`,
`data_type`, `character_maximum_length`, `numeric_precision`, `numeric_scale` and the `udt_*`
columns as in `information_schema.columns`; `is_result` and `as_locator` are `NO` and
`parameter_default` is `NULL`. A routine stored by an earlier release without parameter types has
`data_type` and `udt_name` `NULL` for its parameters. With the types, a routine can be declared again
from the catalog: `CREATE OR REPLACE FUNCTION f(x integer, y text) ...`.

`SHOW COLUMNS` returns `column`, `type` and `nullable` for a table or a materialized view, to a
role that holds some privilege on it, and for a plain view the columns `SELECT * FROM` it reads,
each nullable, to a role that holds some privilege on the view and may read it (which reads the
view's tables as that role); any other role is refused with `42501`, naming the view alone. A
plain view's column types are the types of its expressions (a `VARCHAR` column shows as `TEXT`
there; `information_schema.columns` keeps its declared type). The `nusadb_*` catalogs below exist in every database, a new one included, and a catalog
nothing has been stored in yet has no rows; a name that is not one of them (`nusadb_matvewz`) is
refused with `42P01`. They are read in the default schema, bare or as `public.nusadb_roles`. Flags
are `BOOLEAN` and counts integers:

| catalog | columns |
| --- | --- |
| `nusadb_roles` | `name`, `superuser`, `login`, `createdb`, `createrole`, `inherit`, `builtin` (BOOLEAN each) |
| `nusadb_role_members` | `role`, `member`, `admin` (BOOLEAN) |
| `nusadb_privileges` | `grantee`, `kind`, `object`, `privilege`, `grantor`, `grantable` (BOOLEAN) |
| `nusadb_column_privileges` | `grantee`, `object`, `column`, `privilege`, `grantor`, `grantable` (BOOLEAN) |
| `nusadb_owners` | `kind`, `object`, `owner` |
| `nusadb_triggers` | `name`, `table`, `timing`, `events`, `for_each`, `when`, `action`, `enabled` (BOOLEAN), `schema` |
| `nusadb_policies` | `table`, `name`, `command`, `roles`, `using`, `check`, `permissive` (BOOLEAN), `schema` |
| `nusadb_rls` | `table`, `schema` |
| `nusadb_functions` | `name`, `param_count` (INTEGER), `param_names`, `body`, `language`, `return_type`, `schema`, `param_types` (TEXT[]), `volatility`, `strict` (BOOLEAN) |
| `nusadb_procedures` | `name`, `param_count` (INTEGER), `out_params`, `param_names`, `body`, `schema`, `params`, `param_modes` (TEXT[]), `param_types` (TEXT[]) |
| `nusadb_matviews` | `name`, `def`, `schema` |
| `nusadb_partitions` | `role`, `table`, `aux`, `kind`, `payload` |
| `nusadb_inheritance` | `child`, `parent`, `seq` (INTEGER) |
| `nusadb_dependencies` | `kind`, `schema`, `relation`, `name`, `routine_kind`, `routine_schema`, `routine_name`, `routine_args`, `source` |
| `nusadb_sequences` | `name`, `start`, `increment`, `min_value`, `max_value` (BIGINT each), `cycle` (BOOLEAN) |
| `nusadb_temp_sequences` | `schema`, `name`, `txn` (INTEGER) |
| `nusadb_indexes` | `schema`, `table`, `name`, `unique` (BOOLEAN), `method`, `definition`, `constraint` |
| `nusadb_table_partitions` | `parent_schema`, `parent`, `schema`, `partition`, `strategy`, `key`, `bound` |
| `nusadb_table_stats` | `schema`, `table`, `estimated_rows`, `analyzed_rows`, `size_bytes`, `changes_since_analyze` (BIGINT each) |
| `nusadb_relation_sizes` | `schema`, `table`, `name`, `kind`, `pages`, `size_bytes` (BIGINT each) |
| `nusadb_databases` | `name`, `owner` (NULL when none is recorded) |
| `nusadb_prepared_xacts` | `transaction`, `gid`, `prepared`, `owner`, `database` |
| `nusadb_sessions` | `pid` (BIGINT), `user_name`, `database`, `client_addr`, `backend_start`, `xact_start`, `query_start` (TIMESTAMPTZ each), `state`, `query` |

`nusadb_indexes` lists every index of every table, materialized view and vector column: its
`method` (`btree`, `hash`, `brin`, `gin`, `gist`, `spgist` as declared, or `hnsw`), the
`constraint` it belongs to (a primary key, unique, exclusion or foreign key constraint, named as
`information_schema.table_constraints` names it; `NULL` for an index made by `CREATE INDEX`) and
its `definition`: the `CREATE INDEX` statement that makes it again, with its keys and their order
(`DESC`, `NULLS FIRST`, `NULLS LAST`), key expressions, operator class (a vector index's), `INCLUDE`
columns, `NULLS NOT DISTINCT` and `WHERE` clause:

```sql
SELECT definition FROM nusadb_indexes WHERE "table" = 'orders';
-- CREATE INDEX orders_big ON public.orders USING btree (customer) WHERE (total > 1000)
-- CREATE INDEX orders_nulls ON public.orders USING btree (total DESC)
```

A key's order is written as the shortest form that means it: `NULLS FIRST` is the default for a
`DESC` key and `NULLS LAST` for an ascending one, so `(total DESC NULLS FIRST)` reads `(total
DESC)`.

Dropping an index made by `CREATE INDEX` and running its `definition` gives back the same row and
the same index. An index of a constraint is made again with the constraint instead, and its keys
are always ascending. The order and method of a key stay with the index through `TRUNCATE`,
`REINDEX`, renaming its table or a column and changing a column's type, and go with the index
whenever it is dropped, by `DROP INDEX` or with its table, schema, column or partitioned table's
index. The order of a
key and a `gin`, `gist` or `spgist` method of an index made by a release before 0.1.0-beta.22 were
not kept, so its definition shows its keys ascending and its method as the one the index was built
with (`btree` for `gin`, `gist` and `spgist`), as it does for an index such a release dropped and
made again under the same name; a partitioned table's index is defined on the table, and building it there builds
it on the partitions too.

`nusadb_table_partitions` has one row for each partition: the partitioned table and the partition,
each with its schema, the partitioned table's `strategy` (`RANGE`, `LIST` or `HASH`) and `key` as
`PARTITION BY` declares them (`d, n`, `(lower(t))`), and the partition's `bound` as the clause that
declares it: `FOR VALUES FROM (0) TO (10)` (with `MINVALUE` / `MAXVALUE`), `FOR VALUES IN ('a',
'b')`, `FOR VALUES WITH (MODULUS 4, REMAINDER 1)` or `DEFAULT`. A sub-partitioned partition is
listed as a partition of its parent and as the parent of its own partitions. `nusadb_partitions`
keeps the stored form of the same facts: a parent row (`role` `parent`, its key columns in `aux`,
its strategy in `kind`) and a partition row (`role` `part`, the parent in `aux`, the bound's kind
and its encoded `payload`), each table named `schema.name`, bare in the default schema.

`nusadb_table_stats` has one row for each table and materialized view, with numbers that are
estimates, not counts taken by the query that reads them:

- `estimated_rows` is the engine's running count of the table's live rows, which every committed
  insert and delete moves; the first read after the server starts counts the rows once. It can be
  off by the rows of transactions that commit while it is being counted.
- `analyzed_rows` is the live row count the last `ANALYZE` (by hand or by the background worker,
  see [Maintenance](#maintenance)) measured, and `size_bytes` the bytes the rows that `ANALYZE` read
  take as stored, rounded up to whole 8 KiB pages. Both are as of that `ANALYZE` and `NULL` before
  the first one; `size_bytes` is also `NULL` for statistics taken by a release before 0.1.0-beta.22,
  until the table is analyzed again. The size counts the live rows only: not the versions waiting
  to be reclaimed, not the indexes, not the page and log overhead on disk.
- `changes_since_analyze` counts the rows inserted, updated or deleted since that `ANALYZE` (since
  the table was created when it has none), the number the background worker compares to decide
  when to analyze the table again. The count is kept in memory only: it starts again at 0 when the
  server starts.

`nusadb_relation_sizes` has one row for each table and materialized view (`kind` `table`, `name`
the table again) and one for each of its indexes (`kind` `index`), with the 8 KiB pages it takes
in the database right now and `size_bytes`, those pages in bytes. A table's pages are its rows'
tree, the pages of rows larger than a page included, and none of its indexes'; add the rows of
its indexes for the whole table:

```sql
SELECT "table", sum(size_bytes) FROM nusadb_relation_sizes WHERE schema = 'public'
GROUP BY "table" ORDER BY 2 DESC;
```

The numbers are counted when the catalog is read: every page of every table is visited, so
reading it costs about what reading each table once does (about half a second for a table of
1.4 GB read from disk), and pages read may push others out of the page cache. A table is walked
a few hundred pages at a time, and writers and scans of the database get in between, so they
wait a few milliseconds at most; a table written while it is counted gets a count from somewhere
in between, so the numbers are approximate on a busy database. The read is one statement, so
for its length it is a running transaction: a `CHECKPOINT` issued meanwhile is refused, and when
the background worker holds new transactions back for a checkpoint, the tables not yet counted
show `pages` and `size_bytes` as NULL so the statement ends and lets the checkpoint run (read the
catalog again for them). An index counts only its upper levels and is cheap. A dropped table
or index leaves the list once its drop commits, and `TRUNCATE` starts a table's count again, while
the data directory keeps their space until a checkpoint gives it back (see
[deployment](deployment.md#table-data-a-page-cache-over-the-checkpoint-image)). Index entries too
large for a page, kept in memory, and vector indexes, which live in memory, are not counted.

`nusadb_roles` lists the built-in superuser `nusadb-root` too, with every attribute and `builtin`
true; every role created has `builtin` false. A function's `param_count` counts its parameters and
`param_names` joins their names with commas; `param_types` holds each parameter's type in order,
as the function was declared with it (`{INT,"NUMERIC(10,2)"}`). `volatility` is `immutable`,
`stable` or `volatile` and `strict` is true for a function declared `STRICT` (or `RETURNS NULL ON
NULL INPUT`); a function an earlier release stored without them shows `volatile` and false, the
rules it runs with. A function declared `RETURNS trigger` has `return_type` `TRIGGER`. A release
before 0.1.0-beta.28 stored such a function with return type `TEXT`; it is listed as `TRIGGER` when
it is a NusaScript function returning `TEXT` that a trigger runs or whose body has a `RETURN NEW`
or `RETURN OLD`. `information_schema.routines` shows the same facts in its own words: `data_type`
`trigger`, `is_deterministic` `YES` for an `IMMUTABLE` function, `is_null_call` `YES` for a strict
one, and `security_type` `INVOKER`, since a routine always runs with its caller's rights; a
procedure has `is_deterministic` `NO` and `is_null_call` `NULL`. A procedure's `param_count` counts
its input (`IN`, `INOUT`) parameters, `out_params` and `param_names` name its output and input
ones, and `param_modes` and `param_types` hold the mode (`IN`, `OUT`, `INOUT`) and the type of
each parameter in order; `params` is the stored form of the same list. A routine an earlier
release stored without types has `param_types` `NULL` (for a procedure, `NULL` elements), and
one stored before routines had schemas is in `public`. A row an earlier release stored without a
later column shows `NULL` there, except a missing `schema`, which is `public`. `nusadb_matviews`
names each materialized view by its `schema` and its `name` in it.
Each catalog is stored as a table of its name, every column text, made by the first statement
that writes it; a query reads the catalog's view of that table, while a superuser's `INSERT`,
`UPDATE` or `DELETE` writes the table itself. Only a superuser may read a `nusadb_*` catalog; every other role uses
`information_schema`. `nusadb_dependencies` holds one row for each stored definition and function
it calls: `kind` is `view`, `materialized view`, `policy`, `trigger`, `column default`, `generated
column`, `check constraint`, `index` or `domain`; a definition of a table has the table's `schema`
and name in `relation` and its own name (a column's, for a default) in `name`, a view, a
materialized view or a domain its schema in `schema` and its name in `name` (a row a release before
0.1.0-beta.28 wrote left `schema` empty and held `schema.name` in `name`; it is shown the same way); `routine_kind` is `function`, and `routine_schema` and `routine_name` name the function,
`routine_args` its parameter types, and `source` a digest of the text the row was recorded from. A
definition whose text does not analyze when its calls are recorded also has a row whose
`routine_kind` is `unresolved` and which names no routine. A definition is analyzed when it is made,
so such a row belongs to a definition in a database an earlier release wrote: a view, a materialized
view, a policy or a trigger's `WHEN` that names a function or a relation that does not exist. It is
analyzed again as the database opens, when its table changes and whenever a function is created.
A database an earlier release wrote
has its definitions recorded as it opens. `nusadb_rls` holds one row for each table whose row-level security is
enabled (`ALTER TABLE ... ENABLE ROW LEVEL SECURITY`), and none once it is disabled or the table is
dropped; a row an earlier release wrote names no schema (`NULL`) and covers the tables of that name
in every schema. `nusadb_rls_force (schema, table)` holds one row for each table whose owner is
subject to its policies (`ALTER TABLE ... FORCE ROW LEVEL SECURITY`), and none once it is
`NO FORCE` again or the table is dropped. `nusadb_role_members` holds one row for each membership a `GRANT role TO member`
made: `member` is a member of `role`, and `admin` is true when it was granted `WITH ADMIN OPTION`,
else false. The `nusadb_` prefix is reserved for any other role in the names of tables,
views, materialized views, sequences and indexes too, in every schema, including the index of a
primary key, unique or exclusion constraint: creating one so named is refused with `42501`. A sequence name that is already taken
answers as any other taken name does (`42P07`, or a notice and nothing done with `IF NOT EXISTS`),
once the role may create in the schema. Three are views every role may read: `nusadb_databases`;
`nusadb_prepared_xacts`, which shows a superuser every prepared transaction of the database and
any other role its own; and `nusadb_sessions`, described below. A catalog that has never been
written to may not exist yet, in which case selecting from it reports `42P01`.

`nusadb_sessions` lists the server's sessions as they stand when the statement reading it starts.
A superuser sees every session of the server, in every database. Any other role sees the sessions
of its own database whose role is itself or a role whose privileges it inherits; it does not see a
superuser's session, nor the sessions of a role it is a member of without inheriting. A session's
role, in `user_name`, is the role it logged in as, which `SET ROLE` does not change; the role
reading the view is the one its statement acts as, so after `SET ROLE` it sees what that role
sees. `pid` is the session's process id, the one its cancel key carries and `nusadb_backend_pid()`
returns. `client_addr` is the client's address and port (`NULL` for a session that did not come
over the network), `backend_start` when the session connected, `query_start` when its last
statement started and `query` that statement's text, cut to its first 1024 bytes. `state` is
`active` while a statement runs, `idle` between statements, `idle in transaction` inside a
transaction block and `idle in transaction (aborted)` inside one that failed. `xact_start` is when
the session's open transaction began (its `BEGIN`, or the running statement's start in
autocommit) and `NULL` when it has none, so the sessions holding a transaction open the longest
come first in `ORDER BY xact_start`. The view is read where a query names it in its `FROM` list, a
join or a derived table there; named elsewhere (a subquery in `WHERE`, a `WITH` query, a view's
definition) it is refused, `42501` for a role that is not a superuser.

In `nusadb-cli`, `\dt` runs `SHOW TABLES`, `\d name` runs `SHOW COLUMNS FROM name`, and `\l` lists
databases.

---

## Functions

Every name below is callable today. Signatures follow the usual conventions; where NusaDB's differs
it is noted.

### String

`length`, `char_length`, `character_length`, `octet_length`, `bit_length`, `upper`, `lower`,
`initcap`, `substr`, `substring`, `left`, `right`, `replace`, `translate`, `lpad`, `rpad`, `ltrim`,
`rtrim`, `btrim`, `trim`, `repeat`, `reverse`, `concat`, `concat_ws`, `format`, `split_part`,
`strpos`, `starts_with`, `ascii`, `chr`, `quote_literal`, `quote_nullable`, `quote_ident`,
`parse_ident`, `encode`, `decode`, `convert_to`, `convert_from`, `get_byte`, `set_byte`, plus the
syntax forms `POSITION(x IN s)`, `OVERLAY(s PLACING r FROM n [FOR l])`, `SUBSTRING(s FROM n FOR l)`,
`TRIM([LEADING | TRAILING | BOTH] c FROM s)`.

Regular expressions: `regexp_replace`, `regexp_match`, `regexp_matches`, `regexp_like`,
`regexp_count`, `regexp_instr`, `regexp_substr`, `regexp_split_to_array`, `regexp_split_to_table`.

`encode` / `decode` accept `base64`, `hex` and `escape`. `convert_to` / `convert_from` accept `UTF8`.

`upper`, `lower` and `initcap` map each character to one character: a character whose case
mapping is longer than one character keeps its own (`upper('ß')` is `ß`).

### Numeric

`abs`, `round`, `trunc`, `ceil`, `ceiling`, `floor`, `sign`, `mod`, `div`, `power`, `pow`, `sqrt`
(also the prefix `|/` operator; `||/` is `cbrt`),
`cbrt`, `exp`, `ln`, `log` (`log(x)` is base 10, `log(b, x)` is base `b`; `ln`, `log` and `log10`
of an integer return `DOUBLE PRECISION`, of a `NUMERIC` a `NUMERIC`), `log10`, `sin`, `cos`,
`tan`, `cot`, `asin`, `acos`, `atan`, `atan2`, `sinh`, `cosh`, `tanh`, `asinh`, `acosh`, `atanh`,
`degrees`, `radians`, `pi`, `gcd`, `lcm`, `factorial`, `bit_count`, `to_hex`, `to_number`,
`width_bucket`, `scale`, `min_scale`, `trim_scale`, `isfinite`, `random`, `setseed`.

### Conditional

`coalesce`, `nullif`, `greatest`, `least`, `nvl`, `ifnull`, `num_nulls`, `num_nonnulls`, `CASE`,
`CAST(x AS type)`, `x::type`, `TRY_CAST(x AS type)` (NULL instead of an error).

### Date and time

`now`, `transaction_timestamp`, `statement_timestamp`, `clock_timestamp`, `current_timestamp`,
`current_date`, `current_time`, `localtimestamp`, `localtime`, `date_trunc`, `date_part`, `EXTRACT(field FROM x)`, `date_bin`,
`age`, `to_char`, `to_date`, `to_timestamp`, `make_date`, `make_time`, `make_timestamp`,
`make_timestamptz`, `make_interval` (positional or named: `make_interval(days => 5)`),
`justify_days`, `justify_hours`, `justify_interval`,
`x AT TIME ZONE zone`.

`to_char` of a `TIMESTAMPTZ` (or a `DATE`) renders the session's zone with `OF` (its offset,
`+07` or `-03:30`), `TZH` (offset hours), `TZM` (offset minutes) and `TZ` / `tz` (the zone's
abbreviation, `UTC` or `GMT`, or its offset for a fixed-offset zone). A `TIMESTAMP` has no zone:
`OF` and `TZH` render `+00`, `TZM` `00`, and `TZ` nothing.

`EXTRACT` fields: `year`, `quarter`, `month`, `week`, `day`, `hour`, `minute`, `second`, `dow`,
`isodow`, `doy`, `isoyear`, `epoch`, `decade`, `century`, `millennium`, `microseconds`,
`milliseconds`, `julian`, `timezone`, `timezone_hour`, `timezone_minute`. `date_trunc` accepts the
units from `microseconds` up to `millennium` and truncates a `TIMESTAMP`, `TIMESTAMPTZ`, `TIME` or
`INTERVAL`, keeping its type (`week` is refused for a `TIME` or an `INTERVAL`).

The clock functions read three different instants:

| Function | Instant |
| --- | --- |
| `now()`, `transaction_timestamp()`, `current_timestamp`, `current_date`, `current_time`, `localtimestamp`, `localtime` | the start of the current transaction, the same in every statement of it |
| `statement_timestamp()` | the start of the current statement, the same for every row it touches and every trigger, procedure body or function it runs |
| `clock_timestamp()` | the wall clock at the moment of the call |

Outside an explicit transaction every statement is its own transaction, so `now()` and
`statement_timestamp()` agree. Inside `BEGIN` ... `COMMIT`, or in one query string holding several
statements (which run as one implicit transaction), `now()` keeps the transaction's start while
`statement_timestamp()` moves on with each statement, so every row the transaction writes with
`DEFAULT now()` carries the same time.

`clock_timestamp()` changes within a statement and from row to row. It is never folded into a
constant or served from the result cache. The same holds for `uuidv7()`.

```sql
BEGIN;
SELECT now() AS txn_start, statement_timestamp() AS stmt_start, clock_timestamp() AS at_call;
SELECT now() AS txn_start, statement_timestamp() AS stmt_start;  -- same txn_start, later stmt_start
COMMIT;
SELECT g, clock_timestamp() FROM generate_series(1, 3) AS g;  -- a later value on each row
```

#### Volatility

Every built-in function belongs to one of three classes, which decide where it may be used:

- **Immutable**: the same arguments always give the same result (`lower`, `abs`, `date_trunc`,
  `age(end, start)` and most others).
- **Stable**: fixed within a statement or transaction but not across them or across sessions: the
  transaction clock (`now()`, `current_timestamp`, `current_date`, `current_time`, `localtimestamp`, `localtime`,
  `statement_timestamp()`), `age(value)`, `current_user`, `session_user`, `current_setting`,
  `current_database`, `current_schema`, `version()`, `nusadb_backend_pid()`.
- **Volatile**: may change on every call: `clock_timestamp()`, `random()`, `setseed()`,
  `gen_random_uuid()` and `uuid_generate_v4()`, `uuidv7()`, `nextval`, `currval`, `setval`, the
  advisory-lock functions and `nusadb_cancel_session()`.

An index key expression, a partial-index `WHERE` predicate, an exclusion constraint and a
generated column may call only immutable built-ins. A built-in that is not immutable is refused
with `42P17`, and so is a user-defined function not declared `IMMUTABLE` (a function is `VOLATILE`
unless it says otherwise, see [Functions](#functions)); a user-defined function declared
`IMMUTABLE` is refused there too, with `0A000`, because these definitions are evaluated where no
user-defined function is resolved. A `CHECK` constraint, on a table or a domain, may not call a
volatile built-in (`42P17`), but it may call a stable one: `CHECK (placed <= now())` is accepted
and tests each row against the time of the transaction that writes it. Such a check is not re-run
later, so rows already stored stay valid as time moves on. A partition key is stricter: it accepts
immutable built-ins only, and no user-defined functions.

These rules apply when an object is created. An index, generated column, `CHECK` constraint or
domain that an earlier release accepted keeps loading and working as before. The error names a
function the way it is written: `current_user`, `current_date`, `localtime` and the other keyword
forms without parentheses, everything else as `random()`.

### JSON

`to_json` and `to_jsonb` of a row give an object, as `row_to_json` does: `to_jsonb(ROW(1, 'x'))` is
`{"f1": 1, "f2": "x"}`, and `to_jsonb(t)` of a table or alias in the `FROM` clause keys the
columns by name (a column named `t` is read as that column).

The `json_*` functions and the `->`, `->>`, `#>` and `#>>` operators on a `json` value read its
text in the order written. `json_each`, `json_each_text` and `json_object_keys` list a key given
twice twice; `->`, `->>` and `json_extract_path` take its last value. The parts they return are
`json` values as written (`'{"a": [1,  2]}'::json -> 'a'` is `[1,  2]`). The builders and
aggregates write `json` in this layout, and keep a `json` argument as written:

| Call | Result |
|---|---|
| `json_build_object('a', 1, 'b', 'x')` | `{"a" : 1, "b" : "x"}` |
| `json_build_array(1, 'x')` | `[1, "x"]` |
| `json_object('{a,1}')` | `{"a" : "1"}` |
| `row_to_json(ROW(1, 'x'))` | `{"f1":1,"f2":"x"}` |
| `json_agg(v)` | `[1, 2]` |
| `json_object_agg(k, v)` | `{ "x" : 1, "y" : 2 }` |
| `json_strip_nulls('{"a": null, "b" : 1}')` | `{"b":1}` |

The `jsonb_*` functions read and write the parsed value (`jsonb_build_object('b', 1, 'a', 2)` is
`{"a": 2, "b": 1}`). An operator or function that only `jsonb` has (`@>`, `<@`, `?|`, `?&`, `||`,
`-`, `#-`, `jsonb_set`, `jsonb_each`, `jsonb_path_query` and the others) also takes a `json` value
and reads it as the `jsonb` value it spells, so `'{"k": 1, "k": 2}'::json @> '{"k": 1}'` is false.

Scalar: `json_typeof`, `json_array_length`, `to_json`, `to_jsonb`, `row_to_json`,
`json_build_object`, `json_build_array`, `json_object`, `json_set`, `jsonb_set`, `jsonb_set_lax`,
`json_insert`, `json_strip_nulls`, `json_pretty`, `json_extract_path`, `json_extract_path_text`,
`json_path_exists`, `json_path_match`, `json_path_query_first`, `json_path_query_array`,
`jsonb_exists`. Every `json_*` name has a `jsonb_*` twin.

A bare `NULL` value in `json_build_object` or `json_build_array` becomes JSON `null`; a `NULL` key
is refused. A number or a boolean casts to the JSON scalar it spells (`CAST(1 AS jsonb)` is `1`); a
text value casts by parsing it as a JSON document, so a JSON string needs its quotes
(`CAST('"x"' AS jsonb)`).

Set-returning: `json_array_elements`, `json_array_elements_text`, `json_each`, `json_each_text`,
`json_object_keys`, `json_path_query` (and their `jsonb_*` twins). `json_array_elements` and
`json_array_elements_text` of a value that is not an array raise `22023` ("cannot call
json_array_elements on a non-array", or "on a scalar"); releases before 0.1.0-beta.28 returned no
rows, as `jsonb_array_elements` still does.

Aggregates: `json_agg`, `jsonb_agg`, `json_object_agg`, `jsonb_object_agg`.

### Arrays

`cardinality`, `array_length`, `array_lower`, `array_upper`, `array_dims`, `array_ndims`,
`array_fill`, `array_append`, `array_prepend`, `array_cat`, `array_position`, `array_positions`,
`array_remove`, `array_replace`, `array_to_string`, `string_to_array`, `string_to_table`,
`trim_array`, `unnest`, `generate_series`, and the aggregate `array_agg`.

### Ranges

`int4range`, `int8range`, `numrange`, `daterange`, `tsrange`, `tstzrange` (each takes
`(low, high [, bounds])` with bounds `'[)'`, `'(]'`, `'[]'`, `'()'`), `lower`, `upper`, `lower_inc`,
`upper_inc`, `lower_inf`, `upper_inf`, `isempty`, `range_merge`.

### Network

`host`, `masklen`, `family`, `network`, `broadcast`, `netmask`, `hostmask`, `set_masklen`,
`abbrev`, `inet_merge`, `inet_same_family`, `macaddr8_set7bit`.

### Bit strings and bytes

`get_bit`, `set_bit`, `get_byte`, `set_byte`, `bit_length`, `bit_count`.

### Geometry

`point`, `box`, `area`, `center`, `height`, `width`, `radius`, `diameter`, `npoints`, `isopen`,
`isclosed`.

### XML

`xmlcomment`, `xmlconcat`, `xml_is_well_formed`, `xml_is_well_formed_document`,
`xml_is_well_formed_content`.

### Vectors

`l1_distance`, `l2_distance`, `cosine_distance`, `inner_product`, `vector_dims`, `vector_norm`.

### Full-text search

`to_tsvector`, `to_tsquery`, `plainto_tsquery`, `phraseto_tsquery`, `tsquery_phrase`, `ts_rank`,
`ts_rank_cd`, `setweight`, `strip`,
`numnode`, `rrf_score`.

### Hashing, encryption, identifiers

`md5` (hex text), `sha224`, `sha256`, `sha384`, `sha512` (binary digests; wrap in `encode(..., 'hex')`
for text), `encrypt(value, key)` and `decrypt(value, key)` (deterministic AES-256-GCM-SIV, hex
ciphertext), `gen_random_uuid` (also `uuidv4` and `uuid_generate_v4`), `uuidv7`,
`uuid_extract_timestamp`, `uuid_extract_version`.

`uuidv7()` returns a version 7 UUID: a 48-bit Unix millisecond timestamp, a 12-bit fraction of the
millisecond, and 62 random bits from the operating system's secure random source. Values sort by
creation time, which keeps a `UUID PRIMARY KEY DEFAULT uuidv7()` index append-friendly. Each call
returns a value greater than every earlier call in the server process, so values grow within a
statement, a transaction and a session, even within one millisecond: when the clock has not moved
on, the 12-bit fraction is counted up instead, carrying into the millisecond field if it fills.
`uuidv7(shift)` moves the embedded timestamp by an interval (`uuidv7(INTERVAL '-1 hour')`); a
shift outside the range a UUID can hold is an error. `uuid_extract_timestamp(u)` returns the
timestamp of a version 1 or version 7 UUID as `TIMESTAMPTZ` (millisecond precision for version 7)
and NULL for other versions. `uuid_extract_version(u)` returns the version number as `SMALLINT`,
or NULL when the UUID is not of the standard variant.

```sql
CREATE TABLE events (id UUID PRIMARY KEY DEFAULT uuidv7(), body TEXT);
SELECT uuid_extract_timestamp(id), uuid_extract_version(id) FROM events ORDER BY id;
```

```sql
SELECT encode(sha256('secret'), 'hex') AS digest,
       decrypt(encrypt('card number', 'k3y'), 'k3y') AS round_trip;
```

### System

`version`, `current_user`, `current_role`, `session_user`, `user`, `current_database`,
`current_catalog`, `current_schema`, `current_setting(name [, missing_ok])`,
`set_config(name, value, is_local)` (see [Session settings](#session-settings)), `nusadb_typeof(expr)`,
`nusadb_backend_pid()`, `nusadb_cancel_session(pid)`, `nusadb_terminate_session(pid)`.
`nusadb_backend_pid()` is the process id of
the session's connection, a `BIGINT`: the `pid` it is listed under in `nusadb_sessions`.
`current_user`,
`current_role` and `user` name the role the statement acts as, which `SET ROLE` changes;
`session_user` names the role the session logged in as, which it does not. Written without
parentheses these are keywords only when bare: a column of the same name is read when it is
qualified (`t.session_user`) or quoted (`"session_user"`).

`nusadb_cancel_session(pid)` asks the session with process id `pid` to stop the statement it is
running, which then fails with `57014`, and returns `true`. The session stays connected. A session
that is waiting for its client has no statement to stop, and its next statement runs as usual; a
statement stopped inside a transaction block fails the block, which then waits for `ROLLBACK`. A
superuser may cancel the statement of any session of the server, in any database. Any other role
may cancel the statements of the sessions of its own database whose role (their `user_name` in
`nusadb_sessions`) is itself or a role whose privileges it inherits, unless that role is a
superuser: for a superuser's session, or a session of
a role it does not hold, the call is refused with `42501`. A `pid` that no session of its database
has (for a superuser, no session of the server) gives `false` and a `WARNING`. The role that decides
is the one the statement acts as, so after `SET ROLE` it is that role's. The caller's own `pid`
stops the calling statement itself (`57014`), and `NULL` gives `NULL`. The call acts each time it
runs: called for every row of a query, it acts for each row, and a plan that calls it is never
kept for reuse.

```sql
SELECT pid, nusadb_cancel_session(pid) FROM nusadb_sessions
WHERE state = 'active' AND query_start < now() - INTERVAL '5 minutes'
  AND pid <> nusadb_backend_pid();
```

`nusadb_terminate_session(pid)` ends the session with process id `pid` and returns `true`. The
session's client is sent `57P01` (`terminating connection due to administrator command`) and the
connection is closed; a statement it was running stops, and a transaction block it held open,
running or waiting for its client, is rolled back, releasing its locks. A session waiting for its
client in the middle of a `COPY ... FROM STDIN` ends the same way at once. A session whose client
does not take the output the server is sending (a large result or `COPY ... TO STDOUT` it never
reads) is given a few seconds, then its connection is dropped without the `57P01`, and its block is
rolled back. Who may end which session, and what an unknown `pid` or `NULL` gives, are as for
`nusadb_cancel_session`: refused with `42501` for a superuser's session or a session of a role the
caller does not hold, `false` and a `WARNING` for a `pid` not found. Called with its own `pid`, the
calling statement is not stopped: it runs to the end and returns its result, and then the session
ends with `57P01`. Once a session is told to end, nothing more of what it sent runs: the statements
left in a request of several, an `Execute` or a pipeline waiting for its `Sync`, are not run, and a
transaction they were part of is rolled back rather than committed.

```sql
SELECT pid, nusadb_terminate_session(pid) FROM nusadb_sessions
WHERE state = 'idle in transaction' AND xact_start < now() - INTERVAL '1 hour';
```

### Sequences

`nextval(name)`, `currval(name)`, `setval(name, value [, is_called])`. An unqualified name is the
session's temporary sequence of that name, else the sequence of the first schema of the
`search_path` that has one; in a routine's body it is the sequence the body was made over (see
[Routines and triggers](#routines-and-triggers)). `'app.seq'` names the
sequence of schema `app`. In a column default the name is looked up once, when the default is
declared, and stored schema-qualified (see
[Column defaults that draw from a sequence](#column-defaults-that-draw-from-a-sequence)). See
[Access control](#access-control) for the privileges each needs. `setval(name, value)` returns `value` and makes the next `nextval` return the value one increment
after it; with `is_called` `false`, as in `setval('invoice_no', 1, false)`, the next `nextval`
returns `value` itself.

A sequence does not roll back: a value `nextval` hands out stays used whether or not its
transaction commits. It is also never handed out twice, across a crash too. To keep that cheap,
`nextval` records a block of 32 values on disk at a time and hands out the rest of the block from
memory, so an identity or serial column filled by a large `INSERT` or `COPY` writes one record per
32 rows rather than one per row. When the server starts again, after a clean stop or a crash, the
sequence goes on after the block it had recorded: up to 31 numbers are skipped, as a rolled-back
transaction skips the ones it took. For the same reason a sequence close to its `MAXVALUE` (or
`MINVALUE`) when the server restarts can run out up to 31 values early.
A sequence declared `CYCLE` records every value instead, since a block cannot tell which round of
the cycle it was recorded in. `setval` and `ALTER SEQUENCE` record their value at once.

### Aggregates

`count`, `sum`, `avg`, `min`, `max`, `string_agg`, `group_concat`, `array_agg`, `json_agg`,
`jsonb_agg`, `json_object_agg`, `jsonb_object_agg`, `bool_and`, `every`, `bool_or`, `bit_and`,
`bit_or`, `bit_xor`, `stddev`, `stddev_samp`, `stddev_pop`, `variance`, `var_samp`, `var_pop`,
`corr`, `covar_pop`, `covar_samp`, `regr_count`, `regr_avgx`, `regr_avgy`, `regr_sxx`, `regr_syy`,
`regr_sxy`, `regr_slope`, `regr_intercept`, `regr_r2`.

With `WITHIN GROUP (ORDER BY ...)`: `percentile_cont`, `percentile_disc`, `mode`, and the
hypothetical-set forms `rank`, `dense_rank`, `percent_rank`, `cume_dist`.

Every aggregate accepts `DISTINCT`, `FILTER (WHERE ...)` and an inner `ORDER BY`.

---

## Operators

| Kind | Operators |
| --- | --- |
| Comparison | `=` `<>` `!=` `<` `<=` `>` `>=` `BETWEEN` `IN` `IS [NOT] NULL` `IS [NOT] DISTINCT FROM` `IS [NOT] TRUE / FALSE / UNKNOWN` |
| Logic | `AND` `OR` `NOT` |
| Arithmetic | `+` `-` `*` `/` `%` `^` and integer `&` `\|` `#` `<<` `>>` `~` |
| Text | `\|\|` `LIKE` `ILIKE` `SIMILAR TO` `~` `~*` `!~` `!~*` |
| JSON | `->` `->>` `#>` `#>>` `@>` `<@` (`?` via `jsonb_exists`) |
| Array | `@>` `<@` `&&` `\|\|` `= ANY(...)` `= ALL(...)` subscript `a[1]` |
| Range | `@>` `<@` `&&` `+` `*` `-` `<<` `>>` `-\|-` |
| Network | `<<` `<<=` `>>` `>>=` `&&` `+` `-` |
| Vector | `<->` `<=>` `<#>` `<+>` |
| Full text | `@@` |
| Geometry | `@>` `<@` `&&` |

The integer bitwise operators work on `SMALLINT`, `INTEGER` and `BIGINT`. `&`, `|` and `#` (XOR)
over two widths give the wider type. A shift keeps the type of the value shifted: bits shifted past
its width are dropped, and the shift count is taken modulo the width (64 for `BIGINT`, 32
otherwise), so `CAST(1 AS bigint) << 63` is the smallest `BIGINT` and `CAST(1 AS bigint) << 64` is
`1`. On an `INTEGER` the shift is 32-bit: `1 << 40` is `256`, so cast to `BIGINT` for a 64-bit shift
(`CAST(1 AS bigint) << 40`). An operand that does not fit the result's width, such as a
`sum(integer)` past 2^31, is refused with `22003` rather than truncated.

A bare `NULL` operand takes the type of the other operand. When the operator has no form for two
values of that type, it takes the type that makes the operator resolve instead: `ts + NULL` is a
`NULL` timestamp (`timestamp + interval`), and `INTERVAL '1 day' * NULL` a `NULL` interval.

A bare string literal beside a JSON document or an array is the document or array it spells, on
either side of `@>`, `<@` and array `&&`: `j <@ '{"a":1,"b":2}'` reads the literal exactly as
`j @> '{"a":1}'` does, and `'{1}' <@ ARRAY[1,2]` as `ARRAY[1] <@ '{1,2}'`. On the left of the
JSON-only operators `?`, `?&`, `#-` and `@?` it is the JSON document (`'{"a":1}' ? 'a'`); on the
left of `?|` and `-`, only when the right operand is a typed key (`'{"a":1}' ?| ARRAY['a']`,
`'{"a":1}' - 'a'::text`). A literal that is not valid JSON, or not a valid array of the element
type, is refused with `22P02`. With a bare literal on both sides, `?`, `?&`, `#-` and `@?` still
read the left one as the JSON document (`'{"a":1}' ? 'a'` is true, `'{"a":{"b":1}}' #- '{a,b}'` is
`{"a": {}}`), and `||` concatenates the two as text. The other pairs are refused (`42804`): `@>`,
`<@`, `&&`, `?|`, `-`, `->`, `->>`, `#>` and `#>>` give no type to read either literal as.

---

## Access control

Who may connect, and with which password, is decided by the server's `--auth-user` list (see
[deployment](deployment.md)); SQL roles decide what a connected user may do. Create a role with
the same name as each `--auth-user` entry, then grant it privileges. A user that authenticates but
has no role in the catalog can create tables only where it may create (see `CREATE` on `public`
below), and nothing else: reading or changing another role's table needs a grant either way. `PASSWORD` in `CREATE ROLE` is refused, because a password
set there would never be checked at login.

```sql
CREATE ROLE analyst LOGIN;
CREATE USER app;                            -- USER is ROLE with LOGIN on
CREATE ROLE readers;                        -- a group: NOLOGIN by default
ALTER ROLE analyst NOLOGIN;
ALTER ROLE analyst LOGIN;
ALTER ROLE readers RENAME TO report_readers;
ALTER ROLE report_readers RENAME TO readers;
GRANT readers TO analyst;
REVOKE readers FROM analyst;
GRANT readers TO analyst;

GRANT SELECT ON customers TO readers;
GRANT SELECT (email, country) ON customers TO analyst;   -- column-level
GRANT INSERT, UPDATE ON orders TO analyst WITH GRANT OPTION;
GRANT ALL ON orders TO app;
REVOKE INSERT ON orders FROM analyst;

SET ROLE analyst;                           -- act as that role for the rest of the session
SELECT email FROM customers;                -- allowed through readers
INSERT INTO orders (customer, total) VALUES (1, 5);
-- ERROR 42501: permission denied: INSERT on column `customer` of table `public.orders`
RESET ROLE;
```

`ALTER ROLE r RENAME TO s` (or `ALTER USER`) renames a role in the database it runs in. Roles are
known by name, so everything that names the role names `s` afterwards: the grants it holds and the
grants it made, on tables, columns, schemas, sequences, routines and the database, its memberships
on both sides, the objects it owns (the `public` schema included) and the role lists of row-level
security policies. Membership rows and grants an earlier release left held under the name `s` are
removed first, as `CREATE ROLE` removes them. There are no per-role defaults or other settings to
carry. A superuser may rename any role. Another role needs both `CREATEROLE` and the admin option
on the role it renames, and never renames a superuser role or a role that belongs to one; either
attribute alone is refused with `42501`, and so is anyone else, also for a role that does not
exist. Creating a role does not give its creator the admin option on it, so a creator that is not
a superuser renames the role it made only after `GRANT r TO creator WITH ADMIN OPTION`, which its
`CREATEROLE` lets it run. That grant also makes the creator a member of the role, holding its
privileges. The session's own login and the role it is acting as cannot be renamed (`0A000`), nor can a
role that prepared transactions not yet committed or rolled back, and no role is renamed to the
name such transactions were prepared as (`55006`). A role that does not exist is `42704` for a
superuser, a name another role holds (or the role's own) `42710`, `public` or `nusadb-root` on
either side `42601`, and a new name that holds a comma `42602`.

A rename never takes over what is recorded under the new name. A login without a role of its own
owns what it creates and grants what it grants under its login name, so the name `s` may already
own objects, be the grantor of privileges or be named in a policy's `TO` list. While any such row
names `s` on an object that exists, the rename is refused with `2BP01`, for a superuser too, and
the message names the objects (the first 100 of them, and how many more). Give the objects to
another role with `ALTER ... OWNER TO`, revoke the privileges granted under the name from the roles
that hold them, and take the name out of the policies with `ALTER POLICY ... TO`; the rename then
goes through. The query under "Privileges and policies of dropped roles" in the
[deployment guide](deployment.md#upgrades) lists every such row.

The owner of a database is recorded by name for the whole server, so a rename, which acts in one
database, leaves it alone: a role recorded as the owner of any database cannot be renamed, and no
role can be renamed to such a name, until a superuser gives the database to another role with
`ALTER DATABASE ... OWNER TO` (`2BP01`, naming the database). `nusadb-root`, which owns the default
database, is never renamed. While the rename's transaction is open it holds both names, so another
transaction that creates, drops or renames a role of either name, names either one in a membership,
a grant or as an owner, or records either one as the owner of a database, is refused with `40001`,
except that a membership or a grant naming the new name reports it missing (`42704`) until the
rename commits.

A rename changes nothing about logging in, which the server's `--auth-user` list decides by name:
after `ALTER ROLE alice RENAME TO alice2`, a login as `alice` still succeeds and acts as a role that
no longer exists, with only what `PUBLIC` holds, and `alice2` can log in once the server is
restarted with credentials for that name (the statement says so in a notice). A session already
connected as `alice`, or switched to it with `SET ROLE`, goes on as `alice` in the same way, and a
role created later under the old name starts with nothing of the renamed role's.

Privileges: `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `REFERENCES`, `TRIGGER`, `ALL`.
`SELECT`, `INSERT`, `UPDATE` and `REFERENCES` may name columns in parentheses. Role attributes:
`LOGIN` / `NOLOGIN` and `SUPERUSER` / `NOSUPERUSER`; the attribute is recorded in `nusadb_roles`, and
grants are what restrict a role. A role that lacks a privilege is refused with `42501`, and reading a
column outside its column grant is refused the same way even through `SELECT *`. That holds for
writes too: a column an `UPDATE` or `DELETE` reads from its target, in a `SET` expression, the
`WHERE`, `RETURNING` or a correlated subquery, needs `SELECT` on that column, and so does each column
read from the source of an `UPDATE ... FROM`, `DELETE ... USING` or `MERGE ... USING`. An `INSERT`
needs `SELECT` on the columns its `RETURNING` hands back, on the columns of its `ON CONFLICT`
arbiter, and on those its `DO UPDATE` reads (`excluded.col` included), and `DO UPDATE` needs
`UPDATE` on the columns it sets. A write that reads no column of its target (`UPDATE t SET c = 1`,
`INSERT` without `RETURNING`) needs no `SELECT` at all. A whole row, as in `row_to_json(t)`, reads
every column of `t`, and needs `SELECT` on each of them wherever a statement reads it. The columns a
row-level security policy reads need no `SELECT`. The bootstrap superuser `nusadb-root` bypasses
every check, and so does a role that inherits from a role with the `SUPERUSER` attribute. A member
of `nusadb-root` is not a superuser: like a member of any role, it holds the owner's rights over
what `nusadb-root` owns, the objects it made and those an earlier release recorded no owner for,
and no right over another role's objects. After `SET ROLE "nusadb-root"` it acts as `nusadb-root`
and is a superuser until `RESET ROLE`.

A superuser, a role with `CREATEROLE`, or a member holding the `ADMIN OPTION` on a role may grant
it, revoke it, alter it or drop it. A superuser role, `nusadb-root` included, and every role that
belongs to one, directly or through other roles, are left to superusers: anyone else is refused
with `42501`, whether the statement is `GRANT`, `REVOKE`, `CREATE ROLE ... IN ROLE`, `ALTER ROLE` or
`DROP ROLE`. Only a superuser creates a superuser role or changes the `SUPERUSER` attribute. A role
that owns a database cannot be dropped or renamed, and no role can be renamed to its name (`2BP01`,
naming the database), until a superuser gives the database to another role with `ALTER DATABASE ...
OWNER TO`; `REASSIGN OWNED` and `DROP OWNED` are not supported.

`DROP ROLE` removes the role's memberships, on either side, with it. It is refused with `2BP01`
while the role owns an object, holds a privilege or has granted one (on a table, a column, a schema,
a sequence, a function, a procedure or the database), or is named in the `TO` list of a row-level
security policy. The message names what depends on the role: the first 100 objects, and how many
more there are. Revoke those privileges and take the role out of those policies first:

```sql
REVOKE SELECT ON orders FROM bob;          -- a grant alice made
REVOKE ALL ON orders FROM alice;
REVOKE SELECT (total) ON orders FROM alice;
REVOKE USAGE ON SCHEMA app FROM alice;
REVOKE USAGE ON SEQUENCE orders_id_seq FROM alice;
REVOKE EXECUTE ON FUNCTION order_total(INT) FROM alice;
REVOKE CONNECT ON DATABASE shop FROM alice;
ALTER POLICY own_rows ON orders TO bob;    -- the policy named alice and bob
DROP ROLE alice;
```

`REVOKE ... FROM alice CASCADE` also takes back what alice granted from a grant option on a table or
another object; a column privilege she granted is revoked from the role she granted it to. A grant
left on an object that no longer exists does not keep a role, and goes with it.

Privileges, column grants, owners, roles, role attributes and role memberships are read as last
committed whatever the transaction's isolation level: a grant, a revoke, an owner change or an
`ALTER ROLE` another session commits applies to the next statement of a `REPEATABLE READ` or
`SERIALIZABLE` transaction as well, also inside a savepoint and for a statement prepared before.
The `nusadb_roles` and `nusadb_role_members` catalogs read in a query keep the statement's
snapshot. A session that switched into a role with `SET ROLE` keeps acting as that role after its
membership is revoked, until `RESET ROLE` or the end of the session; a change to that role's own
attributes applies at once. Row-level security policies are read with the statement's snapshot.

A statement that adds or rewrites a role membership (`GRANT` of a role, `CREATE ROLE ... IN ROLE`,
`REVOKE ADMIN OPTION FOR`) holds the names of the role and the member until its transaction ends,
a `GRANT` of privileges holds the names of the roles it grants to, `ALTER ... OWNER TO` holds the
name of the new owner, and `CREATE POLICY` and `ALTER POLICY` hold the names in their `TO` list.
Every statement that records a role as the owner of an object or as the grantor of a privilege
holds that name too: the session's own role when it creates a table, a view, a sequence, a routine,
a type or a schema, and the grantor of each grant it makes. `CREATE ROLE` and `DROP ROLE` hold the
names they create or drop, and `ALTER ROLE ... RENAME TO` holds both the old and the new name. `CREATE DATABASE` and `ALTER DATABASE ...
OWNER TO` hold the name of the role they record as the owner while they run. While one transaction
holds a name this way, another that creates, drops or renames that role, or that names it in a
membership, a grant or as an owner while it is being created, dropped or renamed, is refused with
`40001`; retry it once the first one ends. A statement naming a role whose creation is not yet
committed reports it missing (`42704`). Memberships, grants and owner changes hold names shared, so
they do not refuse each other over a name, though two that change the grants on one object, or the
memberships of one member, can still be refused with `40001`. A membership statement naming a role
dropped after its transaction's snapshot is refused with `42704`. So no membership, grant or
policy is left naming a dropped role, and a role created later under that name starts with no
members, in no role but the ones its `IN ROLE` names, and with no privilege held under the name:
when a role is created under a name, or renamed to it, the membership rows and the grants still held
under that name (which an earlier release could leave) are removed. Grants made under the name (as
grantor), objects owned under it and policies naming it are kept by `CREATE ROLE`, and the new role
takes them over: a login without a role of its own owns what it creates and grants what it grants
under its login name, so these rows can belong to a login that is still in use. A rename to such a
name is refused instead (`2BP01`, above). The query under "Privileges and policies of dropped
roles" in the [deployment guide](deployment.md#upgrades) lists them.

A role holding a privilege `WITH GRANT OPTION` may grant it on. Revoking the privilege, or only its
option with `REVOKE GRANT OPTION FOR`, from a role that has passed it on is refused with `2BP01`
unless the statement ends in `CASCADE`, which also revokes, entirely, every grant of that privilege
on the object that the revoke leaves with nothing to rest on.

A grant rests on its grantor's right to grant. The object's owner, a role that inherits the owner's
role, a role with the superuser attribute itself and the bootstrap superuser have that right
whatever grants they hold. Any other role has it only while it holds a grant of the privilege `WITH
GRANT OPTION`, itself, through a role it inherits, or through `PUBLIC`, and that grant rests on a
right in turn. So a role that still holds the option some other way once the revoke is done keeps
the grants it made, and the cascade goes no further through it; a cascade that reaches a grant made
to the owner removes that grant and none of the grants the owner made; and `RESTRICT` refuses only
when a grant would go. Belonging to a superuser role, or to a role it does not inherit, gives no
such right. An option that reaches a role only through grants resting on the one revoked does not
count either: when `a` gave its option to a role it belongs to, or to `b`, who passed it on to such
a role, revoking `a`'s own grant takes the whole loop with it, together with everything granted
from it.

Whether a role inherits the roles it belongs to is read from its `INHERIT` attribute when the
question is asked, for privilege checks and grant options alike; it is not fixed for each membership
when the membership is granted (`GRANT r TO a WITH INHERIT ...` is refused with `42601`). So after
`ALTER ROLE a INHERIT`, `a` uses the privileges and grant options of every role it belongs to,
including roles granted to it while it was `NOINHERIT`: revoking `a`'s own grant of a privilege then
leaves the grants `a` made while one of those roles holds the option, and `RESTRICT` does not refuse.
After `ALTER ROLE a NOINHERIT` it is the other way round: a cascade goes through `a` even where a role
it belongs to holds the option, and `a` reaches those roles' privileges only with `SET ROLE`.

Granting a privilege again without `WITH GRANT OPTION` leaves a grant of it that carries the option
as it is: only `REVOKE GRANT OPTION FOR` takes the option away. A grant option cannot be given to
`PUBLIC` (`0LP01`).

A grant is recorded (in the `grantor` column of `nusadb_privileges`) as given by the role its grant
option comes from. That is the object's owner when the granting role is a superuser or holds the
owner's rights, itself or through a role it inherits; otherwise the granting role itself when it
holds the option, and else the nearest role it inherits that does. So when a member of `team` passes
on a privilege `team` holds `WITH GRANT OPTION`, revoking it from `team` reaches that grant too: it
is refused with `2BP01`, or revoked with `CASCADE`. Each privilege of a statement finds its grantor
on its own.

A `GRANT` or `REVOKE` works on the grants of its objects as last committed too, so a `REVOKE` in a
`REPEATABLE READ` or `SERIALIZABLE` transaction also removes a grant committed after the
transaction's snapshot, and counts it as passed on for `CASCADE` and `2BP01`. While one
transaction has granted or revoked on an object, another transaction granting or revoking on the
same object is refused with `40001` until the first one ends; retry it then. Dropping an object
(including the tables, views and sequences a `DROP SCHEMA ... CASCADE` removes) and renaming a table
hold its grants the same way: the drop or rename is refused with `40001` while another transaction
has granted or revoked on the object and not yet ended, and a `GRANT` or `REVOKE` on it is refused
while the drop or rename is open. The drop removes the grants as last committed, so a grant that
committed after its snapshot goes with the object too, and no grant on a dropped object is left
for a later object of the same name to take. An object created under a name, or renamed into it,
never takes grant rows that an object of that name left behind (an earlier release could leave
them after such a race); they are removed when the new object is created. A `SERIALIZABLE`
transaction may also be refused with `40001` at `COMMIT` when another session changed grants after
its snapshot, since its own privilege checks read them.

A `GRANT` or `REVOKE` naming a table, view or sequence that does not exist is refused with `42P01`,
whoever runs it, and `ALL TABLES IN SCHEMA` or `ALL SEQUENCES IN SCHEMA` naming a schema that does
not exist with `3F000`. `ALL TABLES IN SCHEMA public` reaches the tables users made there, never the
system catalogs (`nusadb_*`) kept in the default schema. An index of a system catalog cannot be
dropped, by a superuser either (`42501`).

Creating a table, view, materialized view, sequence, function, procedure, type or domain needs
`CREATE` on the schema it lands in. A schema's owner (the role that created it) always has it, and
other roles need a grant. Functions and procedures may live in any schema. Types, domains and
materialized views live in `public`.

Who may create in `public` is set when the server creates the database. A server that authenticates
its users (any `--auth-user`, or `NUSADB_USER`) creates every database with `CREATE` on `public`
held only by the owner of `public`, so another role needs a grant there. The owner of `public` in
the default database is the server's application user: `NUSADB_USER` when it is set and is not
`nusadb-root`, otherwise the one `--auth-user` other than `nusadb-root` when there is exactly one.
With several such users and no `NUSADB_USER`, or only `nusadb-root`, it is `nusadb-root`, and a
superuser grants the right to the roles that need it. In a database made by `CREATE DATABASE`, the
owner of `public` is the role that created the database, which also owns the database. The two
are recorded apart: `ALTER DATABASE ... OWNER TO` gives the database to another role and leaves
`public` with its owner, so run `ALTER SCHEMA public OWNER TO role` in that database as well when the
new owner should own `public` too. A server that
trusts every connection creates its databases with `CREATE` on `public` for every role, and its
`CREATE DATABASE` makes the creator the owner of `public` in the same way. A database that already
existed keeps what it had: an earlier release, or a trusting server, gave every role `CREATE` there,
and `REVOKE CREATE ON SCHEMA public FROM PUBLIC` takes it away. The owner of `public` and superusers
grant and revoke the right:

```sql
REVOKE CREATE ON SCHEMA public FROM PUBLIC;   -- lock the default schema of an older database down
GRANT CREATE ON SCHEMA public TO app;         -- let one role in
GRANT CREATE ON SCHEMA reporting TO analyst;
CREATE TABLE evil (id BIGINT);                -- as a role without the grant:
-- ERROR 42501: permission denied: CREATE on schema "public" is required to create objects in it
```

The revoke is stored in the catalog and survives a restart; `GRANT CREATE ON SCHEMA public TO
PUBLIC` gives every role the right again. Temporary tables need no grant. `CREATE INDEX` needs ownership of the
table and `CREATE TRIGGER` the `TRIGGER` privilege on it. `CREATE SCHEMA` and `CREATE DATABASE` need
the `CREATEDB` role attribute; for `CREATE DATABASE` the role must hold it itself, not through a
membership (see [databases](#views-sequences-domains-schemas-databases)). `USAGE` on a schema can
be granted and revoked but is not checked when a name is looked up.

The role that creates a table, view, materialized view, sequence, function, procedure, type or
domain owns it, and so does every member of that role. Replacing, changing or removing an object is
its owner's right, or a superuser's, and no grant confers it: `CREATE OR REPLACE`, `DROP`, `ALTER`,
`COMMENT ON`, `REFRESH MATERIALIZED VIEW`, `REINDEX`, and on a table its indexes and triggers
(`CREATE INDEX`, `DROP INDEX`, `DROP TRIGGER`, `ALTER TRIGGER`). Anyone else is refused with `42501`.
`CREATE OR REPLACE TRIGGER` needs the `TRIGGER` privilege, on a view as on a table.

`CREATE OR REPLACE` keeps the object's owner and its grants, whoever runs it. It replaces only an
object of its own kind: a table or a materialized view under the name of an `OR REPLACE VIEW` is
refused with `42809` for its owner and `42501` for anyone else. Tables, views, materialized views,
sequences and indexes share one namespace per schema: creating any of them, or renaming a table, under
a name another relation holds is refused with `42P07`, whoever owns it. A `SERIAL` or identity column
whose sequence name (`table_column_seq`) is taken gets the first free name with a number appended
(`table_column_seq1`). `DROP VIEW` drops only a view and `DROP MATERIALIZED VIEW` only a materialized
view; either named on a relation of another kind is refused with `42809`, even with `IF EXISTS`.
`DROP TABLE` named on a materialized view is refused the same way, with or without `IF EXISTS` or
`CASCADE`, and the error names `DROP MATERIALIZED VIEW`.
A view or sequence of the default schema whose own name holds a dot (`CREATE VIEW "app.v"`) is
reached by that quoted name (`"app.v"`, `nextval('"app.v"')`); `app.v`, `nextval('app.v')` and a
bare `v` under `search_path = app` name an object of schema `app` and never reach it, and the quoted
name never reaches an object of schema `app` either. Views, sequences and the catalogs of grants,
owners, comments and column defaults file a relation by one key, `schema.name` (the bare name in the
default schema), so a key holds one relation: creating a relation whose key another schema's
relation already holds (`app.t` while the default schema has `"app.t"`, or the other way round) is
refused with `42P07`. An index takes its name in the schema of its table, so two schemas may each
hold an index of one name (see [Indexes](#indexes)).
Enum types, composite types and domains share one type namespace as well (`42710` for a name
taken by any of them); `DROP TYPE` also drops a domain, while `DROP DOMAIN` on another kind of type
is `42809`. A type shares the namespace of its schema with the tables, views and materialized views
there, each of which has a row type of its own name: a type and one of those relations cannot share
a name in one schema, whichever is created first (`42710`). A sequence may not take the name of a
type of its schema either (`42710`), while a type may take the name of a sequence. A composite type
is a relation too, so no relation of its schema may share its name (`42P07`). Two sessions creating a relation and a type of one name at once meet as two
creators of one relation do: the second is refused with `40001` until the first ends.
A role cannot be dropped while it owns any of these objects (`2BP01`). A view can be granted on by
its owner, and a dropped object takes its grants with it.

#### Views and privileges

Reading a view needs `SELECT` on the view, as reading a table does. Writing through a view (an
auto-updatable one, or one with an `INSTEAD OF` trigger) needs `INSERT`, `UPDATE` or `DELETE` on the
view, and `SELECT` on it as well when the statement reads rows (a `WHERE`, a `RETURNING`, or a `SET`
value that reads a column). A view named in a `JOIN` is checked the same way.

A view reads the tables and views of its body with the privileges and row-level security policies
of the view's owner, not of the role reading it. A role may read a view over a table it holds no
grant on, and sees the rows the policies grant to the owner. A view owned by a superuser, or by the
table's owner while the table is not `FORCE ROW LEVEL SECURITY`, is not filtered by the table's
policies. `CURRENT_USER` in the body is still the reading role, so a policy written as
`owner = current_user` compares with the reader even when it is the owner's policy that applies.
When the owner loses a privilege the view needs, reading the view is refused with `42501`. A write
through an auto-updatable view writes the base table with the owner's privileges and policies too,
while the statement's own values, `WHERE`, `RETURNING` and subqueries are the reader's and are
checked as the reader. The functions the body calls, their bodies, and the sequences it draws from
are checked as the reader.

`security_invoker` makes a view read its body with the privileges and policies of the role reading
it instead, who then needs privileges on what the view reads as well as on the view:

```sql
CREATE VIEW my_orders WITH (security_invoker = true) AS SELECT * FROM orders;
ALTER VIEW big_orders SET (security_invoker = true);
ALTER VIEW big_orders RESET (security_invoker);       -- back to the owner's privileges
```

The value may be written `true`/`false`, `on`/`off`, `yes`/`no` or `1`/`0`, and in `ALTER VIEW ...
SET` also left out for `true`; any other value is refused with `22023`, and so is the option
written twice in one `WITH` or `SET` list. It is the only option a view takes. `ALTER VIEW ... SET`
and `RESET` are for the view's owner or a superuser. `CREATE OR REPLACE VIEW` takes the option from
its own `WITH` clause, so a replacement written without one reads as its owner. A view that another
view reads is checked as that view's owner: the owner needs `SELECT` on the inner view, which then
reads its body as its own owner, or as the session when the inner view has `security_invoker`.
That holds however deep views nest: a view with `security_invoker` reads its body as the session
also inside a view that reads as its owner. `current_user` in a policy is always the session's role.

A view made by an earlier release keeps reading its body with the reader's privileges and policies,
as with `security_invoker = true`, but reading it needs `SELECT` on the view as well. `ALTER VIEW v
RESET (security_invoker)` moves one to its owner's privileges. Privileges cannot be granted on single
columns of a view: `GRANT SELECT (c) ON v` is refused with `42P01`.

`ALTER ... OWNER TO role` gives an object a new owner:

```sql
ALTER TABLE orders OWNER TO app;           -- also on a view or a materialized view
ALTER VIEW big_orders OWNER TO app;
ALTER MATERIALIZED VIEW daily OWNER TO app;
ALTER SEQUENCE invoice_no OWNER TO app;
ALTER FUNCTION total_due OWNER TO app;     -- or billing.total_due(int): schema, argument list
ALTER PROCEDURE close_month OWNER TO app;
ALTER TYPE status OWNER TO app;            -- an enum, a composite type or a domain
ALTER DOMAIN positive_int OWNER TO app;
ALTER SCHEMA reporting OWNER TO app;
```

The session must own the object (directly, or as a member of the owning role), be able to `SET
ROLE` to the new owner, and the new owner needs `CREATE` on the object's schema; changing a
schema's owner needs `CREATEDB`, as creating a schema does. A superuser may do any of it. Otherwise
the statement is refused with `42501`; a role that does not exist is `42704`, and a statement that
names an object of another kind (`ALTER VIEW` on a table) is `42809`. The grants the previous
owner made on the object become the new owner's. A table takes along the sequences created for its
own `SERIAL` and identity columns (their owner cannot be changed on their own: `0A000`), and its
indexes and triggers belong to whoever owns it. A sequence the table only draws from stays with its
owner: a copy made with `LIKE ... INCLUDING DEFAULTS` draws from its source's sequence, and a
partition or an inheriting table from its parent's. A partition or an inheriting table keeps its own
owner.
`CURRENT_USER` and `CURRENT_ROLE` name the role the statement acts as, `SESSION_USER` the role the
session logged in as (which `SET ROLE` does not change), and `IF EXISTS` on a missing object is a
no-op. A system catalog (`nusadb_*`) has no owner to change: `42501`, for a superuser too.

An object created by a release that recorded no owner for its kind (a view, a sequence, a function,
a procedure, a type or a domain) reads as owned by the bootstrap superuser, so only a superuser may
replace, change or remove it, until a superuser gives it an owner with `ALTER ... OWNER TO`.

A sequence has its own privileges, granted with `GRANT ... ON SEQUENCE s` or `GRANT ... ON ALL
SEQUENCES IN SCHEMA app`:

| Call | Needs |
| --- | --- |
| `nextval` | `USAGE` or `UPDATE` |
| `currval` | `SELECT` or `USAGE` |
| `setval` | `UPDATE` |

```sql
CREATE TABLE orders (id SERIAL, total INT);
GRANT INSERT ON orders TO app;
GRANT USAGE ON SEQUENCE orders_id_seq TO app;    -- without it an INSERT leaving out id is 42501
```

A `SERIAL` column draws with the privileges of the role inserting, so a role other than the owner
that leaves the column out needs `USAGE` or `UPDATE` on the column's sequence. A column whose
default calls `nextval('s')` is checked the same way, on every path that takes the default
(`INSERT`, `COPY`, `UPDATE ... SET col = DEFAULT`, upserts, `MERGE`). An explicit value
draws nothing. An identity column (`GENERATED ... AS IDENTITY`) needs no privilege on its sequence:
`INSERT` on the table is enough, and a direct call on that sequence is checked as above.
`ALTER SEQUENCE`, `DROP SEQUENCE` and `TRUNCATE ... RESTART IDENTITY` need the sequence's owner, the
role that created it or its table. `information_schema.sequences` lists a sequence to a role holding
some privilege on it.

A sequence created by a release that recorded no owner for sequences keeps working for every role,
so tables drawing from it do not stop accepting rows: `USAGE`, `SELECT` and `UPDATE` stay granted to
`PUBLIC` until a superuser revokes them (`REVOKE USAGE, SELECT, UPDATE ON SEQUENCE s FROM PUBLIC`).
Which sequences these are is recorded once, when this release first opens the database (the server
log names how many at `WARN`); a sequence created since has an owner from the start and no grants,
even for a transaction whose snapshot is older than the sequence or while the transaction creating
it is still open. A sequence with no owner that the record does not name is usable by superusers
only. If the record cannot be written, the server logs it at `ERROR` and tries again for each new
session; until it succeeds, every sequence with no owner is usable by superusers only. A sequence
the earlier release creates after a return to it joins the record when this release opens the
database again, if that release listed it in the sequence catalog or a column draws from it; any
other sequence with no owner is kept, usable by superusers only, and named in the log (see "Object
owners from earlier releases" in [deployment](deployment.md)). The record lists every sequence the database holds, so a standalone sequence of a
release before 0.1.0-beta.11, which no catalog lists, stays open as well. Giving such a sequence an owner with `ALTER SEQUENCE s OWNER TO role`
(or, for a column's sequence, `ALTER TABLE t OWNER TO role`) keeps what `PUBLIC` held on it as
ordinary grants, which its owner may then revoke. A `GENERATED BY DEFAULT AS IDENTITY` column created by such a release
draws as a `SERIAL` column does.

Row-level security restricts which rows a role sees or may write:

```sql
GRANT SELECT, UPDATE ON orders TO analyst;
ALTER TABLE orders ENABLE ROW LEVEL SECURITY;

CREATE POLICY own_rows ON orders
  FOR ALL TO analyst
  USING (customer = current_setting('app.customer')::BIGINT)
  WITH CHECK (customer = current_setting('app.customer')::BIGINT);

CREATE POLICY no_refunds ON orders AS RESTRICTIVE FOR UPDATE USING (total >= 0);

ALTER POLICY own_rows ON orders USING (customer = current_setting('app.customer')::BIGINT);
ALTER POLICY no_refunds ON orders RENAME TO keep_totals;
DROP POLICY keep_totals ON orders;

SET app.customer = '1';
SET ROLE analyst;
SELECT id, customer FROM orders;       -- only customer 1's rows
RESET ROLE;
```

`CREATE POLICY`, `ALTER POLICY` and `DROP POLICY` take the table as `ON [schema.]table`, resolved
as a trigger's table is: a qualified name in that schema only, a bare one through the temporary
schema and the `search_path`. A policy belongs to the one table it was made on, so tables of one
name in two schemas each keep their own policies, under the same names if wanted. The table's owner
(or a member of the owning role) and a superuser may create, alter, rename or drop a policy; any
other role is refused with `42501`.

Each role a `TO` list names must exist, as for `GRANT`: `CREATE POLICY` and `ALTER POLICY ... TO`
with a role that does not exist are refused with `42704` and change nothing (`PUBLIC` names every
role and is always accepted; `CURRENT_USER` is not a role name here and is refused the same way).
A role a policy names cannot be dropped while it does (`DROP ROLE` is refused with `2BP01`, naming
the policy). A policy an earlier release stored with a role that does not exist still opens and
works: that name matches no session, the other roles in its list still apply, and an `ALTER POLICY`
that does not name roles keeps the list; one that names roles replaces it and checks every name.

The policies of a table with row-level security enabled apply to every role but these: a
superuser, and the table's owner, which is itself or a role whose privileges it inherits through
membership. After `ALTER TABLE ... FORCE ROW LEVEL SECURITY` they apply to the owner too, and
`NO FORCE ROW LEVEL SECURITY` lifts that again; a superuser is never subject to them. `FORCE` can be
set while row-level security is disabled and takes effect once it is enabled. `nusadb_rls_force`
lists the forced tables. There is no `BYPASSRLS` role attribute (`CREATE ROLE ... BYPASSRLS` is
refused with `0A000`).

`ALTER POLICY p ON t RENAME TO q` gives the policy a new name and keeps everything else: its
command, roles and expressions, what the names in them were bound to (below), and the functions
they call, which stay protected from `DROP FUNCTION`. A name another policy of the table holds, or
the policy's own, is refused with `42710`, a policy the table does not have with `42704`, and a
table that does not exist with `42P01`.

`USING` filters rows read; `WITH CHECK` validates rows written (a write that fails it is `42501`).
A policy may name its table in its predicates, whatever alias a statement gives the table.

A table under row-level security can be joined like any other: `JOIN`, `LEFT`, `RIGHT` and `FULL
JOIN`, `CROSS` and `NATURAL JOIN`, a join of two protected tables or of a table with itself, in a
subquery, a CTE or a view. Each protected table is filtered by its own policies before the join, so
the join condition, the `WHERE`, the select list and any error they raise see only the rows those
policies grant; a `LEFT JOIN` to a protected table gives `NULL`s where its rows are hidden. The same
holds for the source of `UPDATE ... FROM`, `DELETE ... USING` and `MERGE ... USING`, while the
target of the `UPDATE` or `DELETE` keeps its own policies and `WITH CHECK`. Two limits remain: `FOR
UPDATE` / `FOR SHARE` over a join with such a table is refused with `0A000`, and in a join the table
is read as a whole, all its columns, so a role that holds `SELECT` on only some of them is refused
with `42501` there (alone, the table reads with column grants as usual).

A policy whose predicate reads its own table, directly, through a view, or through the policies of
another table that read it back, is refused with `42P17` (`infinite recursion detected in policy`)
when a role it applies to reads the table; the session goes on. A cycle through a function body is
found only as the function runs and ends at the stack depth limit (`54001`).

An `UPDATE` or `DELETE` that reads its table, in a `WHERE`, a `RETURNING`, or (for `UPDATE`) a `SET`
value that is not a constant, reads rows, so the `SELECT` policies apply to it as well as its own
command's: it matches, changes, deletes and returns only rows the role may also read, and its row
count says nothing about the others. Such an `UPDATE` must also leave each row it writes readable
by the role, or it fails with `42501`. An `UPDATE t SET c = 1` or `DELETE FROM t` without a `WHERE`
or `RETURNING` reads nothing and needs only its own command's policies.

```sql
CREATE POLICY see_own ON docs FOR SELECT TO alice USING (owner = 'alice');
CREATE POLICY edit_all ON docs FOR UPDATE TO alice USING (true);
-- as alice:
UPDATE docs SET body = body || '.' WHERE id < 100;   -- changes only alice's rows
UPDATE docs SET owner = 'bob' WHERE id = 1;          -- 42501: the row would leave alice's sight
```

A policy `TO r` applies to `r` and to every role that holds `r`'s privileges through membership:
a member of `r`, a member of a member, and so on, as long as each member in the chain inherits.
A restrictive policy for a group therefore narrows what each of its members reads and writes, and
a permissive one grants them its rows. A member created `NOINHERIT` reads with its own privileges
and its own policies until it runs `SET ROLE r`. A membership granted, revoked or changed by
`ALTER ROLE ... [NO]INHERIT` takes effect at the next statement, a prepared one included.

A policy without `TO`, or `TO PUBLIC`, applies to every role. A `TO` list that names `PUBLIC`
beside other roles applies to every role as well; the other names are dropped with a warning
(`ignoring specified roles other than PUBLIC`). Such a policy is stored as one without `TO`: its
`roles` in `nusadb_policies` is empty. A policy an earlier release stored with `PUBLIC` in its
list, which then matched no role, applies to every role from this release on.

The policies decide on every row before anything the statement itself evaluates on it. A function
the statement calls in its `WHERE` (or in a subquery there), whatever its arguments, a cast,
arithmetic, and its select list, sort and grouping keys run only on rows the policies accept: a
function is never called for a row the policies hide, and an error the statement would raise on a
hidden row (a division by zero, a failed cast, a value out of range) is not raised, also when the
part that would raise reads no column of the row, as a branch of a `CASE` or `COALESCE` over
constants. This holds for `SELECT` and for the `UPDATE` and `DELETE` that policies narrow, through
views, CTEs, subqueries and `LATERAL`, in cursors and prepared statements, over both protocols.

Only a leakproof condition may run beside the policies, before they have decided: a leakproof
condition fails on no value and changes nothing. Leakproof are comparisons (`=`, `<>`, `<`, `<=`,
`>`, `>=`), `IS [NOT] DISTINCT FROM`, `IN` over a list, `BETWEEN`, `IS [NOT] NULL`,
`IS [NOT] TRUE` / `FALSE` / `UNKNOWN`, `AND`, `OR`, `NOT`, `CASE`, `COALESCE` and widening casts,
when every part of them is one of these, a column or a constant. No function is leakproof, built-in
or user-defined, whatever its arguments, and neither is arithmetic or any other cast; a part over
constants alone that evaluates without an error is replaced by its value first, so `id = 1 + 1`
is leakproof. A leakproof condition still narrows an index scan, so a lookup by key on a table with
row-level security keeps its index. Every other condition runs after the policies and the
leakproof conditions, on the rows they accept: the ones that call no user-defined function and run
no subquery first, then the others, each in the order written, and within each its `AND` and `OR`
left to right and only as far as needed. So a function in such a condition is called once for each
row it is reached on, and a part over constants that fails (`1/0`) raises its error only when it is
evaluated on a row the policies accept, not before any row is read.

An `INSERT` reads the rows it writes when it has a `RETURNING` or names a conflict target
(`ON CONFLICT (id)` or `ON CONFLICT ON CONSTRAINT`). Each row it proposes must then pass the `SELECT`
policies as well as the `INSERT` policies' `WITH CHECK`, or the statement fails with `42501`; the
check runs before the conflict is looked for, so a row that would have been skipped or turned into
an update is refused too. A plain `INSERT`, and `ON CONFLICT DO NOTHING` without a target or a
`RETURNING`, need only the `INSERT` policies.

An upsert (`INSERT ... ON CONFLICT DO UPDATE`) reads the conflicting row. The `UPDATE` policies'
`USING` and the `SELECT` policies must both grant that row, or the statement fails with `42501`
before its `WHERE` or `SET` is evaluated on the row, even when its `WHERE` would have left the row
as it is: an upsert never changes, takes over or returns a row the role cannot read. The row it
writes must pass the `UPDATE` policies' `WITH CHECK` (their `USING` when they have none) and stay
readable through the `SELECT` policies, or it fails with `42501` too.

```sql
CREATE POLICY see_own ON docs FOR SELECT TO alice USING (owner = 'alice');
CREATE POLICY edit_all ON docs FOR UPDATE TO alice USING (true);
CREATE POLICY add_any ON docs FOR INSERT TO alice WITH CHECK (true);
-- as alice, with row 2 owned by bob:
INSERT INTO docs VALUES (2, 'alice', 'x') ON CONFLICT (id) DO UPDATE SET owner = 'alice';
                                                     -- 42501: alice cannot read row 2
INSERT INTO docs VALUES (3, 'bob', 'x') RETURNING id;   -- 42501: alice could not read it back
INSERT INTO docs VALUES (3, 'bob', 'x');                -- inserted
```

`SELECT ... FOR UPDATE` and `FOR SHARE` lock rows in order to change them, so they lock and return
only the rows the `UPDATE` policies' `USING` grants as well as the `SELECT` policies; the others are
left out silently, as a `WHERE` would leave them. This holds for a cursor declared `FOR UPDATE` and
for the descendants of an inheritance parent or a partitioned table.

A policy's predicates name relations the way a view's body does: the schema each unqualified name
resolved to when the policy was created (or altered, for a clause `ALTER POLICY` replaces) is
recorded, and the name means that schema's relation in every statement the policy filters, whatever
that session's `search_path`. A policy created by an earlier release reads the default schema's
relations.
Policies are `PERMISSIVE` by default (any one may allow a row) or `RESTRICTIVE` (all must allow).
A policy keeps its `TO` list as one text with the names joined by commas, so a name in that list,
like any new role name, may not hold a comma (`42602`). A role an earlier release created with a
comma in its name is read on the safe side wherever a list can be read two ways, as `TO alice, zz`
can beside a role `"alice,zz"`: a restrictive policy applies to every name the list can be read as,
a permissive one to none of them, and `DROP ROLE` and a rename of any of those names are refused
(`2BP01`) until the policy is given its roles again with `ALTER POLICY ... TO` without that role.
Rename it to a name without a comma first, then put it back in the list.
Ownership, grants, role membership and policies are enforced inside the engine; a superuser
bypasses them.

---

## Session settings

```sql
SET search_path = reporting, public;
SET work_mem = '64MB';                 -- a bare number is kilobytes
SET statement_timeout = '30s';         -- a bare number is milliseconds; 0 disables
SET max_autocommit_retries = 50;       -- 0 turns the server-side retry off; capped at 100
SET hnsw_ef_search = 100;
SET default_transaction_isolation = 'serializable';
SET default_transaction_read_only = on;
SET TIME ZONE '+07';                   -- session zone: UTC/GMT or a fixed offset
SET client_min_messages = warning;     -- client message threshold
SET myapp.tenant = '7';                -- application variables need a class prefix
SELECT current_setting('myapp.tenant');
SELECT current_setting('myapp.region', true);   -- NULL when the session never set it
SELECT set_config('myapp.tenant', '8', true);   -- like SET LOCAL; false is like SET
SHOW search_path;
RESET search_path;
RESET ALL;
```

| Parameter | Effect |
| --- | --- |
| `search_path` | schema lookup order; `public` is always the fallback |
| `work_mem` | per-query memory budget for a sort, aggregate or join stage |
| `statement_timeout` | cancels a statement that runs longer (`57014`) |
| `max_autocommit_retries` | how many times a single auto-commit statement is retried on `40001` |
| `hnsw_ef_search` | candidate list size for vector index search; higher is more accurate and slower |
| `default_transaction_isolation` | isolation level for the next transactions in this session |
| `default_transaction_read_only` | whether the next transactions in this session are read-only (`on` / `off`, also `true`, `yes`, `1`) |
| `transaction_read_only` | the open transaction's access mode; `SET` inside a transaction is `SET TRANSACTION READ ONLY` / `READ WRITE`, it does nothing outside one and cannot be `RESET` |
| `timezone` (also `SET TIME ZONE`) | the session time zone: `UTC`, `GMT`, or a fixed offset; see [Dates, times and intervals](#dates-times-and-intervals) |
| `client_min_messages` | client message threshold (`debug5`..`error`); the engine sends no sub-error messages, so any level is honoured |
| `client_encoding` | always `UTF8`: any spelling of UTF-8 (`utf8`, `UTF-8`, `unicode`) is accepted and shown as `UTF8`; another encoding is refused with `0A000`, a name that is no encoding with `22023` |
| `DateStyle` | always `ISO, MDY`: a list of `ISO` and `MDY` (or `US`) is accepted and shown as `ISO, MDY`; another style or field order (`German`, `SQL`, `DMY`, ...) is refused with `0A000`, any other word with `22023` |
| `standard_conforming_strings` | always `on`: a backslash in an ordinary string literal is kept as written; `off` is refused with `0A000` |
| `IntervalStyle` | always `nusadb`: an interval is written as years, months and days in words, then a clock time, as in `1 year 2 mons 3 days 04:05:06`; `sql_standard` and `iso_8601` are refused with `0A000`, another word with `22023` |
| `bytea_output` | always `hex` (`\x0aff`); `escape` is refused with `0A000` |
| `application_name` | the name a client gives itself; stored and shown, the engine does not read it (empty until set) |
| `idle_in_transaction_session_timeout` | ends a session that waits inside a transaction block longer than this (`25P03`), rolling the block back; same units as `statement_timeout`, `0` (the default) for no limit |
| `lock_timeout` | accepted and shown, with no effect: a lock is never waited for, a conflicting write fails at once (`40001`); same units as `statement_timeout` |
| `extra_float_digits` | `1` to `3` (default `1`), all giving the shortest text that reads back as the same double precision value, which is how such a value is always written; a lower value is refused (`0A000`) and one outside `-15` to `3` is `22023` |
| `server_version`, `server_version_num`, `server_encoding`, `integer_datetimes`, `max_identifier_length` | read-only (`55P02` on `SET`); `server_version_num` is the version as one number (`0.1.0` is `100`), and it is the same for every 0.1.0 pre-release, so `version()` is the way to tell them apart; `integer_datetimes` is `on`; `max_identifier_length` is `63`, the longest name in bytes `CREATE INDEX` makes up for an index it is not given a name for; a key or constraint name the engine makes up is not shortened (the primary key index of a table with a 60-byte name is named in 65 bytes), and neither is a name a statement gives |
| `<class>.<name>` | application-defined; any dotted name |

An interval has one text form (`INTERVAL '1 day 2 hours'` reads back as `1 day 02:00:00`), which
`SHOW IntervalStyle` reports as `nusadb`.

`search_path` is `"$user", public` until a session sets it. `"$user"` names the schema named after
the current role (`CURRENT_USER`, which `SET ROLE` changes) when such a schema exists, and is
passed over when none does. It counts for relations and routines alike, for `current_schema()` and
for where an unqualified `CREATE` puts an object: a role `alice` with a schema `alice` reads
`alice.t` as `t` and creates `t` there, while a role with no schema of its name goes on to `public`.
`SHOW search_path` reports an entry that is not a plain lowercase name in double quotes, as it is
written (`"$user", public`).

The server keeps some per-connection state in settings whose names start with a NUL character.
They are not parameters: `SET` and `set_config` refuse such a name (`55P02`), and `SHOW` and
`current_setting` report it as unknown (`42704`).

`SHOW ALL` lists every parameter in the table above with its current value and a description,
as `name`, `setting` and `description`, followed in name order by the application parameters the
session has set. The catalog `nusadb_settings (name, setting, description)` holds the same rows and
can be queried like a table by any role (`SELECT setting FROM nusadb_settings WHERE name =
'DateStyle'`). `SHOW TRANSACTION ISOLATION LEVEL` is `SHOW transaction_isolation`, and
`SHOW TIME ZONE` is `SHOW timezone`. `hnsw_ef_search` reads `64` until set: the least candidate
list a vector index search keeps, which a query widens to its `LIMIT`.

An unrecognised parameter name is an error (`42704`) rather than a silent no-op, in `SET`, `RESET`,
`SHOW`, `current_setting` and `set_config` alike, and a bad value for a known parameter is `22023`.
`SHOW` and `current_setting` of an application's own dotted parameter that the session has never
set are `42704` too; `current_setting(name, true)` returns `NULL` instead. Once a session has set
such a parameter it stays defined: after `RESET`, or the end of the transaction of a `SET LOCAL`, it
reads as an empty string. `SET NAMES` is not accepted.

`set_config(name, value, is_local)` sets a parameter as `SET` (or, with `is_local` true,
`SET LOCAL`) does and returns the value `SHOW` then reports; a `NULL` value resets it. The rest of
the statement sees the new value, and the session keeps it once the statement succeeds: a
statement that fails keeps nothing it set. It takes the same names and values as `SET`, except the
transaction's own `transaction_isolation` and `transaction_read_only` (`0A000`; use
`SET TRANSACTION`).

`SET LOCAL name = value` scopes the assignment to the current transaction: the value holds until
`COMMIT` or `ROLLBACK`, then reverts (outside a transaction block it has no effect). A plain
`SET` inside a transaction is itself transactional — it survives `COMMIT` but is undone by
`ROLLBACK`, and a later session-scoped `SET` beats an earlier `SET LOCAL` at commit. `SET LOCAL
TIME ZONE` works the same way. Parameter changes made after a `SAVEPOINT` are not undone by
`ROLLBACK TO SAVEPOINT` (only full transaction end settles them).

---

## Error codes

Every error carries a five-character SQLSTATE. A driver or application should branch on these, not
on the message text.

| Code | Meaning | What to do |
| --- | --- | --- |
| `0A000` | feature not supported | the statement is recognised but not built; see [Not accepted](#not-accepted). Also `COMMIT`, `ROLLBACK`, a savepoint or a connection statement inside a procedure, function, trigger or `DO` block |
| `22001` | string too long for `VARCHAR(n)`, or a bit string too long for `BIT VARYING(n)` | shorten the value or widen the column |
| `22026` | a bit string whose length does not match `BIT(n)` | give exactly `n` bits, or cast explicitly |
| `22003` | numeric value out of range | integer overflow, a number too large for `NUMERIC(p, s)`, a value outside a function's domain, or a `setval` outside the sequence's bounds |
| `22007` | invalid date/time format | fix the literal |
| `22008` | date/time value out of range | a timestamp, date or interval result past the representable range |
| `22012` | division by zero | |
| `22023` | invalid parameter value | for example a bad `SET` value |
| `22P02` | invalid text representation | the text does not parse as the target type |
| `2200H` | sequence generator limit exceeded | the sequence has handed out its last value: raise its `MAXVALUE` (or lower `MINVALUE`), `RESTART` it, or make it `CYCLE` |
| `23502` | not-null violation | |
| `23503` | foreign-key violation | |
| `23505` | unique violation | |
| `23514` | check violation | also a row that fits no partition, or the wrong partition |
| `25001` | active transaction | `SET TRANSACTION` after the first query |
| `25006` | read-only transaction | a write in a `READ ONLY` transaction |
| `25P01` | no active transaction | `SAVEPOINT`, `DECLARE` without `WITH HOLD`, or `COMMIT AND CHAIN`, outside `BEGIN` |
| `25P02` | transaction aborted | `ROLLBACK`, then start again |
| `26000` | unknown prepared statement | `PREPARE` it again |
| `2BP01` | dependent objects exist | drop them, or use `CASCADE` |
| `2F005` | function ended without `RETURN` | give every path through the body a `RETURN <value>` |
| `34000` | unknown cursor | also a cursor its transaction's end has closed |
| `3B001` | unknown savepoint | `ROLLBACK TO SAVEPOINT` or `RELEASE SAVEPOINT` of a name the transaction does not hold |
| `3F000` | schema does not exist | |
| `40001` | serialization failure | retry the whole transaction |
| `40P01` | deadlock detected | retry the whole transaction |
| `42501` | permission denied | includes a row rejected by a policy |
| `42601` | syntax error | |
| `42701` / `42703` | duplicate / undefined column | |
| `42702` | ambiguous column | qualify it with the table name |
| `42704` | undefined object | unknown parameter, sequence, index, trigger, constraint |
| `42710` / `42723` | object / function already exists | |
| `42804` | datatype mismatch | cast explicitly |
| `42846` | cannot coerce | cast explicitly |
| `42883` | undefined function, or no matching signature | also an `EXECUTE` with the wrong argument count |
| `428C9` | writing a `GENERATED ALWAYS` column | use `OVERRIDING SYSTEM VALUE`, or omit the column |
| `42P17` | invalid object definition | a function that is not immutable in an index, generated column or partition key, or a volatile one in a `CHECK`; see [Volatility](#volatility) |
| `42P01` / `42P07` | undefined / duplicate table | |
| `42P03` | duplicate cursor | `CLOSE` the open cursor, or pick another name |
| `44000` | row violates a view's `WITH CHECK OPTION` | |
| `53100` | disk full | a spill file the disk had no room for |
| `53200` | out of memory | a stage past `work_mem` that cannot spill, a transaction past `--max-txn-write-bytes`, the resident-memory limit, or a statement past its share of the memory held in large blocks (its large values, the trees of the JSON documents it reads and its write buffers: half the memory budget); the message names the limit and the flag that raises it |
| `53400` | configuration limit exceeded | a statement whose spill files would pass `--max-spill-bytes` (its files are deleted) |
| `53300` | too many connections | only with `--reject-excess-connections`; back off and retry |
| `54000` | program limit exceeded | the request must get smaller, among others a value a statement makes, or an aggregate collects, past the size limit of one value (a quarter of the memory budget, at most 1 GiB) |
| `54001` | statement too complex | stack depth limit exceeded, or a statement, routine body or value nested past its bound |
| `55P02` | parameter cannot be changed | `server_version` and the other read-only settings |
| `57014` | query cancelled | `statement_timeout` or a client cancel |
| `P0001` | raised by a procedure's own `RAISE` | a `RAISE` that names a condition reports that code instead, in whatever class it is |
| `XX000` | internal error | |

---

## Behaviour worth knowing

These are deliberate choices. Each one is here because it can surprise you.

### Text ordering and collation

Comparison and ordering are bytewise, equivalent to a `C` collation. `COLLATE "C"` and `"POSIX"` are
accepted; locale collations are refused. Byte order is deterministic and does not change when a
system library is upgraded, which is what makes an index safe across upgrades. The visible effect is
that uppercase sorts before lowercase.

```sql
SELECT 'a' < 'B' AS byte_order;   -- false: 'B' (0x42) precedes 'a' (0x61)
```

### Fixed-width characters (`CHAR(n)`)

`CHAR(n)` is a fixed-width type. A value is stored with its trailing spaces trimmed, so comparison
and `||` treat `'ab'` and `'ab   '` as equal and `length` counts only the real characters. A `CHAR(n)`
column read out as a result on its own is blank-padded back to `n` characters, and `octet_length`
reports that full width, as it does for a cast to `CHAR(n)` (`octet_length('a'::char(3))` is 3).

### `NUMERIC` division precision

Division produces a fixed scale rather than deriving one from the operands. The value is the same;
only the number of digits kept differs. Round explicitly when a specific scale matters.

### How `JSON` is stored

A `JSON` value is stored as the text it was given, so it reads back byte for byte, and a `JSONB`
value as its parsed form. A `JSON` value written by a release before 0.1.0-beta.28 was stored
parsed and keeps reading back as it did then.

`JSON` values compare by the `JSONB` value they spell: `'{"a":1, "b":2}'::json =
'{ "b" : 2, "a" : 1 }'::json` is true, and so `DISTINCT`, `GROUP BY`, `ORDER BY`, `UNION`, `IN`,
indexes, unique and primary keys and foreign keys on a `JSON` column treat two spellings of one
document as one value. The text each row keeps is not changed by that. A document `JSONB` cannot
hold (a lone surrogate escape such as `"\ud800"`, or nesting deeper than `JSONB` reads) compares by
its text, so a comparison never fails on it. A `JSON` field of a composite value does not keep its
text: the composite is written in its canonical text form, with the field as the `JSONB` value it
spells (`'(1,"{""b"":1, ""a"":2}")'::pair` reads back `(1,"{""a"": 2, ""b"": 1}")`), so that
`DISTINCT`, `GROUP BY` and a unique index on a composite column see one value where `=` does.

Because a `JSON` value is kept as text, everything that reads it as a `JSONB` value parses it each
time: comparing `JSON` values (`=`, `DISTINCT`, `GROUP BY`, `ORDER BY`), `CAST(j AS jsonb)` and the
operators and functions only `JSONB` has. Over 200,000 documents of about 130 bytes, measured on a
laptop running on battery, `WHERE j = ...` on a `JSON` column took 0.55 s where the same query on
a release that stored `JSON` parsed took 0.03 s, `SELECT DISTINCT j` 0.52 s (was 0.06 s),
`CAST(j AS jsonb)` 0.53 s (was 0.07 s) and a `JSONB` operator on a `JSON` column 0.88 s (was
0.34 s), while the `JSON` operators and functions themselves, which read the text, got 3 to 14
times faster. Use `JSONB` for documents that are compared, grouped or searched with the `JSONB`
operators, and `JSON` for documents whose exact text matters.

### Floating-point text output is canonical

A `REAL` / `DOUBLE PRECISION` value renders in the shortest form that reads back to the same
number, switching to exponent notation outside `0.0001 .. 10^15` (`1e+20`, `2.5e-07`), and the
non-finite values render `Infinity`, `-Infinity` and `NaN`. The same rendering is used in query
results, casts to text, array elements and `COPY ... TO`, so they always agree.

A `REAL` is held and computed in double precision, like `DOUBLE PRECISION`: it keeps every digit a
double keeps and renders them (`123456789::real` is `123456789`, `0.1::real + 0.2::real` is
`0.30000000000000004`) where a single-precision type would round to about seven significant digits
(`1.2345679e+08`, `0.3`). A float placed in a JSON value by `to_json`, `to_jsonb` or `json_build_object`
becomes a JSON number written out in full, without an exponent (`to_json(1e20::float8)` is
`100000000000000000000`).

### Assigning between `TIMESTAMP` and `TIMESTAMPTZ`

A value of either type can be assigned to a column of the other and the instant passes through
unchanged. The two also compare and unify, the `TIMESTAMP` side read in the session time zone (see
[Dates, times and intervals](#dates-times-and-intervals)).

### Type coercion is explicit

The engine does not insert implicit coercions between unrelated types. Cast explicitly with
`::TYPE` when mixing them. The exceptions are the numeric widenings, `DATE` / `TIMESTAMP` /
`TIMESTAMPTZ` mixing, a quoted literal taking the type it is compared with or assigned to, a
bare `NULL` taking the type its operator needs, a `NUMERIC` or floating point value assigned to an
integer column, and `||` with one text operand.

A `NUMERIC` or floating point value assigned to an integer column (`INSERT`, `UPDATE`, and the other
assignments listed below) is rounded to the nearest integer, a `NUMERIC` half away from zero and a
floating point value half to even: `2.5` stores `3` and `-2.5` stores `-3`, while `2.5::FLOAT8`
stores `2`. A value past the column's width is `22003`. `||` with a text operand on one side
converts the other operand to its text, so `'a' || 1` is `'a1'` and `'d' || true` is `'dtrue'`; with
no text operand, as in `1 || 2`, it is refused (`42804`).

A quoted literal assigned to a column takes the column's type wherever a statement assigns one:
`INSERT ... VALUES`, `UPDATE ... SET` (with or without `FROM`), `ON CONFLICT DO UPDATE SET`, a
`MERGE` arm's `UPDATE SET` and `INSERT VALUES`, and a write to a view through its `INSTEAD OF`
trigger. So `UPDATE t SET id = '6'` stores the integer `6` in an integer column, as
`INSERT INTO t (id) VALUES ('6')` does. A literal that does not read as the column's type is refused
as the value it is: `22P02` for `'xyz'` or `'1.5'` into an integer column and `'maybe'` into a
boolean one, `22003` for a number past what the column's integer width or `NUMERIC` precision
holds. An integer column reads the literal at its declared width, and so does a comparison with
one: `'2147483648'` is a `BIGINT` value in `INSERT`, `UPDATE`, `WHERE id = '2147483648'`, `IN` and
`BETWEEN`, while it is `22003` for an `INTEGER` column, as `'40000'` is for a `SMALLINT` one. The
literal is read as the statement is analyzed, so a statement that would write no row is refused
too, and so is one `PREPARE` prepares ([Prepared statements](#prepared-statements)).
Only a literal is converted: an
expression of type `TEXT`, such as a text column, `'a' || 'b'`, `'5'::text` or `COALESCE('5', '6')`,
assigned to a column of another type is refused with `42804`, except that a vector column reads it
as the vector it spells. A parameter bound as text is a
literal here, as it is in `INSERT` and in a comparison.

A quoted literal compared with a `NUMERIC(p,s)` column (`=`, `<`, `IN`, `BETWEEN`, a simple `CASE`)
is read as a plain `NUMERIC`, as it is written: it is not rounded to the column's scale first. With
`n NUMERIC(10,2)` holding `1.51`, `WHERE n = '1.505'` matches no row, as `WHERE n = 1.505` does, and
an `UPDATE` or `DELETE` with that `WHERE` changes nothing. Only an assignment to the column rounds.

A quoted literal among the arguments of `COALESCE`, `NULLIF`, `GREATEST` and `LEAST`, or among the
results of a `CASE`, takes the type the other arguments decide: `COALESCE(age, '42')` is a `BIGINT`
when `age` is one, and `CASE WHEN d IS NULL THEN '2026-01-01' ELSE d END` is a `DATE`. The values a
simple `CASE x WHEN '1' THEN ...` compares with take the type of `x`. When every argument is a
literal the result is `TEXT`. A literal that does not read as the type is refused as the value it
is, as in a comparison. The literal takes the type without its modifier, so it is not rounded: with
`n NUMERIC(10,2)`, `COALESCE(n, '2.345')` is `2.345` where `n` is NULL, and the result is a plain
`NUMERIC`. A `DEFAULT` set by `ALTER TABLE ... ALTER COLUMN ... SET DEFAULT` reads a quoted literal
as the column's type, as one in `CREATE TABLE` or `ADD COLUMN` does; it is stored in the column, so
it takes the column's scale (`SET DEFAULT '2.345'` on a `NUMERIC(10,2)` column stores `2.35`).

A value of another type written to a column (by `INSERT ... VALUES`, `INSERT ... SELECT`, `UPDATE`,
`ON CONFLICT DO UPDATE` or `MERGE`) is converted when the pair has an assignment cast, and refused
with `42804` otherwise:

| Column | Takes, converted |
| --- | --- |
| `TEXT`, `VARCHAR(n)`, `CHAR(n)` | a value of any type, as its text form (`1 = 1` is stored as `true`); the length rule then applies, so `70000::int` into `VARCHAR(3)` is `22001` |
| `SMALLINT`, `INTEGER`, `BIGINT` | a wider integer, `NUMERIC`, `REAL` or `DOUBLE PRECISION`, rounded half away from zero for `NUMERIC` and to even for a float; a value past the column's range is `22003` |
| `NUMERIC`, `REAL`, `DOUBLE PRECISION` | any number |
| `DATE` | a `TIMESTAMP` or `TIMESTAMPTZ` (its date) |
| `TIMESTAMP`, `TIMESTAMPTZ` | a `DATE` (midnight) or the other timestamp type |
| `TIME` | a `TIMESTAMP`, `TIMESTAMPTZ`, `TIMETZ` (its time of day) or `INTERVAL` (its time part) |
| `TIMETZ` | a `TIMESTAMPTZ` (its time in the session zone) or a `TIME` (in the session zone) |
| `INTERVAL` | a `TIME` |
| `INET`, `CIDR` | the other one |

A pair not in the table, such as a `TIME` into a `DATE`, a `BOOLEAN` into an integer column or a
`TIMESTAMP` into a `TIMETZ`, is refused. So is a number or boolean written as a bare literal into a
text column (`INSERT INTO t (s) VALUES (42)`): a parameter sent without a type is bound as the
literal its text reads as, `'007'` as the integer `7`, and storing `7` would change what was sent.
Quote the value or cast it (`42::int`). `COPY ... FROM` reads each field as the column's type from
its text instead.

### `SERIAL` columns are `integer`

`SERIAL`, `BIGSERIAL` and `SMALLSERIAL` all report their type as `integer`. Declare
`BIGINT GENERATED ALWAYS AS IDENTITY` when the key must be reported as a `BIGINT`.

### Identifiers fold to lower case

`Users` and `users` name the same table; `"Users"` (double-quoted) keeps its case and is a
different name. Identifiers are ASCII letters, digits and `_`. A quoted identifier may not hold a
control character, such as a NUL or a line break (`42602`). A `DROP` of an object whose name holds
one, which an earlier release allowed, is still accepted.

### Names that hold a dot

The owner and grant records name an object `schema.name`, and a view, materialized view, type or
routine of `public` by its name alone, so a schema name, the name of a type or a domain, and the
name of a plain or materialized view, function or procedure of `public`, may not contain a dot
(`42602`). Any other quoted name may: a table `"a.b"` in `public`, or a view, materialized view,
function or procedure `s."a.b"` of another schema. A data directory made by an earlier release may
hold such names; their objects are a superuser's until moved (see Upgrades in the [deployment
guide](deployment.md#upgrades)).

### Comments may go anywhere

`-- …` runs to the end of the line and `/* … */` may span lines and nest
(`/* outer /* inner */ still a comment */`). A comment may come before, after or inside any
statement without changing it. Inside a string, a quoted identifier or a `$$ … $$` body the same
characters are plain text.

### Materialized views are snapshots

A materialized view holds the result from the last `REFRESH`. Incremental maintenance is opt-in with
`WITH (incremental = true)`, and asking for it on a body that cannot be maintained incrementally is
an error rather than a silent downgrade. Writing the option twice is refused with `22023`.

### Serialization conflicts and the auto-commit retry

Concurrency control is optimistic and locks do not wait: two sessions writing the same row make one
fail with SQLSTATE `40001` rather than queue.

A single statement outside a transaction is retried by the server when the engine reports such a
conflict, because it committed nothing and showed the application no intermediate result. Inside
`BEGIN ... COMMIT` it is not, because a statement there may follow others whose results the
application already acted on.

The statements an extended-query pipeline sends between two `Sync` messages, outside a transaction
block, run as one implicit transaction (see the wire protocol, section 10.2). When one of them
meets a conflict, the server rolls the group back and runs the whole group again, from the first
of its statements, with the same budget and back-off, provided that:

- the client has received none of the group's replies yet. The server holds replies until it has
  to wait for more of the client's messages, or until they pass 64 KiB, so a group sent in one
  write whose replies stay small qualifies;
- every statement of the group is a `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `VALUES`, `TABLE` or
  `WITH` query;
- the group's messages total at most 8 MiB.

A simple query sent before the group's `Sync` is part of the group and runs again with it. When
the group cannot be run again, or the budget runs out, the client gets the `40001` and nothing of
the group was applied, so the client retries the whole group. A query of several statements sent
as one simple query is not retried by the server.

Neither a statement nor a group is run again when its failed attempt did something a rollback does
not undo: took or released an advisory lock, set a sequence with `setval`, or cancelled a session's
statement with `nusadb_cancel_session`. This holds wherever the call was made, in the statement
itself or in a view, function or trigger it ran. The client then gets the `40001`, and the
advisory lock is held once. A `40001` or `40P01` that a function raises itself
(`RAISE ... USING ERRCODE = '40001'`) is that function's answer and is never retried.

A cancel request, or `statement_timeout`, also ends the retries of a group: the timeout counts from
the start of the group's first attempt, and the group then fails with `57014` instead of its
conflict, with nothing of it applied.

```sql
SET max_autocommit_retries = 50;   -- 0 turns the retry off
```

The budget is a bound, not a promise: a conflict that outlives it is reported unchanged, so an
application's own retry loop still sees its `40001`. A retry re-runs the statement (or the
group), so `now()` and `random()` produce fresh values and a sequence consumed by a failed attempt
leaves a gap. Pair the
budget with `statement_timeout` if you want an upper bound on how long one statement may hold a
connection.

### Memory budgets: spill or fail, never silently swap

A sort, `DISTINCT`, `GROUP BY`, `DISTINCT` aggregate, set operation, hash join, `UNION ALL`
recursive CTE or CTE computed once whose input exceeds the work-memory budget streams the overflow
to the spill directory (`--spill-dir`, by default `<data-dir>/tmp`), and a spilled sort, `DISTINCT`
or `GROUP BY` streams its result back from there, so the result may be larger than the budget. The
budget is derived from the host's memory unless `--work-mem` sets it (see
[deployment](deployment.md)), and is 32 MiB on a host whose memory cannot be read. Every value
counts against it with the bytes it holds: text, JSON, byte strings, full-text documents and
queries, XML, bit strings, vectors, arrays, ranges and geometric paths alike. A stage that holds its
whole input and cannot spill it (the set of an `IN`, `ANY` or `ALL` subquery, the inner side of a
nested-loop or lateral join, the result of a `UNION` recursive CTE), an aggregate whose result is
what it collects (`array_agg`, `json_agg`, `string_agg`, `json_object_agg`, the ordered-set
aggregates), and every stage when the spill directory cannot be created, fails with `53200` as soon
as it passes `--work-mem`, with an error naming the limit, the bytes involved and how to raise it,
and the server stays responsive. The stages of one statement together hold at most the statement's
share of the budget, those of every running statement together at most the stages share, and with
the aggregates that collect their result at most the server's share (see
[deployment](deployment.md)): past a share, a stage spills early, or is refused with `53200` where
it cannot. The spill files of every running statement together hold at most
`--max-spill-bytes`: a statement whose spill would grow past it fails with `53400`, and its files
are deleted. `EXISTS` reads its subquery's first row only. Window functions evaluate each
partition in memory when it fits and from disk when it does not; over a partition larger than the
budget only a `RANGE` / `GROUPS` frame with an offset, or an aggregate frame that has to hold its
rows (one with `EXCLUDE`, a floating-point `sum` or `avg`, or `array_agg` and similar), holding more
rows than the budget fails. `DISTINCT ON` and `ROLLUP` / `CUBE` / `GROUPING SETS` spill as well.
`SET work_mem` moves both the budget and the point where spilling starts.

### `TABLESAMPLE` samples per row

`TABLESAMPLE BERNOULLI (n)` and `SYSTEM (n)` keep each row with probability `n`%, drawn before
the `WHERE` filter runs. Both methods sample per row here. Elsewhere `SYSTEM` samples storage
pages, a physical grouping this engine does not reproduce; any subset is a valid
sample and the 0% / 100% endpoints agree exactly. `REPEATABLE (seed)` makes the draw
deterministic across repeated scans. A percentage outside `[0, 100]` is `2202H`; an unknown
method is `42704`. Supported on a base table (including an inheritance parent); not on a CTE,
view, derived table, or JOIN input.

### Capacity and memory

Table pages live in a page cache over the last checkpoint image: pages are loaded on first use,
clean pages are evicted and changed pages spill to a scratch file, so table data is bounded by
disk. See [deployment](deployment.md) for what still has to fit in memory.

---

## Not accepted

A statement of a kind the engine does not run is refused with `0A000` naming that kind, for example
`unsupported SQL construct: DISCARD ALL`. These are recognised and refused with `0A000` and a clear
message rather than half-implemented:

- `LIST` partitioning over several columns;
- `EXCLUDE` constraints with an operator other than `=` or `&&`, and ones on a partitioned table;
- a multi-column `CYCLE` clause, or its `TO ... DEFAULT ...` marker form;
- `EXECUTE ... USING`, and arguments to a trigger function;
- aggregating a row value with anything but `count`;
- `LOCK TABLE` modes other than `ACCESS SHARE` and `ACCESS EXCLUSIVE`;
- `SET NAMES`, and an IANA region name as the session time zone;
- locale collations (only `"C"` / `"POSIX"`);
- `COPY` to or from a file or program (only `STDIN` / `STDOUT`);
- full-text configurations other than `simple`, `english`, and `indonesian`, and full-text prefix matching;
- `IGNORE NULLS` / `RESPECT NULLS` on window functions;
- a `DEFAULT` or `COLLATE` on a domain;
- a `LANGUAGE` other than `SQL` or `nusascript` for a function, or other than `SQL` for a procedure
  (whose body may still be a NusaScript `BEGIN ... END` block);
- `SECURITY DEFINER` and `LEAKPROOF` functions;
- `REFRESH MATERIALIZED VIEW ... CONCURRENTLY` or `... WITH NO DATA`;
- a `LIMIT`, `FETCH FIRST` or `OFFSET` count that is an expression rather than a number or a
  parameter (`LIMIT 1 + 1`, `LIMIT (SELECT 2)`);
- a cursor over a `WITH` query that changes data
  (`DECLARE c CURSOR FOR WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d`);
- a column named with its schema outside `public` (`app.t.x`; write `t.x`, or the table's alias);
- a foreign key that references columns covered only by a unique index (`CREATE UNIQUE INDEX`)
  rather than by a `PRIMARY KEY` or `UNIQUE` constraint (`42601`; declare the columns `UNIQUE`, or
  add the constraint with `ALTER TABLE ... ADD UNIQUE (columns)`);
- renaming a schema, a sequence or an index (`ALTER SCHEMA ... RENAME TO`,
  `ALTER SEQUENCE ... RENAME TO`, `ALTER INDEX ... RENAME TO`), and renaming a view's columns
  (`ALTER VIEW ... RENAME COLUMN`).

Renaming a schema or a sequence, and materialized views, types and domains outside the default
schema, are planned for a later release. Until then those statements are refused with `0A000` as
described above, and nothing is changed.

A statement runs on a stack of its own size (16 MiB unless the server is started with
`--statement-stack-size`). Everything a statement nests or recurses through counts against it
together: its expressions and subqueries, the views, CTEs and SQL functions folded into it, the
NusaScript routines and triggers it runs. A statement that would need more is refused with `54001`
(stack depth limit exceeded) at the step that would run short, and the session goes on. A few
bounds also hold on their own, checked before anything is built: a statement's text may nest 1000
levels, a NusaScript body 2000, a `jsonpath` filter 2000 (each parenthesis and each `!` a level)
and a `tsquery` 100, and one `FROM` clause may join 4096 relations; past them the statement is
refused with `54001` naming the bound. A view that reads itself through its own body is refused
with `42P17`. Ordinary queries are nowhere near any of these.
