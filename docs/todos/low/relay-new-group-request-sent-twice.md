# [S] Send a NEW_GROUP_REQUEST a SUBSCRIBE carried only once

Next: let `NewGroupRequestGate` (`services/relay/src/modules/domain/new_group_request_gate.rs`) remember which publishers the recorded request went to.

## Goal

A REQUEST_UPDATE asked for a new group in group 7, and the track is in group 8 when another publisher is sent a SUBSCRIBE with a NEW_GROUP_REQUEST. That publisher gets the request once.
Today `record_subscribe_ok` keeps the older record, so the same request follows in a REQUEST_UPDATE and the publisher starts one group too many.

## Plan

Replacing the record alone is wrong: when that publisher leaves, the next viewer's request to the remaining publisher is held back. Drop the record once none of the publishers it went to is left.
