# [M] Read AAC initialization data carried as track or object properties

Next: check whether a publisher that sends AAC init data as `track-property` or `object-property` must be supported (deferred until then). Then decide how `selection::AudioTrack` (`crates/broadcast/src/selection.rs:99`) says that the AAC configuration arrives with the track, and follow it in `audio_config` (`selection.rs:355`).

## Goal

An AAC track whose `initDataList` entry is `track-property` or `object-property` (draft-ietf-moq-msf-02 §5.1.7, §12.2, AUDIO_CONFIG 0x0F) is played and recorded. Today it is not selected.

## Plan

Needs a public API change: `AudioTrack::config` is a plain `AudioConfig`, used by `recorder`. Also decide whether to support `track-property`, `object-property`, or both.
