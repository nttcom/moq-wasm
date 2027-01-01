# [S] Apply a DELIVERY TIMEOUT that a subscription update carries

Next: pass `delivery_timeout()` of the update handler to `DeliveryControl::requested` (`services/relay/src/modules/domain/delivery_control.rs`), which keeps the old value.

## Goal

A viewer that changes the timeout with SUBSCRIBE_UPDATE or REQUEST_UPDATE gets the new one. Both drafts allow it there (draft-14 §9.2.1.2, draft-18 §10.2.3 and §10.2.4).
`moqt` parses the value and the relay drops it. None of the SDKs is known to send it.
