# [S] Report a catalog object that is malformed inside its encryption

Next: in `catalog_decryption_error` (`sdk/js/wasm/decryption_error.rs:10`), give the `UnprotectError` variants that map to `None` a reason.

## Goal

A receiver learns why it has no catalog. Today an object with malformed Immutable Properties or plaintext is dropped without `onDecryptionError`, and `catalogText` keeps waiting. Found by reading; only a faulty publisher sends one.
