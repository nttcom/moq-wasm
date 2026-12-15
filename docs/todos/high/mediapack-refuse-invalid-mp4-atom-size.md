# [S] Refuse an MP4 atom size below 8 instead of buffering forever

Next: make `peek` (`crates/mediapack/src/mp4/atom.rs`) tell an incomplete header from an invalid size, and fail `Demuxer::push` on the latter.

## Goal

`mp4::Demuxer::push` returns an error for an atom whose size field is below 8. Today `peek` returns `None` for it, as for a short header, so the demuxer buffers all later input and fails only at `finish`.
Found by reading the code, not reproduced.

## Plan

- Open question: whether size 1 (64-bit size) and size 0 (to the end of the file) get support or the same error.
