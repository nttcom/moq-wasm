# [S] Check whether a FETCH waiting on an open group serves objects past undecided Object IDs

Next: write a test that starts a FETCH at {0, 0} on an open group, delivers objects 0 and 2 (id 1 skipped), closes the group, and checks what the subscriber sees after `FetchCursor::next` (`services/relay/src/modules/data_plane/cache/track_cache/fetch_cursor.rs`) takes object 2.

## Goal

A FETCH stream does not deliver an object at a higher Object ID while the positions between the cursor and it are undecided, and never ends with a FIN that makes the subscriber read them as objects that do not exist (draft-18 §10.12.3).
`next_group_object_or_wait` (`services/relay/src/modules/data_plane/cache/track_cache/open_subgroup.rs:390`) returns the next cached object at or after the cursor, so a live FETCH waiting at {0, 1} is handed {0, 2} while {0, 1} stays undecided after the group closes (see `closing_the_group_decides_the_tail_but_not_a_skipped_id`). Suspected from reading the code on 2026-12-15; not reproduced.
