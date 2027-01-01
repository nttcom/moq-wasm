# [S] List a source's renditions together so a small tile never starts on the high one

Next: decide how `crates/broadcast/src/rendition_track.rs:96`, which adds a rendition to the catalog at its first key frame, waits for the source's other renditions.

## Goal

The tile's first decoded frame is always 320 px wide. A viewer that reads the catalog before the low rendition is listed subscribes the 640 px one and switches later, which likely explains the widths `[640, 320]` that `meeting_e2e` once saw.
Reproduced by delaying the low rendition's chunks by 500 ms in `sdk/js/src/media/internal/encoders/sourceEncoding.ts`.

## Plan

Open: list a source's video once every rendition is configured (recommended; a rendition whose encoder fails must not hide the others), or leave it and let the E2E test accept the first switch.
