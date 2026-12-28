# [S] Move the pipecat output transport to `write_frame`

Next: override `write_frame` in `sdk/python/python/moq_wasm/pipecat/_transport.py` once the supported floor is pipecat-ai 1.19.

## Goal

No pipecat 1.19 `DeprecationWarning` for `write_audio_frame`, `write_video_frame`, `write_transport_frame` or `send_message`; pipecat removes them in 2.0.
A `HeartbeatFrame` reaching an output whose room never opened is passed on once: 1.19 pushes it in `process_frame`, and the `_handle_frame` override pushes it again.
At that floor, the message check in `_MediaSender._handle_frame` and the `pyright: ignore` on `_write_frame` go too.
