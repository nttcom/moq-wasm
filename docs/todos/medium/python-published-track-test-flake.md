# [S] Find why a subscriber's first object can be v1 in the published-track test

Next: rerun `uv run pytest` in `sdk/python` until `tests/test_track_writer.py:27` fails, with relay `DEBUG` logs, to see where the relay's SUBSCRIBE starts.

## Goal

`test_a_published_track_reaches_the_relay_before_anyone_subscribes` passes in every full run.
On 2026-12-02 a full run failed it once (768 passed): the first object was `v1`, not `v2`. Run alone, it passed 3 of 3 times.

## Plan

Open question: does the relay hand a late SUBSCRIBE the object it cached from the PUBLISH (a test assumption to fix), or does the subscription start before `v1` is written (a relay bug)?
