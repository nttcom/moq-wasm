# [M] Seek a speech search hit to the line the user wants

Next: decide the approach below, then change `passages` (`services/recorder/src/search_index.rs:64`).

## Goal

A speech hit plays from the passage start (`services/console/web/src/recordings.tsx:257`), up to 60 s before the line that matched.
One embedding ranks the whole passage, so the search does not know which of its lines matched.

## Plan

Open: (a) seek on a line click using the `start_ms` the console already loads with the transcript (`useTranscript`; no API or index change), (b) return each line's `start_ms` in the hit, (c) embed one point per line, or (d) shorten passages.
(b)-(d) need `recorder index --all` to update existing recordings.
