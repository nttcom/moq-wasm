# [S] Match a media timeline's `depends` by namespace as well as name

Next: compare the namespace in `stampedByMediaTimeline` (`sdk/js/src/media/player/seekTimeline.ts:84`).

## Goal

The media timeline of one broadcast does not place the groups of another. Today a video of another namespace that has the same name as a track in `depends` takes the timeline's group IDs. Found by reading; not reproduced.
