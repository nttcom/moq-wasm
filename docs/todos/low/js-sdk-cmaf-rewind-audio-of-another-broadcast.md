# [S] Play the CMAF audio of another broadcast during a rewind

Next: record the capture time of CMAF audio in `handleCmafObject` (`sdk/js/src/media/player/livePlayer.ts:1550`).

## Goal

A CMAF rewind whose audio another namespace publishes has sound. Its audio group starts are unknown, so the player asks for the video's group IDs, which that broadcast does not have. Found by reading; not reproduced.
