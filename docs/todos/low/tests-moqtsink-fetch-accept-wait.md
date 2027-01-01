# [XS] Limit the wait for the catalog FETCH stream in the moqtsink E2E

Next: put `RECEIVE_TIMEOUT` around `accept_fetch_receiver` in `tests/moqtsink-e2e/src/main.rs:137`.

## Goal

A relay that answers the catalog FETCH with OK but resets its stream before the client accepts it makes the suite fail. The accept has no limit there, so the suite hangs.
