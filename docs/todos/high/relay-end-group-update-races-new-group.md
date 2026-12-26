# [M] Apply an End Group update before ending the subscription for a newer group

Next: reproduce with a forced order: a group at the old End Group opens while a widening REQUEST_UPDATE is being applied (`services/relay/src/modules/data_plane/egress/scheduler.rs:247`).

## Goal

A widened subscription gets every object of the new range. An update racing with a new group loses objects in range: 64 of 200 runs on master during review, found with a Quint model (not re-run here).
The place in the scheduler is read, not traced.
