# [M] Report the end of every request a retired connection held

Next: give `ServedRequest` (`crates/moqt/src/modules/moqt/domains/connection.rs:115`) the kinds received PUBLISH_NAMESPACE and received SUBSCRIBE_NAMESPACE, and report them in `report_ended_requests` (`domains/session/migration_task.rs:541`).

## Goal

After a session followed GOAWAY, the application gets `PublishNamespaceDone` for a namespace the new server never announces, `UnsubscribeNamespace` for a namespace subscription of the previous server, and `PublishDone` for an `AbsoluteRange` whose streams ended before PUBLISH_DONE.
Today none of the three arrives: a namespace watch keeps showing the broadcast, and `Subscription::done` stays pending. Seen with throwaway tests on draft-14 and draft-18.

## Plan

A namespace the new server announced before the previous connection ended must not get a `PublishNamespaceDone`. Then update the `not handled` cells in `docs/architecture/moqt/session-migration.md` ("Requests during a move").
