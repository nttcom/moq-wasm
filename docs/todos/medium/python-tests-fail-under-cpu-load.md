# [M] Make the Python SDK tests that fail under CPU load pass

Next: run `test_an_assistant_image_drawn_before_the_next_one_queued_is_shown_until_an_interruption_drops_that_one` (`sdk/python/tests/test_pipecat.py`) under `stress-ng --cpu 16` and find which real-time step it races.

## Goal

At load average 19–25 on 8 vCPUs (`stress-ng` plus two `pytest -n auto` loops, 2026-11-30), these fail on master with no mechanism established yet:
- Every round: that test, `assert {5, 10} == {10}`. Some rounds: `test_a_synchronized_picture_is_timestamped_where_the_speech_before_it_ends[encoder tail-False]`, `test_dropping_an_av1_decoder_mid_group_does_not_deadlock`, `test_speech_dropped_after_its_media_source_failed_is_not_passed_on_as_sent`, and `test_a_participant_switching_its_tracks_again_and_again_keeps_only_the_current_ones_media_through_a_relay`.
- Once each: `test_session.py::test_an_announce_cancelled_as_the_relay_accepted_it_withdraws_the_namespace` (no withdrawn event within 10 s) and `test_media.py::test_a_cancelled_watch_returns_once_its_handlers_finished`.
