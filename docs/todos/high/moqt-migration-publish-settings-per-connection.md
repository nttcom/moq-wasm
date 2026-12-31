# [M] Keep a PUBLISH's Forward State and filter per connection during a move

Next: use the PUBLISH_OK of a PUBLISH sent again (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:794` takes only its Request ID).

## Goal

While two connections take a track, each server gets it by its own Forward State, filter and priority. Seen with throwaway tests on draft-14 and draft-18:
- The new server's PUBLISH_OK is ignored. After Forward 0 at the previous server and 1 at the new one, an on-demand track sees no demand, so the new server's viewers get nothing until an update arrives.
- An update from the previous server changes the one outlet of the session (`domains/original_publisher.rs:953`), so its Forward 0 stops the new server's objects too.

## Plan

Open: one outlet per connection, or one outlet with settings per connection. Then update the `not handled` cells in `docs/architecture/moqt/session-migration.md` ("Requests during a move").
