# [XS] Skip `record_object_sent` when a datagram-on-stream object is refused

Next: in `send_datagrams_on_streams` (`services/relay/src/modules/data_plane/egress/group_sender.rs:1098-1102`), `continue` after `refuse_and_reset` when `refusal != Refusal::Stream`, and add a unit test beside the existing `group_sender` tests.

## Goal

Delivery stats count only objects that were actually sent. Today, when `sent.await` fails with an `UnencodableObject` whose refusal is `Refusal::Object` or `Refusal::Nothing`, the error arm neither returns nor continues, so control falls through to `delivery_stats.record_object_sent` at line 1102 (unlike `send_datagram_object` at line 1135).
