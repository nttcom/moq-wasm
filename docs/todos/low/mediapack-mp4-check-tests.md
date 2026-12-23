# [S] Test the MP4 checks that no test covers

Next: add one rejecting case per check beside `push_fragment_rejects_a_moof_offset_that_overflows` (`crates/mediapack/src/mp4/progressive.rs:1010`).

## Goal

Removing a check makes a test fail. The `mp4` tests of `mediapack` still pass without any one of these:

- `push_fragment`: gap, overlap, sample past the `mdat`, fragment without samples, payload offset overflow, decode time overflow, and joining of adjacent ranges;
- `Demuxer`: a sample above 65,535 bytes.
