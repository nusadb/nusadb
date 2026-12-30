---
name: nusadb-git
description: "Use for the path of a NusaDB change from issue to commit: opening an issue (bug report or feature request), creating and naming the branch, keeping it current with master, staging, splitting commits and writing commit messages. Triggers: open an issue, file a bug, feature request, issue template, new branch, branch name, fork, upstream, rebase on master, commit, commit message, git add, squash, amend, before push. NOT for diagnosing the bug itself (use nusadb-debug), lint and doc settings (use nusadb-code-standards), or reviewing someone else's change (use nusadb-code-review)."
---

# Issue, branch, commit

The source of truth is [`docs/contributing/workflow.md`](../../../docs/contributing/workflow.md),
with the lint settings in [`code-standards.md`](../../../docs/contributing/code-standards.md). Read
them before you start; this file is only the list of rules that must not be missed.

## 1. Issue

- Every change starts from an issue, since its number goes into the branch name. Search open and closed issues first; add to an existing one instead of opening a duplicate.
- Use a template from `.github/ISSUE_TEMPLATE/`: `bug_report.md` (title starts `[bug] `) or `feature_request.md` (title starts `[feat] `). Fill every section; write "unknown" rather than deleting one.
- Bug: version (`SELECT version()`) or commit, OS and architecture, the smallest SQL script from an empty database that shows it, expected versus actual with the exact error code and message, and the log or backtrace (`RUST_BACKTRACE=1`). Reproduce it yourself before filing. Put "data loss", "corruption" or "wrong result" at the top when it applies.
- Feature: the problem and who needs it before the proposed SQL or API; list the alternatives.
- One problem per issue. The title states the problem in a sentence, not a question or one word.
- Never describe a vulnerability publicly: use the private vulnerability report form, or ask for a private contact without details.
- A change to the on-disk format, the wire protocol, the crate layering or a user-visible behaviour needs a short plan in the issue and a maintainer's agreement before code.
- With the command-line client: `gh issue create --title "[bug] ..." --body-file issue.md`, where `issue.md` follows the sections of the bug report template, or `gh issue create --web` to pick the template in the browser.

## 2. Branch

- Never commit to `master`; every change goes through a branch and a pull request.
- External contributors work in a fork with the original as `upstream`: `git remote add upstream https://github.com/nusadb/nusadb`.
- Start from the latest master, never from another feature branch: `git fetch upstream && git switch -c '<kind>/#<issue>-<topic>' upstream/master`.
- Name it `<kind>/#<issue>-<topic>`. Kind is one of `feat`, `fix`, `docs`, `test`, `perf`, `refactor`, `chore`. Issue is the number of the issue the branch works on. Topic is a few lowercase hyphenated words saying what it does: `fix/#123-numeric-literal-rounding` for issue #123. No personal names, dates or other ids. Always quote the name in the shell because of the `#`.
- One concern per branch. An unrelated problem found on the way gets its own issue and branch.
- Stay current with `git fetch upstream && git rebase upstream/master`, not a merge of master into the branch. Check `git status` is clean first.
- Before review, rebase and tidy freely. After review has started, add commits instead of rewriting reviewed ones unless asked; never force-push to a branch someone else also pushes to.

## 3. Commit

- Run the Rust checks CI runs before pushing: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --workspace --no-fail-fast`. While iterating, the crate's tests and the area's `.slt` files are enough.
- Stage by path or hunk (`git add <path>`, `git add -p`), never `git add -A` or `git add .`. Read `git diff --cached` before committing.
- Nothing stray: no `dbg!`, `println!`, commented-out code, local data directories, logs or editor files.
- Every commit builds and passes tests on its own. A behaviour change comes with the test that fails without it, in the same commit, and with the `docs/` page that describes it. Moves and renames go in a separate commit before the behaviour change.
- Every commit has a full message; follow the example in the guide. Subject: one short imperative sentence about the behaviour, no final full stop, at most 72 characters ("Refuse role renames that would take over rows under the new name"). A Conventional Commits prefix is accepted; do not mix styles in one pull request.
- Body, wrapped at 72 characters, always present, in this order: Problem (what was wrong or missing, as the user sees it, with the error code), Cause (the faulty code path, or for a feature why this design and which alternatives were rejected), Change (what the code does now by area, new names, what deliberately did not change), Compatibility (data format, wire protocol, upgrade and downgrade, defaults, performance, privileges; write "no change to ..." rather than omitting it), Tests (what was added, that it fails without the change, what else was run, with numbers and hardware for a benchmark), and last the issue line `Fixes #123` or `Refs #123`.
- Docs-only, test-only or mechanical commits may shorten Cause and Compatibility to one line each, but still say what, why and how it was checked. No long pasted logs.
- No tracker ids other than the issue number, no codenames or names of other database products in the message, code, comments or docs.
- The author is the person responsible for the change; do not add co-author trailers for tools.
- When one pull request carries several commits for one issue, only the last ends `Fixes #N`; the others end `Refs #N`. Every commit compiles and passes its tests on its own.
- To fix a message in a series, replay it and amend the message only, then check with `git diff --quiet old new` that the tree did not change.
- A macOS job that ends `cancelled` after waiting for a runner is not a failure; rerun the failed jobs. A test failing on one platform only is usually a timing assumption in the test: fix the test, do not retry until green.
- Then push the branch to your fork and open a pull request against `master` with the template filled in and the issue linked.
