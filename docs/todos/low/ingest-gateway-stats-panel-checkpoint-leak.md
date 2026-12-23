# [XS] Prune ended connections from `StatsPanel` checkpoints

Next: in `StatsPanel::run` (`services/ingest-gateway/src/listen/stats_panel.rs:90-110`), retain in `checkpoints` only the connection IDs present in the current `registry.snapshot()`.

## Goal

Running `ingest-gateway listen --stats` keeps `checkpoints` bounded to active connections. Today `Registration::drop` removes ended connections from `ConnectionRegistry` (line 79), but `StatsPanel::run` only inserts into `checkpoints` (line 106) and never removes ended IDs, so the map grows without bound over the process lifetime.
