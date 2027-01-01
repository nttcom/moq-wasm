# [S] Do not repeat a publisher's false FIRST_OBJECT past a gap

Next: in `GroupSender::send_stream` (`services/relay/src/modules/data_plane/egress/group_sender.rs:1102`), trust `starts_subgroup` only at or below the lowest Object ID already given in the subgroup.

## Goal

A stream the relay opens past a gap does not set FIRST_OBJECT (draft-18 §11.4.2) when the subscriber already has an earlier object of the subgroup.
Today `first_object` follows the publisher's stream header, and an object past an unexplained gap goes out on a new stream, so a false claim reaches the subscriber. Found by reading.
