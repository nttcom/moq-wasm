# [XS] Refuse `setPriority(undefined)`

Next: reject `undefined` in `setPriority`, `sdk/js/src/core/session.ts:500`; `checkInteger` lets it through because optional numbers share it.

## Goal

`setPriority(undefined)` from JavaScript rejects with a message. Today the wasm `u8` argument turns it into 0, the highest priority. Found by reading; not reproduced.
