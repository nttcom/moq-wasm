# [S] Send a NEW_GROUP_REQUEST a SUBSCRIBE carried only once

Next: let `NewGroupRequestGate` (`services/relay/src/modules/domain/new_group_request_gate.rs`) remember which publishers the recorded request went to.

## Goal

A REQUEST_UPDATE asked for a new group in group 7, and the track is in group 8 when another publisher is sent a SUBSCRIBE with a NEW_GROUP_REQUEST. That publisher gets the request once.
Today `record_subscribe_ok` keeps the older record, so the same request follows in a REQUEST_UPDATE and the publisher starts one group too many.

## Plan

Replacing the record alone is wrong: when that publisher leaves, the next viewer's request to the remaining publisher is held back. Drop the record once none of the publishers it went to is left.

## What was tried

Recording the publishers each request went to, and letting a SUBSCRIBE_OK in a newer group replace the record, was dropped.
A late SUBSCRIBE_OK then records its original request against the newer group, so the next viewer's request, even 0, is held back until another group starts. Today it is forwarded.
