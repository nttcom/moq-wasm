# [S] Give up the GOAWAY move when the application closes the session

Next: reproduce with a new server that is slow to answer, then close while moving; `reconnect` reads the deadline once per attempt (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:646`).

## Goal

`Session::close` returns promptly during a GOAWAY move. Today an attempt already under way runs to its own 10 s timeouts, and `close` waits for the endpoint's connections, the attempt's one included.
Found by reading.
