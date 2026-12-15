# [L] Align RTP audio and video by RTCP sender reports

Next: write a failing test where audio starts 2 s after video; `StreamClock::elapsed_ticks` (`crates/mediapack/src/rtp/demuxer.rs:358`) starts each stream at 0 on its own first packet.

## Goal

Audio and video of one RTP sender keep the offset they were captured with.
A scratch test with audio starting 2 s after video produced a first PTS of 0 for both streams.

## Plan

Settled: do not align by arrival time. That breaks senders whose video encoder lags their audio.
Open: `ingest-gateway` reads no RTCP, so it needs the RTCP port (RFC 3550 §6.4.1), and a rule for streams already published when the first report arrives.
