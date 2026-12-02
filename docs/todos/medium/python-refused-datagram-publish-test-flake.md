# [S] Find why the refused datagram publish test fails in full runs

Next: rerun `uv run pytest` in `sdk/python` until `test_a_datagram_track_whose_publish_was_refused_keeps_its_datagrams` (`tests/test_track_writer.py:148`) fails, keeping its assertion output and the relay's `DEBUG` logs.

## Goal

The test passes in every full run.
On 2026-12-02 it failed in 2 of 3 full runs (768 passed) on branches that do not touch the code it tests; run alone or with its file (13 tests), it passed every time.
