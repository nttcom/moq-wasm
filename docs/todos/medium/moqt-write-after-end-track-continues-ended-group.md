# [M] Close the open group of an OriginalPublisher track at `end_track`

Next: in `crates/moqt/src/modules/moqt/domains/original_publisher.rs`, have `end_track` end the group as `end_group` does, and update `following::tests::an_event_timeline_skips_objects_read_before_subscribing_again` in `crates/broadcast`, which writes `Within` after it.

## Goal

`end_track` sends End of Group on every open group stream, but leaves the numbering's group open: a `Within` write after it takes the Object ID of that End of Group, and a later FETCH serves an object past an end subscribers were told. The cache also holds no End of Group for that group.

## Open questions

- `Within` writes after `end_track` would be dropped (`WriteOutcome::NotSent`), which an SDK application that writes on after it would see.
