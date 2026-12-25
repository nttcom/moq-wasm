# [S] Wait at shutdown for a launch whose caller has gone

Next: in `launch` (`services/bot-dispatcher/src/server.rs`), keep the spawned start in a `TaskTracker` or an `RwLock` guard that `main` waits for after `HttpServer::drain`.

## Goal

A start runs on a task of its own, so that a caller that disconnects cannot stop it halfway. `HttpServer::drain` waits only for open connections, so on `SIGTERM` such a start can still be cut between recording the bot and launching it, and the record blocks the room until it expires after 5 minutes.

## Plan

`BotRecordings::drain` in `services/recorder/src/bot_recordings.rs` does the same for finishes. Bound the wait: Cloud Run kills the process 10 s after `SIGTERM`, and the drain may already take 8 s.
