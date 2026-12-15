# [M] Stop a native call in flight from crashing the Python interpreter at exit

Next: check whether `pyo3-async-runtimes` can stop its tokio runtime before finalization, or whether the SDK needs an `atexit` hook that waits for its calls.

## Goal

A Python process that exits while a `_native` call is ending exits with its own status, without a panic or a segmentation fault.

## Plan

`future_into_py` reports a finished or cancelled call from a tokio blocking thread through `Python::attach`.
When the interpreter finalizes first, `PyGILState_Ensure` runs on a torn-down interpreter: the thread panics with "The Python interpreter is not initialized" or the process dies with SIGSEGV in `new_threadstate`.
To reproduce, cancel 200 `_native.connect("https://127.0.0.1:9/")` calls with `asyncio.wait_for(..., 1)` and let the script end.

Once fixed, drop `os._exit(0)` from `test_stopping_a_full_log_sink_returns_at_once_and_ends_the_drain` in `sdk/python/tests/test_log.py`.
