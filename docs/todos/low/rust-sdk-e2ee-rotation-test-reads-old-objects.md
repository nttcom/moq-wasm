# [XS] Skip objects sent before the key rotation in the Rust SDK E2EE test

Next: after `set_send_key`, read `audio`, `video` and `sensors` until the new payload arrives (`sdk/rust/src/e2ee.rs:323`).

## Goal

`encrypted_broadcast_decrypts_catalog_media_and_timeline_across_key_rotation` passes whatever is queued. The pushes that wait for each first object can queue more than one, so the next read can return `opus` or `sensor`, not `opus2` or `sensor2`.
It failed once; this cause is read, not reproduced.
