# [S] Read the browser WebTransport stats from `WebTransport.getStats()`

Next: once Chrome ships `WebTransport.getStats()` without a flag, call it in `BrowserConnection::stats` (`crates/moqt/src/modules/transport/browser/browser_connection.rs`).

## Goal

`MoqSession.transportStats()` over WebTransport reports the browser's own figures, with RTT, loss and packet counts, instead of the bytes `BrowserStats` counts.

## Plan

Blocked: on 2026-11-30, Google Chrome 158 and Playwright's Chromium 156 had no `getStats` on `WebTransport.prototype`; only `--enable-experimental-web-platform-features` exposes it.
Keep `stats()` synchronous: return the last cached `getStats()` result and start a refresh on each call.
Then delete `browser_stats.rs` and update the README's `transportStats()` notes and the CHANGELOG.
