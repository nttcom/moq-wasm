# [XS] Cover the access-unit split threshold in `ElementaryStreamDemuxer`

Next: add a case where one NAL unit is pending when the next access unit starts, in `crates/mediapack/src/elementary_stream.rs` tests.

## Goal

Changing `next.len() >= 2` to `>= 1` fails a test; on 2026-12-02 that mutation survived every test.
