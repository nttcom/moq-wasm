# [L] Split the recorder into a storage library, an API and jobs

Next: move the storage modules (`services/recorder/src/store.rs`, `archive.rs`, `archive_reader.rs`, `recordings.rs`) into a library crate the rest of `services/recorder` uses.

## Goal

The read-only API of `recorder serve` ships without GStreamer and the recording pipeline. Today one crate of about 27,000 lines holds recording, API, bot, composite, transcription and two indexers, all in one image.

## Plan

Three parts: storage library, API, jobs. Start only once no domain module takes the CLI argument types of `src/main.rs` (`SearchArgs`, `IndexArgs`).
