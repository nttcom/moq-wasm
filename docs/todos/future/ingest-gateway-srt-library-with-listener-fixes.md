# [S] Raise the SRT library once its listener forgets unfinished and closed connections

Next: check https://github.com/rosalyntg/srt-rs/pull/224 for a release, then raise `srt-protocol` and `srt-tokio` at `services/ingest-gateway/Cargo.toml:29`.

## Goal

The SRT listener no longer grows with every address that sends it a packet, and with every connection it has served.
With 0.5.1 both stay in memory until the process ends, and `ConnectionRequest::accept` never returns for a caller without an HSREQ extension. `--max-connections` does not count these.

## Plan

The fix changes no public API, so the version numbers and `Cargo.lock` should be the whole change.
