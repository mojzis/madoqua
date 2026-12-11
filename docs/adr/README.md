# Architecture decision records

One file per decision, numbered, past tense, short. A record says what was
decided, what it costs, and what would make us revisit it — not how the code
works. That belongs in [`../dev/ARCHITECTURE.md`](../dev/ARCHITECTURE.md).

Records are immutable once merged. Changing your mind means a new record that
supersedes the old one, and a `Superseded by` line added to it. A record that
extends rather than replaces an earlier one gets an `Amended by` line instead —
same rule, same one permitted edit: a reader who consults only the old record
has to be able to find out that it is no longer the whole story.

| # | Decision | Status |
|---|---|---|
| [0001](0001-exit-codes-are-a-contract.md) | `0` / `1` / `2` are three distinct answers | accepted |
| [0002](0002-the-seams-the-hook-needs.md) | The seams the hook needs | accepted |
| [0003](0003-timestamps-are-utc-and-dependency-free.md) | Timestamps are UTC, and we compute them ourselves | accepted |
| [0004](0004-the-guide-is-the-docs.md) | The guide ships the docs, and it is a seam | accepted |
| [0005](0005-git-paths-come-from-git.md) | The paths under `.git` come from git | accepted |
| [0006](0006-each-step-says-which-files-wake-it.md) | Each step says which staged files wake it | accepted |
| [0007](0007-a-whole-repo-run-from-the-same-list.md) | A whole-repo run, from the same list of checks | accepted |
| [0008](0008-a-caller-picks-checks-by-name.md) | A caller picks checks by name | accepted |
