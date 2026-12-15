# [S] Report a DoesNotExist status as an unencodable object on draft-18

Next: in `crates/moqt/src/modules/moqt/version/draft18/objects.rs:75`, `status_code` fails with a plain error; return an `UnencodableObject` variant instead.

## Goal

A draft-14 object with the status DoesNotExist is skipped alone for a draft-18 subscriber.
Today the relay cannot tell the error from a failed send, so the send task of that datagram run or Subgroup stream (`services/relay/src/modules/data_plane/egress/group_sender.rs`) ends and its later objects are not sent.
A test with the 0/2 DoesNotExist and then 0/1 sent nothing on 2026-12-15.

## Plan

`Unencodable::refuse` decides per variant; this one refuses the object only. It adds a variant to a public `moqt` enum.
