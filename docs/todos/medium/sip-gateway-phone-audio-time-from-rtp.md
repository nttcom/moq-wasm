# [M] Time the phone's audio by its RTP timestamps

Next: in `services/sip-gateway/src/media/rtp_leg.rs:91`, pass `frame.rtp_timestamp` to `on_payload` and write a failing test for a 10 s timestamp gap.

## Goal

After a hold, comfort noise or packet loss, the phone's capture times still match the time that passed.
`PhoneAudioTask` advances the PTS by 20 ms per Opus packet, ignoring gaps in the incoming RTP timestamps. Traced by reading, not reproduced.

## Plan

Settled: do not time by arrival. Packets that arrive late in a burst would push the time forward for good.
Open: the Opus encoder merges packets, so decide how a gap crosses it, such as by a buffer timestamp or by filling a short gap with silence; also handle a restarted RTP stream.
