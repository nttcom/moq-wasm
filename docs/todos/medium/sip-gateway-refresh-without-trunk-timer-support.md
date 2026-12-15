# [S] Refresh the session when the trunk does not support timers

Next: read `Supported` in `SessionTimer::for_invite` (`services/sip-gateway/src/sip_trunk/session_timer.rs`) and make the gateway the refresher without `timer`.

## Goal

An INVITE with `Session-Expires` but no `Supported: timer` is answered with `refresher=uas` (RFC 4028 §9, Table 2, first row).
Today a missing `refresher` always leaves the refresh to the trunk, which then never sends one, so the gateway ends the call near the expiry.
Found by reading the code, not reproduced.
