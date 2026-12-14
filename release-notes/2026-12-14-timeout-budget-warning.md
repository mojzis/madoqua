---
kind: added
---

A step that finishes after using 75% or more of its `timeout_s` now prints a warning on stderr, such as `pytest took 244.0s of its 300s budget`. Set `timeout_warn_pct` to change the threshold (0 turns it off), and give the step a `slow_hint`, such as `pytest --durations=20`, to show with the warning and after a timeout.
