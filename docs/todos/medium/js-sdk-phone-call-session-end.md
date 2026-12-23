# [S] End a phone call when its session closes before the first state

Next: in `CallStates.run` (`sdk/js/src/media/callStates.ts:26`), stop the loop and report `ended` once the session has closed.

## Goal

A page whose session closes before the gateway sent a call state gets `ended`, and the microphone stops. Today `subscribeCurrentGroup` fails at once on the closed session, so the loop retries and logs a WARN every 500 ms until the page closes the call, and the listener is never told. Found by reading; not reproduced.
A call that already had a state ends correctly.
