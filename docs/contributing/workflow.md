# From issue to commit

This guide covers the steps around a change: reporting or picking up an issue, making a branch, and
committing. What goes into the change itself is in the other guides; start with
[adding a feature end to end](adding-a-feature.md) or [debugging](debugging.md).

## 1. The issue

Every change starts from an issue, because the issue number is part of the branch name (section
2). For a typo or a one-line fix a short issue is enough. A larger change (a new statement or
function, a behaviour change users will notice, anything touching the on-disk format, the wire
protocol or the crate layering) needs the plan described below before any code.

Search the open and closed issues first. If one already covers it, add what you know there instead
of opening a second one.

There are two templates in `.github/ISSUE_TEMPLATE/`:

- The bug report template (`bug_report.md`, title starts with `[bug]`). A good report lets someone
  else see the bug on their own machine within a few minutes:
  - the NusaDB version (`SELECT version()` or the image tag) or the commit, and the OS and
    architecture;
  - the smallest SQL script or command sequence that shows it, starting from an empty database;
  - what you expected and what happened, with the exact error code and message;
  - the server log around the failure, a backtrace (`RUST_BACKTRACE=1`) for a panic, or the seed of
    a failing seeded test.

  Say at the top if it is data loss, corruption or a wrong result. Those come first.
- The feature request template (`feature_request.md`, title starts with `[feat]`). Describe the
  problem before the solution: what cannot be done today, and who needs it. Then the SQL or API you
  would expect, and the alternatives you considered. If the feature has a well-known meaning in the
  SQL standard, say which part of it you need.

