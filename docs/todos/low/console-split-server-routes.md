# [M] Split the console's routes out of server.rs

Next: move the recording handlers of `services/console/src/server.rs:549` to `recording_routes.rs`, as `project_routes` already is.

## Goal

`server.rs` holds the server, the headers and the route table only. Today about 930 lines outside its tests hold some 20 handlers that repeat authenticate, issue a token, call the service, map the error.

## Plan

Authenticate once before the `/api/` routes and pass the `Caller` to the handlers; keep `static_file` and the same-origin check outside. Then move the app and recording handlers to a file each.
