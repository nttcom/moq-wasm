# [XS] Show a failed media timeline in the console recording preview

Next: treat `mediaTimelineStatus.state === 'error'` as failed beside `catalogStatus` in `services/console/web/src/recordingPlayback.ts:259` and in the tile state.

## Goal

`sourceSettled` and the tile state only check `catalogStatus`, so a participant whose media timeline failed shows 読み込み中.
