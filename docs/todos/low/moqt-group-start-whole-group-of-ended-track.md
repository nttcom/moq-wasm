# [S] Give a group-start reader the whole last group of a track that ends while it waits

Next: take up `moqt-fetch-stream-never-arrives` first, then fetch the group when the track ends (`crates/moqt/src/modules/moqt/domains/track_reader.rs:203`).

## Goal

A track that ends within the 1 s wait for a new group yields that group from its start, not only what arrived live. The draft-18 relay refuses a Joining FETCH after PUBLISH_DONE and serves the same range as a Standalone FETCH.
