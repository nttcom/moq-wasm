# [S] Read `initDataList` entries by their type

Next: make `InitData.type` an enum in `crates/msf/src/catalog.rs` and have `Catalog::init_data` return only `inline` data.

## Goal

`select_tracks` reads a catalog whose AAC track has an `initDataList` entry of type `track-property` or `object-property` (draft-ietf-moq-msf-02 §5.1.7).
Today `audio_config` (`crates/broadcast/src/selection.rs`) decodes the `data` of every entry as Base64, so such a catalog can fail the whole selection.
Found by reading the code, not reproduced.
