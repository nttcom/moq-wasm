# [S] Leave zoom out of a PTZ move the camera has no zoom space for

Next: make `Axes::clamp` in `services/ingest-gateway/src/pull/onvif/ptz_config.rs:42` say that an axis has no range, and check in the ONVIF PTZ specification that a move may omit `Zoom`.

## Goal

A relative or continuous move clamps zoom to the absolute range when the camera reports none for that move type: with 1..9, a pan-only move also zooms in. With no zoom space at all the range is 0..1, so zooming out does nothing.

## Plan

Four tests in `ptz_worker.rs` pin today's zoom values and change with the fix: `request_bodies_are_exact`, `a_camera_without_option_spaces_uses_the_configuration_limits`, `relative_and_continuous_moves_fall_back_to_the_absolute_spaces` and `a_camera_without_zoom_spaces_zooms_from_zero_to_one`.
