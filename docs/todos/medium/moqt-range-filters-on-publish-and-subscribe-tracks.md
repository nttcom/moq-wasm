# [M] Send Range Filters in PUBLISH and SUBSCRIBE_TRACKS

Next: add the filters to `PublishOption` (`crates/moqt/src/modules/moqt/control_plane/options.rs`) and to `encode_subscribe_tracks` (`crates/moqt/src/modules/moqt/version/draft18/messages.rs`).

## Goal

A PUBLISH the relay starts from SUBSCRIBE_TRACKS carries its filters (draft-23 §3.6.2), and counts them against MAX_FILTER_RANGES: today a later REQUEST_UPDATE can reach twice the limit.
A `moqt` client can also send filters on SUBSCRIBE_TRACKS; today only the relay's receiving side is tested, with a mock.
