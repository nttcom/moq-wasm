# [S] Keep the DRED E2E running when the lossy proxy drops too many packets in a row

Next: bound the number of packets lost in a row in `startLossyUdpProxy` (`tests/browser-e2e/lossy-udp-proxy.mjs:10`), or seed its random numbers.

## Goal

`run-media-dred-e2e.mjs` passes on every run. On 2026-12-25 the `media_e2e` job failed once: the relay got nothing from the publisher for 7.7 s, Chromium closed the connection ("Connection lost"), and the subscriber page showed the ended catalog. The proxy had dropped 15 of 88 packets.

## Plan

Losing the retransmissions in a row is the likely cause, not a proven one: log the drops of a failing run first.
