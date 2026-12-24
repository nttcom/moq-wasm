# [S] Treat an unreadable catalog the same way in every reader

Next: choose fail or skip, then align `crates/broadcast/src/catalog_reader.rs:99`, `following.rs:215`, and `services/recorder/src/recorder.rs:307`.

## Goal

One behaviour for a catalog that `Catalog::parse` refuses. `CatalogReader` and the recorder fail or warn on it; `following::CatalogStream` skips it.

## Plan

Behaviour choice. Skipping everywhere would leave `BroadcastReader` waiting for ever on a catalog version it cannot read (msf-02 §5.1.1), where it now fails with the reason.
