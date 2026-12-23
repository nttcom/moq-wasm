# [S] Limit the wait for a FETCH stream in the E2E clients

Next: put a time limit around `accept_fetch_receiver` in `tests/object-dedup-e2e/src/main.rs:160`, `tests/cache-eviction-e2e/src/main.rs:126` and `tests/cross-version-e2e/src/main.rs:215`.

## Goal

A relay that resets a FETCH stream before the client accepts it makes the suite fail within seconds. Today these three suites can hang: with such a relay, repeated runs either failed quickly or never ended.