One problem per issue. A title is a statement of the problem ("COALESCE rounds a quoted literal to
the scale of a NUMERIC column"), not a question or a single word.

### Security problems

Do not describe a vulnerability in a public issue. Use the repository's private vulnerability
report form if it is enabled (Security tab, "Report a vulnerability"). If it is not, open an issue
that only asks the maintainers for a private contact, without any detail of the problem.

### Working on an issue

Say in the issue that you are taking it before you start, so two people do not build the same thing.
For a larger change, write a short plan in the issue (the layers and crates it touches, what the
user will see, how you will test it) and wait for a maintainer to agree before you write the code.

## 2. The branch

`master` is the trunk: every commit on it is meant to build and pass CI, and releases are tagged
from it.
Nobody commits to it directly; changes arrive through pull requests.

External contributors fork the repository and work in the fork. Keep the original as a second
remote so you can stay current:

```bash
git clone https://github.com/<you>/nusadb
cd nusadb
git remote add upstream https://github.com/nusadb/nusadb
git fetch upstream
```

Start every branch from the latest `master`, never from another feature branch:

```bash
git fetch upstream
git switch -c 'fix/#123-numeric-literal-rounding' upstream/master
```

Branch names are `<kind>/#<issue>-<topic>`, where `<issue>` is the number of the issue the branch
works on:

| Kind | For |
| --- | --- |
| `feat/` | new behaviour users can see |
| `fix/` | a bug fix |
| `docs/` | documentation only |
| `test/` | tests only |
| `perf/` | a speed or memory change with no behaviour change |
| `refactor/` | restructuring with no behaviour change |
| `chore/` | build, CI, dependencies, tooling |

The topic is a few lowercase words joined by hyphens that say what the branch does:
`feat/#87-alter-index-rename` for issue #87, `fix/#123-numeric-literal-rounding` for issue #123.
No personal names, dates or other ids.

Quote the name in the shell (`'fix/#123-numeric-literal-rounding'`): some shells treat `#` as a
comment or a pattern character, and an unquoted name can end up cut short.

One branch holds one concern. If you find an unrelated bug on the way, note it in an issue or fix it
on its own branch.

Keep the branch current by rebasing, not merging:

```bash
git fetch upstream
git rebase upstream/master
```

Rebase your own branch freely before review. Once a review has started, add commits rather than
rewriting the ones a reviewer has read, unless the reviewer asks you to squash.

## 3. The commit

### Before you commit

Run the Rust checks CI runs (see [code standards](code-standards.md) for what each one enforces):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo test --workspace --no-fail-fast
```

While iterating, run the tests of the crate you touch (`cargo test-sql`, `cargo test-btree` and so
on) and the `.slt` files of your area; run the whole suite before you push.

Then read your own diff, staged file by file (`git add -p` or `git add <path>`), not with `git add
-A`. Look for:

- debugging leftovers: `dbg!`, `println!`, commented-out code, test files you created by hand;
- files that do not belong to this change (editor settings, local data directories, logs);
- a behaviour change without a test that fails without it;
- a docs page under `docs/` that now says something untrue;
- tracker ids, codenames or names of other database products in code, comments or docs.

### What one commit holds

Each commit builds and passes the tests on its own, so the history can be bisected. A commit is one
step a reviewer can follow: a test and the fix that makes it pass belong together; a large move or
rename goes in its own commit before the behaviour change, never mixed with it.

### The message

Every commit has a full message: a subject line, a blank line, and a body that a reader can follow
without opening the diff or the issue. Someone running `git log` or `git blame` years from now
should learn from it what was wrong, why the change was made this way, and how it was checked.

```
Keep quoted literals in COALESCE, CASE and NULLIF unrounded

Problem: a quoted literal beside a NUMERIC(10,2) column took the
column's type modifier and was rounded before the expression was
evaluated. COALESCE(n, '2.345') returned 2.35 when n was NULL, and
NULLIF(n, '1.505') returned NULL for a row holding 1.51: a silently
wrong result.

Cause: the analyzer coerced the literal to the full resolved type of
the other argument, modifier included, instead of to its base type.

Change: the literal is now coerced to the base type (NUMERIC without
precision and scale) and the expression's normal result typing
applies afterwards. The same path is used by GREATEST and LEAST.

Compatibility: no change to the data format or the wire protocol.
Queries that returned a rounded value now return the literal's value.

Tests: an .slt file covers each function with NUMERIC(p,s), INTEGER
and TEXT arguments, NULL on either side, and the literal in each
position; it fails on the previous commit. Ran cargo fmt, clippy with
-D warnings, cargo doc and the nusadb-sql and nusadb-e2e tests.

Fixes #123
```

The subject:

- one short imperative sentence about the behaviour, without a final full stop, at most 72
  characters: "Refuse role renames that would take over rows under the new name", not "Fixed bug" or
  "Update analyzer.rs";
- most of the history uses a plain sentence; a Conventional Commits prefix (`feat:`, `fix:`,
  `docs:`, `test:`, `perf:`, `refactor:`, `chore:`) is also accepted, but do not mix both styles in
  one pull request.

The body, wrapped at 72 characters, in this order:

1. Problem: what was wrong or missing, as a user or caller sees it: the statement, the input,
   what happened and what should have happened, with the error code if there was one. For a new
   feature, what could not be done before.
2. Cause: for a fix, why it happened: the code path and the mistake in it. For a feature, why
   it is built this way, and the alternatives you rejected and why.
3. Change: what the code does now, by area (parser, planner, executor, storage, wire, docs).
   Name new functions, types, settings, error codes and docs sections. Say what deliberately did
   not change.
4. Compatibility: anything an operator or a client must know: data format, wire protocol,
   upgrade and downgrade, defaults, performance, privileges. Write "no change to ..." rather than
   leaving it out, so the reader knows it was considered.
5. Tests: which tests were added or changed, that they fail without the change, and what else
   you ran (the CI checks, a benchmark with its numbers and hardware, a manual check with its
   commands).
6. Issue: the last line refers to the issue: `Fixes #123` when the commit closes it, `Refs
   #123` when it is one step of several.

A docs-only, test-only or purely mechanical commit (a rename, a dependency bump) may shorten
Cause and Compatibility to one line each, but it still says what changed, why, and how it was
checked.

Other rules for the message:

- No tracker ids other than the issue number, no codenames, no names of other database products.
- No pasted logs longer than a few lines; put long output in the pull request instead.
- The author is the person responsible for the change. Do not add co-author trailers for tools.

### Then

Push the branch to your fork and open a pull request against `master`. Fill in the template (layer,
crates touched, the checklist), link the issue, and say how you tested the change. The
[code review guide](code-review.md) lists what reviewers will look for.
