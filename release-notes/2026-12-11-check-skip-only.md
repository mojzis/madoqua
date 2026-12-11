---
kind: added
---

`madoqua check --skip <name>` leaves a check out and `--only <name>` runs just the named ones, so a gate can run the fast checks on every commit and the slow test suite once. Both are repeatable, and a name no check has exits with code 2 and lists the names.
