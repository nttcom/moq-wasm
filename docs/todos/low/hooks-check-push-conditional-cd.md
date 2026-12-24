# [XS] Check the right checkout when a push command changes directory conditionally

Next: add a failing case to `.github/scripts/test_check_push.py`, then fix `push_directories` (`.claude/hooks/check-push.py:25`).

## Goal

A stale checkout is not pushed unchecked. A `cd` inside an `if` branch, loop or subshell is applied to the later `git push` even when the shell stays where it was.
