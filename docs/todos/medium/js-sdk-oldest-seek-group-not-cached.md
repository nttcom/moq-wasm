# [S] Keep the oldest group of the seek window fetchable

Next: reproduce by pressing Home on the console preview just after a browser publisher starts (`tests/browser-e2e/specs/console/console-e2e.spec.ts:250`).

## Goal

Every group a live media timeline lists can be fetched. The console E2E relay warns `Upstream FETCH failed ... InvalidRange: no cached objects in range` for the oldest group (suspected: listed in the timeline but not in the publisher's cache; unconfirmed).
