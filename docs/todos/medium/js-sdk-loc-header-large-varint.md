# [S] Keep reading after a LOC property value of 2^53 or more

Next: decide what `loc_header` returns for such a value at `sdk/js/wasm/session.rs:898`.

## Goal

A peer can send a LOC varint of 2^53 or more. `serde_wasm_bindgen` then refuses it, so the `locHeader` getter throws, the application's read loop ends, and `received` (`sdk/js/src/core/session.ts`) never frees that object.

## Plan

Open: drop the property, or carry the value as a `bigint`.
