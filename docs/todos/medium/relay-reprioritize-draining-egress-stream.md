# [S] Apply a priority change to an egress stream that drains after its FIN

Next: follow the Subscriber Priority in `drained` as well as the group position (`services/relay/src/modules/data_plane/egress/group_sender.rs:1158`), with a test that fails first.

## Goal

A SUBSCRIBE_UPDATE that changes the Subscriber Priority reaches the QUIC stream while its data is still unacknowledged.
Today `drained` waits only on `position_moved`; `LivePriority::changed` (`group_sender.rs:250`) sees the change but only re-ranks the stream for preemption (found by reading, not reproduced).
