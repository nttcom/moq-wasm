# [XS] Wake the Python log sink on stop instead of polling every 500 ms

Next: send a stop sentinel through the log channel in `sdk/python/src/log_sink.rs` (`wait_log_records`) when `_log.py` stops the sink.

## Goal

The log thread blocks on the channel until a record or the stop arrives; today it wakes every 500 ms (`recv_timeout`) to check the stop flag.
Mind the `atexit` order `_log.py` depends on.
