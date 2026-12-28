# [S] Report the end of a PUBLISH or FETCH accepted while its connection retires

Next: refuse to serve on a connection whose requests were already reported, at `crates/moqt/src/modules/moqt/domains/connection.rs` `serve`, and report the end there instead.

## Goal

A session following GOAWAY raises one `PublishDone` or `FetchCancel` for each request it accepted. `ok` records the request only after its answer is sent, so when the connection retires in between (`migration_task.rs` `report_ended_requests`), the record comes too late and its end is never reported.
Found by reading.
