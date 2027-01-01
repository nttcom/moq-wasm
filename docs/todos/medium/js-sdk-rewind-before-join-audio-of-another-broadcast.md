# [M] Play another broadcast's audio in a rewind to before the join

Next: decide where the start of an audio group the player never received comes from, such as the other broadcast's media timeline (`sdk/js/src/media/player/reviewSession.ts`, `awaitAudioRange`).

## Goal

A rewind to before the viewer joined, and a recording, have sound when the catalog lists the video and the audio in different namespaces that number their groups apart. Today the player knows the start of only the audio groups it received since joining, so the rewind finds no audio group and is silent, and a recording asks for the video's group IDs. Found by reading; not reproduced.
