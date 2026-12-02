# [XS] Rewrite `cancel_as_it_resumes` without `asyncio.Task._fut_waiter`

Next: find a public way, or a test-owned future, to cancel a task the moment it resumes in `sdk/python/tests/cancellation.py`.

## Goal

The test helper stops reading CPython's private `Task._fut_waiter`, which another Python version may rename.
