# [S] Bound the samples `Mp4Index::parse` indexes by the file size

Next: give `Mp4Index::parse` (`crates/mediapack/src/mp4/index.rs:50`) the file size and reject a sample whose `offset + size` passes it; `new Mp4Index` (`sdk/js/src/mp4.rs:48`) takes the same argument.

## Goal

A `moov` whose uniform `stsz` and `stts` agree on billions of samples is an error, not a multi-gigabyte `vec![uniform_size; sample_count]` (`index.rs:301`).
A `moov` alone cannot show that the file is too small for its sample count, so today nothing bounds it.

## Plan

Breaking for the JS SDK (`new Mp4Index(moov, fileSize)`); its only caller, `examples/browser/examples/live-viewer/mp4Publisher.ts:242`, has the `File` at hand.
