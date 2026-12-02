# [XS] Refuse subscribe numbers that wasm's integer arguments would wrap

Next: validate `rendezvousTimeoutMs` and `priority` in `MoqSession.subscribe*` (`sdk/js/js/src/core/session.ts`) as `checkDeliveryTimeout` does for `deliveryTimeoutMs`.

## Goal

A fraction, a negative number, or a value past `u32`/`u8` throws `RangeError` instead of reaching `sdk/js/src/session.rs` (`Option<u32>`, `Option<u8>`), which silently wraps it.
