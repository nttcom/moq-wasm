# [XS] Check a recording frame name with one rule in console and recorder

Next: decide which rule wins, then drop or share `valid_frame_name` at `services/console/src/server.rs:729` and `services/recorder/src/store.rs:430`.

## Goal

A frame name that console accepts is one recorder accepts too, and the rule lives in one place.
Today console allows only `[A-Za-z0-9._-]` with no length limit, and recorder caps names at 200 bytes and otherwise accepts any character except `/`.
So console passes a 201-byte name that recorder refuses, and a change to one rule leaves the other stale.

## Plan

Option: console drops its check and returns the recorder's refusal. Console then answers a bad name with the recorder's error, not its own 400.
