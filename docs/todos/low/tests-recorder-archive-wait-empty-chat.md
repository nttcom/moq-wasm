# [XS] Wait for the chat record, not the timeline's first object, in the archive E2E

Next: change the `recorded(..., 'chat')` and `'reaction'` waits in `tests/browser-e2e/specs/live-viewer/recorder-archive-e2e.spec.ts:167`.

## Goal

The recording stops only after the sent record is stored. An SDK event timeline opens with an empty `[]` object, which already satisfies the wait for the track's first object.
