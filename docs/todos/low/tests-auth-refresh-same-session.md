# [S] Make the auth E2E fail when the relay ignores a token refresh

Next: after the wait at `tests/auth-e2e/src/main.rs:348`, check that the client is still on its first connection.

## Goal

`tests/auth-e2e/run.sh` fails with a relay that answers the refresh with OK but keeps the short token's expiry. Today it passes: the relay closes the session when the short token expires, and the client reconnects with the new token before the check publishes.
