# [XS] Show the audio decoder worker's logs during replay

Next: handle `type: 'log'` messages in the `onmessage` of `sdk/js/src/media/player/audioLane.ts:28`, as the live audio path does.

## Goal

A decoder error during replay reaches the SDK's log sink. `AudioLane` handles only `audioData` messages and drops the rest. Found by reading.
