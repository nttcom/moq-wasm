# [XS] Stop logging a PUBLISH the client withdrew as a fatal error

Next: in `services/relay/src/modules/control_plane/sequences/publish.rs:96`, log the failed PUBLISH_OK at `DEBUG` with `?error` and the track fields, and drop "close session" (nothing closes it); same at `:72` and `:158`.

## Goal

A client that withdraws an unanswered PUBLISH leaves no relay `ERROR` line. CI run 47073138590 logged `failed to send PUBLISH_OK. close session.` for one, and the session stayed open on the relay's side.

## Plan

Open question: does the upstream subscription `register_upstream_subscription` made for the PUBLISH end when its `PublishDone` event arrives before the registration?
