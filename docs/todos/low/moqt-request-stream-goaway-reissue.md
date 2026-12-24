# [M] Send a request again after GOAWAY on its request stream

Next: decide whether a `follow_go_away` session re-issues the request, at the `Message::GoAway` arm of `crates/moqt/src/modules/moqt/version/draft18/request_streams/outgoing.rs`.

## Goal

draft-18 §10.4 says the endpoint SHOULD send that request again (on the GOAWAY's URI, else the current session). Today every session ends it, and a `follow_go_away` session keeps a PUBLISH_NAMESPACE recorded until its next connection.

## Plan

Open: whether to re-issue on the current connection only, or also dial a given URI. `moqt` never sends this GOAWAY itself, so only other implementations trigger it.
