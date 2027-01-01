# [S] Authenticate once for the console's API routes

Next: call `Call::authenticate` once before the `/api/` match in `route` (`services/console/src/server.rs`) and pass the `Caller` to the handlers.

## Goal

No handler under `services/console/src/server/` authenticates on its own, so a new route cannot miss it. `static_file` and the same-origin check stay outside.

## Plan

An unknown `/api/` path asked without credentials would then answer `401` instead of `404`; the replay route (`recording_publish`) is dispatched outside `route` and needs the same.
