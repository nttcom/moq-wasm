# [S] Upload a fragmented MP4 with an extreme decode time unchanged

Next: replay the failing input of `mutated_recordings_are_converted_exactly_or_uploaded_unchanged` (`services/recorder/src/upload_task.rs:1117`): `[RemoveFragment(Index(0)), Eight(Index(984598584781985487), 9223372036854775807)]`.

## Goal

The property holds for every mutation: a converted upload demuxes to the same events as its source. That input is converted but its events differ, so CI can fail at random: a default run failed once, and `PROPTEST_CASES=1500` failed at case 803.

## Plan

Check first which value the `i64::MAX` write lands on and where the converted timestamps diverge; the two event lists were only compared, not traced.
