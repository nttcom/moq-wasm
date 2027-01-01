# [S] Close the sink of a CMAF review a newer one replaced while it opened

Next: after `await MseSink.open` in `sdk/js/src/media/player/cmafReview.ts:33`, close the sink and return if this open's `listener` is aborted.

## Goal

No `MediaSource` element stays taken. A seek whose media arrives while the previous review's `MediaSource` still opens leaves that sink open (unit-test fakes), and there are three elements.
