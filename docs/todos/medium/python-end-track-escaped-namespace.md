# [XS] Look up the track `end_track` ends by the escaped namespace

Next: replace `namespace.join("/")` with `moqt::namespace::join_namespace` in `end_track` (`sdk/python/src/session.rs:314`).

## Goal

`end_track` ends a track whose namespace field holds `%`.
`publish_track` registers the track through `client::Session` under the escaped key (`live/100%25`, `crates/moqt/src/modules/client/session.rs:595`), but `end_track` looks it up by `live/100%`, finds nothing and leaves the track open.
