# [S] Remove the non-standard `0x01` prefix from draft-14 End of Group datagrams

Next: check which deployed draft-14 peers still rely on `END_OF_GROUP_PREFIX` at `crates/moqt/src/modules/moqt/data_plane/object/datagram_field.rs:16` before removing it from `DatagramField::decode` (`:50-55`) and `encode` (`:103-105`).

## Goal

Draft-14 End of Group datagrams (`0x02`, `0x03`, `0x06`, `0x07`) put `Object ID` (or `Publisher Priority` when omitted) directly after `Group ID`, matching draft-14 §10.3.1 Figure 31 and Table 6.
Today `DatagramField` writes and requires an extra `0x01` byte before `Object ID`, so it does not interoperate with spec-compliant draft-14 peers (draft-18 datagrams in `version/draft18/objects.rs:855` are unaffected).

## Plan

Removing the prefix breaks wire compatibility with existing draft-14 peers built against this crate.
Open: drop it once deployed peers move to draft-18, or coordinate a draft-14 cutover.
