# Service ideas

## A type that owns the recordings of a room

- **Now**: `follow_members` (`services/recorder/src/room_recording.rs`) holds the member tasks in a `JoinSet`. It breaks out of its loop on an error and waits for the members afterwards, and a comment forbids `?` in the loop, because an early return would drop the set and abort every recording.
- **Cost**: #3411 fixed such a return. Only the comment stops the next one. The code that takes in a finished member is there twice, in the loop and after it.
- **Cleaner**: a `MemberRecordings` type owns the tasks, the stop signal and the results. The caller runs the loop as a function that may return early, then always calls `finish()`.
- **Size and risk**: S to M. Behaviour stays the same, and the existing tests cover the early ends.

## Refuse a path segment that a URL drops

- **Now**: `RecorderClient::url` (`services/console/src/recordings.rs`) extends the path with segments, and the `url` crate drops `.` and `..`. Only the caller that passes a frame name checks for them.
- **Cost**: a recording ID of `..` asks the recorder for another path instead of failing. The token is still limited to the app. `services/temporary-apps/src/bot_proxy.rs` has its own check for the same thing.
- **Cleaner**: `url` returns an error for an empty, `.` or `..` segment, in one shared helper.
- **Size and risk**: XS to S. Decide it together with `docs/todos/medium/recorder-app-id-path-segments.md`.

## One way for an archive part to fail

- **Now**: `record_part` (`services/recorder/src/archive.rs`) returns `Result<(Option<Path>, PartEnd)>`, and `PartEnd` has a `Failed` variant. So a failure is either the `Err` or a value inside `Ok`. Its `select!` loop also handles the catalog, the choice of tracks, both media tracks and the event timelines.
- **Cost**: a caller must handle both kinds, and the loop is hard to test in parts.
- **Cleaner**: return the finished manifest and a `Result<PartEnd>` side by side in one struct, and move the handling of a catalog event into a function of its own.
- **Size and risk**: S for the return type, M for the loop.

## Stop the video in one function

- **Now**: in `services/recorder/src/recorder.rs`, `record_live` (on a refused catalog) and `follow_catalog` (on a catalog without the track) both unsubscribe the video and then call `recording.end_video()`.
- **Cost**: a place that forgets the second call leaves the file waiting for video.
- **Cleaner**: a `stop_video` method that does both, and one for audio.
- **Size and risk**: XS.

## One function that ends a bot

- **Now**: `Bots` (`services/bot-dispatcher/src/bots.rs`) writes an ended record and removes the bot from the active index in three places: `stop` for a bot that has not reported, `start` when the launch fails, and `heartbeat`. Of the two that end a bot before it reports, only `stop` first settles the start as cancelled.
- **Cost**: the launch failure frees the room while the bot may still join (`docs/todos/medium/bot-dispatcher-launch-error-after-job-started.md`).
- **Cleaner**: one `end_unreported` settles the start and then writes the record, for both. One `write_ended` does the two store calls for all three.
- **Size and risk**: S. The open question in that TODO, a launch that fails after the bot was admitted, comes first.

## End the event streams when live-translate drains

- **Now**: `/events` (`examples/rust/live-translate/src/session_server.rs`) is a stream of heartbeats without an end. `SessionServer::drain` waits for open requests, so it waits its full 8 s whenever a page is open.
- **Cost**: a shutdown takes 8 s of the 10 s that Cloud Run gives, and telemetry has to flush in the rest.
- **Cleaner**: the drain signal also ends the heartbeat streams, so the drain waits only for real requests.
- **Size and risk**: XS to S. A page whose stream ends may connect again at once, which the closed listener refuses.

## One opening for the console's recording routes

- **Now**: every handler in `services/console/src/server/recording_routes.rs` starts by looking up the recorder and getting a read token, and most end with the same warning and `recorder_unavailable`. Requests are already authenticated once in `handle` (#3413), but `handle` (`services/console/src/server.rs`) still nests the origin check, the static files, the authentication and the replay route in one expression.
- **Cost**: a new route copies about ten lines, and the replay route is a special case in `handle`.
- **Cleaner**: a helper returns the recorder and the token, and another turns a failed call into the logged refusal. `handle` calls one function that returns `Result<ApiResponse, Refusal>` and uses early returns.
- **Size and risk**: S.
