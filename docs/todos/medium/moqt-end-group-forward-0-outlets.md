# [M] Send End of Group to Forward State 0 outlets

Next: in `crates/moqt/src/modules/moqt/domains/original_publisher.rs:742`, stop filtering non-forwarding outlets out of `OriginalPublisher::end_group`, or remember the group end and send it when the outlet forwards again.

## Goal

A review with the browser LivePlayer default `keepLiveWhileReviewing: false` sees the latest audio group end and returns to live without waiting for the next speech. Today the live subscription is in Forward State 0 during review, so `end_group` skips it and the player learns of the End of Group only when live resumes.
