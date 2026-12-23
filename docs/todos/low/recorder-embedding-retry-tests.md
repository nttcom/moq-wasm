# [XS] Test the embedding client's retry after a broken connection

Next: copy `retries_a_dropped_connection` and `retries_a_body_cut_off_mid_answer` (`services/recorder/src/transcribe.rs:1620`) into the tests of `services/recorder/src/search_index.rs`.

## Goal

Turning off the retry after a dropped connection or a cut-off body makes a test fail. Today every recorder test still passes with either one off.
