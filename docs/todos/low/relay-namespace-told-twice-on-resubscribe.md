# [S] Do not send a decided announcement to a subscription made after the decision

Next: force the order UNSUBSCRIBE_NAMESPACE, SUBSCRIBE_NAMESPACE between `decide` and the send in `deliver_in_turn` (`services/relay/src/modules/namespace_registry.rs:77`).

## Goal

A viewer is told of one publication once. The unsubscribe forgets the record, the first send goes to the new subscription, and the new subscription's offer sends it again; draft-18 `moqt` drops the duplicate, draft-14 does not.
Found by reading.
