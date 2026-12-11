# 0008 — A caller picks checks by name

Status: accepted

Amends [0007](0007-a-whole-repo-run-from-the-same-list.md).

## Decision

`madoqua check` took two repeatable flags, `--skip <name>` and `--only <name>`.
`--only` keeps the checks it names, `--skip` then removes the ones it names,
and the names are a check's `name`, matched exactly, among the checks the full
run has after `when`, the overlay and `MADOQUA_SKIP` were applied.

A name that matches no check is an error, exit `2`, and the message lists the
names the run has. Nothing runs.

The flags are on `check` only. The hook has no arguments — git calls it — and
keeps `MADOQUA_SKIP`.

## Why

A caller that runs `madoqua check` as a gate many times in a row — an agent
orchestrator did, on every commit of a run — wants the fast checks each time
and the whole list once. With a five-minute test suite in the list, the suite
was half of a three-hour run. The only way to leave it out was a variable of
the one tool (`PYTEST_ADDOPTS`), which works only for pytest and is written
nowhere in the configuration.

Flags rather than named profiles in the configuration (`when = "gate"`,
`--profile gate`), which the same request proposed. A profile is the third run
ADR 0007 said would turn `when` into a list and `full_cmd` into a table keyed
by run, and one caller is not yet enough to know that shape. Two checks with
two names and a flag say the same thing with keys that already exist, and the
choice still lives in a repository file: the one that defines the gate.

An unknown name is an error, where `MADOQUA_SKIP` ignores one, because the
caller here is a script. A mistyped `--skip` that was ignored would run the
slow check on every commit and look like it worked; a mistyped `--only` would
print `check ok` having run nothing. The error doubles as the answer to "what
names are there", which `--help` cannot give without reading the repository's
configuration before the arguments are parsed.

The exit code is `2`, not `1`: the run did not happen, so there is no finding
(ADR 0001). The names are validated before the virtualenv guard for the same
reason an unreadable config is.

## What it costs

There are two ways to skip a check and they disagree about a wrong name:
`MADOQUA_SKIP` is silent, `--skip` refuses. Changing the variable to match
would break hooks whose environment names a check a repository does not have.

A check `MADOQUA_SKIP` already dropped is unknown to `--skip`, so naming it in
both is an error rather than a no-op.

A partial run prints the same `check ok` as a full one. What tells them apart
is the list of names after the colon, and a caller that only reads the exit
code cannot tell at all — it has to know which command it ran.

The gate's choice is on a command line, not in `[tool.madoqua]`: reading the
configuration does not say which checks the gate runs.

## What would make us revisit it

A second caller with a different subset, or the same `--skip` list copied into
several scripts — at which point the subset wants a name in the configuration,
and that is the profile this record put off.
