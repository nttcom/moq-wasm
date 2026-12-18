# [S] Finish the SRT handshake before opening the relay session for streams without a stream key

Next: in `services/ingest-gateway/src/listen/srt.rs:95`, accept first and open the publisher through `receive_until_ready`, as the stream key branch does.

## Goal

A caller whose handshake fails opens no relay session. Today an encrypting caller on a stream without a stream key is rejected `UNSECURE` after the relay session opened: GStreamer `srtsink` retries about 50 times a second, and 8 s of it opened and closed 380 relay sessions (srt-tokio 0.5.1, measured locally).
