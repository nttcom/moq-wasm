# [S] Decode held video frames one after another

Next: make `decodeBufferedEntry` in `sdk/js/src/media/internal/decoders/videoDecoder.ts:138` use the queue of `enqueueDirectDecode`.

## Goal

Delta frames released while the key frame before them waits for `isConfigSupported` are decoded, not dropped. In a test that kept that call pending while objects 0 to 3 were released, only objects 0 and 4 of 0 to 4 were decoded.

## Plan

The `config` message drains held frames and then resets `newestKeyframeGroupId` and `outputPendingIds`. Queued frames would be decoded after that reset, and a drained key frame could then mark the groups of a newly selected track as superseded. Put the reset in the same queue.
