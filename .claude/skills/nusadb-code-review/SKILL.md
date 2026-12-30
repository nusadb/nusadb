---
name: nusadb-code-review
description: "Use when reviewing a NusaDB pull request or diff, or reviewing your own change before asking for review: merge readiness, regression risk, invariants of durability, isolation, privileges and protocol compatibility, and an adversarial pass. Triggers: review this, code review, pull request, is this safe to merge, check this diff, pre-merge, second opinion, adversarial review. NOT for designing a feature from scratch (use nusadb-stage-builder) or fixing a known bug (use nusadb-debug)."
---

# Code review

The source of truth is [`docs/contributing/code-review.md`](../../../docs/contributing/code-review.md). Read it
before you start; this file is only the list of rules that must not be missed. If the guide and the
code disagree, the code wins and the guide needs fixing in the same change.

Must follow:

- Read the description and the tests first; a change without a test that would fail without it is the first finding. Then read the whole diff.
- Do not spend review time on what CI checks (format, clippy, docs build, release scripts, tests on three systems, container image).
- Apply the per-area checklist in the guide: storage and recovery, transactions and concurrency, SQL, wire protocol.
- Re-read the diff as someone else: the durability saboteur, the concurrency skeptic, the boundary hunter, the unprivileged user, the operator upgrading, the maintainer a year from now.
- A finding needs evidence, ideally a failing test. Rank findings: data loss or exposure, wrong results, crashes and hangs, then the rest. Say which block the merge.
- Ask for a split when a move is mixed with a behaviour change, or two behaviours are mixed.
- Check that comments, docs and messages carry no tracker ids or names of other database products.
- For a fix, re-run the reproduction of every earlier round of the same bug, not only the new one; fixes in this area tend to move the failure to the next spelling or call path.
- When the same class of finding comes back three times, ask for a change of approach rather than another case.
- For changes to privileges or stored data, apply nusadb-security-probes and nusadb-upgrade-compat, and check that legitimate callers still work.
