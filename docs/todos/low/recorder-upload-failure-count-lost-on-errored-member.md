# [XS] Report failed uploads on a member that already has an error

Next: in `report_failed_uploads` (`services/recorder/src/room_recording.rs:354`), add the count to the newest entry of the participant even when it has an error.

## Goal

A participant paused on a refused catalog keeps that error after recording resumes, so a later failed upload of theirs shows only in the `ERROR` log: the room manifest omits the file and the member status never says so.
