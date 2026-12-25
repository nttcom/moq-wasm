# [M] Make a track follower resubscribe after a publisher hand-over on draft-18

Next: run `an_announcement_while_following_takes_over_only_after_the_followed_publisher_leaves` (`crates/moqt/src/modules/client/track_follower.rs`, ignored) and find why no second SUBSCRIBE is sent.

## Goal

With two announcements of one namespace, ending the track hands the follower over to the second one; today the follower sends no SUBSCRIBE and receives nothing more.
