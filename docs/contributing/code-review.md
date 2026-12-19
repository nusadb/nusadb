# Code review

What a reviewer checks before a change merges, and how to review your own change before asking
someone else to. The aim is to find the bug that the author's mental model hides, which means
reading the diff with a different model, not nodding along to the author's.

## Before reading the diff

Know what the change claims to do. Read the pull request description and the tests first: the tests
say what the author thinks the behaviour is, and a missing test is the first finding. Then read the
whole diff, not a sample, and open the surrounding code for anything that changes a function's
contract.

CI runs formatting, clippy with warnings denied, the docs build, a test of the release scripts, the
tests on three operating systems, and a build and smoke test of the container image. Do not spend
review time on what those catch. Spend it on what they cannot.

## The checklist

### Every change

- There is a test that would fail without the change, at the lowest layer that shows the behaviour
  ([testing](testing.md#what-a-change-needs)).
- The dependency direction holds: no inner crate imports an outer one, nothing below the wire
  layer becomes async ([architecture](architecture.md)).
- No `unwrap`, no `as` narrowing of a length written to disk or the wire, no `#[allow]` without a
  reason, no new `unsafe` without a `SAFETY` comment and a scalar comparison test
  ([Rust patterns](rust-patterns.md)).
- Errors carry the right SQLSTATE class and a message that names what was refused. A user mistake is
  never `XX000`.
- Documentation changed with the behaviour: the SQL reference, the protocol document, deployment
  flags, and comments that describe the old behaviour.
- Comments, docs and messages contain no tracker ids and no names of other database products.

### Storage, log and recovery

- A page change and its log record are applied under the same latch and in replay order, and pages
  still reach durable storage only through a checkpoint. A new write-back path is log-before-apply.
- Recovery distinguishes a torn tail (truncate) from damage in the middle of the log (refuse).
- A failure that leaves durable state unknown stops the process or the database; it is not returned
  as an ordinary error.
- A changed record kind, image or page layout raises the format version, ships an upgrade step and a
  fixture from the old format, and refuses newer formats.
- Rollback still leaves no version behind.
- New files holding row data are sealed when encryption is on, and removed or recycled correctly on
  every exit path.

### Transactions and concurrency

- Conflicts surface as `40001`, never as a wrong constraint error or an internal error, and nothing
  starts waiting on a lock.
- Every read uses the right view: a statement view under `READ COMMITTED`, the pinned one otherwise,
  last committed for privileges.
- `SERIALIZABLE` checks still see every row the transaction read, including through a new access path.
- Latch order matches the existing code, no latch is held across a call that may take another one,
  and no lock guard lives across an `.await`.
- There is a stepped interleaving test for each anomaly the change could introduce.

### SQL

- The change works on both executor paths where the plan can take either, and a differential test
  shows they agree.
- Every row loop has a cancel check point, every growing buffer counts against `work_mem` or spills,
  and recursion calls the stack check.
- Privileges are checked for every object reached, including indirectly; policies run before user
  expressions; catalogs show only permitted objects.
- The plan cache cannot return a plan that depends on something its key does not include.
- Unsupported variants are refused with `0A000`, and a negative test pins the refusal.

### Wire protocol

- Old minors see byte-identical output; new messages are gated on the negotiated minor.
- Decoders check lengths before allocating; encoders fail instead of truncating.
- The protocol document and the docs-vs-code test are updated for new classes and tags.

## Review with a different mind

Self-review fails because the reviewer shares the author's assumptions. Break them deliberately by
reading the diff several times, each time as someone with a different goal.

The saboteur of durability asks: if the process dies between any two lines of this change, what is
on disk, and does recovery produce exactly the committed transactions? Which fsync, rename or
truncate does this rely on, and what happens if it fails?

The concurrency skeptic asks: what if another transaction commits between this read and this
write? What if two sessions run this at once, or a checkpoint, purge or `DROP` runs in the middle?
Which latch makes this safe, and where is it taken?

The boundary hunter feeds the code `NULL`, empty input, a single row, the maximum value of each type,
a value one past a limit, a name with a dot or a quote in it, a schema-qualified name, a temporary
table, a partitioned table, a very wide row.

The unprivileged user asks: what can I learn or change through this that I could not before, as a
role without grants, through a view, a function, an error message or a timing difference?

The operator asks: what happens on upgrade from the previous release, on a restart in the middle, with
encryption on, on a standby, after a restore, on Windows, with a full disk?

The future maintainer asks: will I understand in a year why this is correct? Is the invariant
written down next to the code, and is there a test that names it?

A finding needs evidence. "This might race" is a question; "these two steps in this order lose the
update, here is the test" is a finding. When you are unsure, write the test and run it rather than
argue. Rank what you report: things that lose or expose data, then wrong results, then crashes and
hangs, then everything else. Say clearly which findings block the merge.

## Reviewing a large change

Ask for it to be split if it mixes a move or rename with a behaviour change, or two unrelated
behaviours. For a change you cannot fully hold in your head, list its invariants first (what must
always be true before and after), then check each one against the diff, rather than reading line by
line and hoping to notice.
