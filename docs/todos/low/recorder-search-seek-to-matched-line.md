# [M] Seek a speech search hit to the line the user wants

Next: decide the approach below, then change `passages` (`services/recorder/src/search_index.rs:62`).

## Goal

A speech hit plays from the passage start (`services/console/web/src/recordings.tsx:257`), up to 60 s before the line that matched.
One embedding ranks the whole passage, so the search does not know which of its lines matched.

## Plan

Open: (a) return each line's `start_ms` and seek on a line click (new API field, proposed), (b) embed one point per line (changes ranking and index size), or (c) shorten passages.
Each needs `recorder index --all` to update existing recordings.
