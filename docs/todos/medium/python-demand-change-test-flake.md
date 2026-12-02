# [S] Replace the sleeps in the unread demand-change test with waits on state

Next: in `sdk/python/tests/test_media_source.py:904`, wait for each SUBSCRIBE and UNSUBSCRIBE to reach the publisher instead of `asyncio.sleep(0.2)`.

## Goal

`test_demand_changes_a_producer_has_not_read_are_kept_as_each_tracks_latest` passes in every full `uv run pytest` run.
It failed once in CI on 2026-12-02 and passed on rerun; under load, 0.2 s can be too short for the last SUBSCRIBE to reach the publisher.
