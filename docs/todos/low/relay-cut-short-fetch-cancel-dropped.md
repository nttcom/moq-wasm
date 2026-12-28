# [S] Cancel a cut-short upstream FETCH even when the FETCH that asked for it ends

Next: run `FetchIngest::cancel_upstream_fetch` of `Fetch::cancel` (`services/relay/src/modules/control_plane/sequences/fetch.rs`) in its own task.

## Goal

A publisher whose `FETCH_OK` ends before an object the relay knows of always gets the cancel of that FETCH.
Today the cancel is awaited inside the future that a viewer's FETCH_CANCEL or the end of the fill budget drops. If that happens while the cancel waits for the session repository lock or the control write, the publisher is never told: its response stream stays unread and the relay keeps the receiver entry until the session ends. The window is microseconds long.
