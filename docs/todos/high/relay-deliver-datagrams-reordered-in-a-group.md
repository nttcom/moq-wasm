# [M] Deliver a datagram that arrives after a later one of its group

Next: wait for #2508 to merge, since it rewrites `group_sender.rs`, then write the failing test: datagrams 1/0, 1/2, 1/1 (group/object).

## Goal

The relay forwards every datagram it receives, in any order within a group, and also after a newer group began.
A scratch test on 2026-12-15 sent the sequence above and got only 1/0 and 1/2. 0/1 after 1/0 is lost too.

## Plan

`send_datagram_task` (`services/relay/src/modules/data_plane/egress/group_sender.rs:1005`) reads the cache with a cursor that only moves up, as a Subgroup stream needs; datagrams have no order to keep.
Open: how egress learns of each arriving datagram without sending one twice, such as by arrival order in the cache or by a set of the Object IDs sent.
Settled: ingress does not always hold the two newest groups open. That delays an End Group subscription's PUBLISH_DONE by a group and resets some FETCHes across the two groups.
