# [M] Set the DRED encoder's expected loss from the measured packet loss

Next: check whether Chrome's `WebTransport.getStats()` reports `packetsLost`; until it does, leave `packetLossPercent: 20` at `sdk/js/src/media/internal/encoders/dredAudioEncoder.ts:17`. As of 2026-12, Firefox reports it from 158, Safari always reports 0, and Chrome has no such field.

## Goal

A `dred: true` source on a clean path spends its bits on the audio. At 64 kbps mono the fixed 20% gives DRED 14.4 kbps and LBRR 13.0 kbps, 43% of the total, even with no loss.

## Plan

- Lower the value on a clean path rather than raise it: above 25% the split no longer changes, and DRED needs 15% to cover 100 ms at 48 and 64 kbps (25% at 32 kbps). Raise it at once on loss and lower it slowly, since a burst that starts at a low value has no DRED to recover from.
- `packetsLost` covers only the publisher's path to the relay, not each viewer's. Decide whether that is enough, and keep 20% where the browser does not report it.
