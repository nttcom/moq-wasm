# [S] Keep withdrawing after one send fails

Next: collect the first error and continue at `crates/moqt/src/modules/moqt/domains/subscriber/namespace.rs:260` and `crates/moqt/src/modules/moqt/version/draft18.rs:776`.

## Goal

One failed send does not skip the other connections or request streams, as for a track's end (#3006). `forget_and_withdraw` breaks out of the loop; draft-18 `PublishNamespaceDone` uses `?` on streams already taken out of `outgoing`.
Found by reading.
