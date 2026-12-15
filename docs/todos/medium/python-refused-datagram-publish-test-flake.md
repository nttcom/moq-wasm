# [S] Find why the refused datagram publish test fails in full runs

Next: catch `test_a_datagram_track_whose_publish_was_refused_keeps_its_datagrams` failing with relay `DEBUG` logs; no ordering in its Python path explains it on master.

## Goal

The test passes in every full run.
On 2026-12-02 it failed in 2 of 3 branch full runs (768 passed); run alone or with its file (13 tests), it passed every time.

## Plan

- Ruled out on base 48acf90c9: 34 full-suite passes, 177 passes of `test_track_writer.py` (100 under `stress-ng --cpu 8`), and 3000 single-scenario loops, all passed.
- `Session._publish_track` records the datagram `_Registration` on every `_native.RequestError` before re-raising, and the auth refusal of the mismatched `temp-*` namespace is deterministic: the `pytest.raises` checks have no ordering window.
- A failure must come from `publish_track` raising another error (session, relay or timeout) or the relay accepting the PUBLISH; kept open because no merged change demonstrably removed such a cause.
