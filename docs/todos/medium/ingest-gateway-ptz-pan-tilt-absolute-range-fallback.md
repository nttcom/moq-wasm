# [S] Do not use the absolute pan/tilt range for relative and continuous moves

Next: check in the ONVIF PTZ specification what a camera without a relative or continuous pan/tilt space accepts, then change the `fallback` of `Axes::clamp` (`services/ingest-gateway/src/pull/onvif/ptz_config.rs`).

## Goal

A move is not clamped by, or labelled with, a position space. Today a camera that reports only the absolute space gets a continuous move of velocity 10 in `space:abs-pt` (`relative_and_continuous_moves_fall_back_to_the_absolute_spaces` in `ptz_worker.rs` pins it).
