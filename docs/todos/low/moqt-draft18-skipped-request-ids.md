# [S] Cap the Request IDs a draft-18 peer can leave unused

Next: decide a cap and its termination code for `RequestIdSet::ahead` (`crates/moqt/src/modules/moqt/version/draft18/request_id_set.rs`).

## Goal

A peer that skips Request IDs cannot grow the session's state without a limit. draft-18 §10.1 closes on a wrong parity or a repeated ID only, and IDs can arrive out of order, so every ID above a skipped one is listed.
