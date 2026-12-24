# [XS] Add recording_id to the recorder's upload errors

Next: carry the recording id in `Upload` and log it at `services/recorder/src/upload_task.rs:88` and `:104`.

## Goal

Both ERROR lines can be found by recording, as `upload task failed` already can (AGENTS.md §7, self-contained fields).
