# [XS] Keep the RTMP stream key out of DEBUG logs

Next: log only the command name in the `other` arm of `handle_event` (`services/ingest-gateway/src/listen/rtmp/session.rs`, `"unhandled RTMP event"`).

## Goal

No log line holds a stream key, which may be a relay token; `docs/architecture/ingest-gateway/architecture.md` says it is never logged.
`rml_rtmp` 0.8.0 raises commands it does not handle (`releaseStream`, `FCPublish`) as `UnhandleableAmf0Command`, whose `additional_values` hold the key, and the arm logs `?other`.
Found by reading the code, not reproduced.
