# [XS] Keep `RtpClock` from underflowing on repeated backward restarts

Next: at `services/sip-gateway/src/media/rtp_clock.rs:48`, keep the restarted `highest` at least one 32-bit cycle above zero.

## Goal

A phone whose RTP timestamp steps back by almost 2^31 on every packet does not panic a debug build or wrap the media time in release.
`extend_wrapping` (`crates/mediapack/src/rtp/packet.rs:95`) computes `highest - (cycle - forward)`, which goes below zero at the fourth such packet because each restart lowers `highest`.

## Plan

`mediapack` itself never lowers `highest`, so fix the restart in `RtpClock` and extend its property test with such steps.
