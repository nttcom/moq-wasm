# [S] Play the audio of a rewind whose video and audio come from two broadcasts

Next: decide what `AudioGroups.sharesVideoIds` returns when no group ID is known in both tracks (`sdk/js/src/media/player/audioGroups.ts:66`).

## Goal

A rewind plays sound when the catalog lists the video and the audio in different namespaces. Today the two have no group ID in common, `sharesVideoIds` returns true, and the audio is fetched with the video's group IDs, so the video rewinds in silence (seen in Chromium against a relay, with and without a media timeline).
The `live-translate` viewer is not affected: it adds translations with `addAudioTrack`.
