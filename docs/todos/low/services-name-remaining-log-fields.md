# [M] Name the remaining INFO+ log fields in the AGENTS.md vocabulary

Next: decide the listener address field for `%addr` (`services/ingest-gateway/src/listen/rtmp/connection.rs:25`, `srt.rs:27`) and `listen` (`services/recorder/src/serve.rs:19`); `remote_address` is the peer, not the bound address.

## Goal

Every field on an `INFO`, `WARN`, or `ERROR` line in `services/` is in the AGENTS.md §7 table, so OTLP searches use one name per concept.

## Plan

Still outside the table: `port`/`inner_port`, `apps`, `table`/`elapsed_ms`, `packets`/`discontinuities`/`rx_*`, `width`/`height`, `rendition(s)`, `codec`/`video_codec`, `app`/`mode`, `close`, `reason`/`code`/`error_code`/`reason_phrase`, and relay's `relay_id`, `route_key`, `subscription_request_id`, `upstream_request_id`, drain counters.
Each needs a name choice (generic `port`, or `listen_port`) or folding into an existing field (`close` into `error`, rejection `reason` into `outcome`).
