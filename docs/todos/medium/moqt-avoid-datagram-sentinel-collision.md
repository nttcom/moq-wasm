# [XS] Stop using `u64::MAX` as the datagram sentinel in `ObjectLedger`

Next: replace `DATAGRAM = u64::MAX` in `crates/moqt/src/modules/moqt/data_plane/object_ledger.rs:48` with a dedicated bit in `Recorded::packed`, and add a draft-18 test with `Subgroup ID = u64::MAX`.

## Goal

A draft-18 object in subgroup `u64::MAX` and a datagram at the same location are detected as a conflicting duplicate (draft-18 §9.1).
Draft-18 §1.4.1 and §11.4.2 encode `Subgroup ID` as a full 64-bit `vi64` (`version/draft18/objects.rs:116`), contradicting `object_ledger.rs:41`'s 62-bit assumption; today `Subgroup { subgroup_id: u64::MAX }` collides with `DATAGRAM`.

## Plan

Keep `std::mem::size_of::<(Location, Recorded)>()` at 32 bytes (`object_ledger.rs:292`): `ObjectStatus` has only 4 variants (2 bits instead of 3), or `PAYLOAD_HASH` can use 51 bits, freeing a `DATAGRAM` flag bit in `packed`.
