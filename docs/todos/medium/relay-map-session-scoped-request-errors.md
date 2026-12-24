# [S] Do not forward an upstream error that describes only the upstream session

Next: decide what a downstream gets for `GOING_AWAY` and `EXPIRED_AUTH_TOKEN`, then map them before `services/relay/src/modules/control_plane/sequences/subscribe.rs:662`.

## Goal

A downstream session is not told it is going away or that its token expired when the upstream's is. The relay copies the code of an upstream REQUEST_ERROR or request stream reset to SUBSCRIBE (and FETCH) refusals (draft-18 §10.6).

## Plan

Open: which code and Retry Interval replace them.
