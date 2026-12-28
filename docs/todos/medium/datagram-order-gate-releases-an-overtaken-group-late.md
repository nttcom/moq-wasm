# The datagram audio order gate releases an overtaken group late

`ObjectOrderGate` releases the first object of a later group at once, even
while it holds an object of an earlier group (`(0,0)`, `(0,2)`, then `(1,0)`).
The held `(0,2)` then leaves when its 20 ms hold ends, after `(1,0)`, and moves
the last released location back to group 0. Audio is decoded out of order, a
duplicate of `(1,0)` is accepted and played again, and `(1,1)` waits 20 ms.

Both gates do this: `sdk/mobile/src/player/order.rs` and
`sdk/js/src/media/internal/objectOrderGate.ts`. Release the held objects of
earlier groups before the first object of a later group, in both, and drop the
exclusion in the property test of `order.rs`.
