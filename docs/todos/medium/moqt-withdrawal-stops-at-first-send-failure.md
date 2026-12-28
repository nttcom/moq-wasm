# [S] Keep withdrawing after one send fails

Next: collect the first error and continue at `crates/moqt/src/modules/moqt/domains/subscriber/namespace.rs:261`.

## Goal

One failed send does not skip the other connections, as for a track's end (#3006). `forget_and_withdraw` breaks out of the loop.
Found by reading.
