# [S] Reset a reader that skipped objects a finished stream brought late

Next: let `NextObject::Finished` in `services/relay/src/modules/data_plane/egress/group_sender.rs:662` tell a reader that missed cached objects from one whose Object IDs have a real gap.

## Goal

With two publishers, one stream delivers 0 and 3, then another delivers 0 to 3 and ends with a FIN. A reader past 3 gets 0 and 3 and a FIN, although 1 and 2 exist; draft-14 §10.4.3 and draft-18 §11.4.3 ask for a reset.
