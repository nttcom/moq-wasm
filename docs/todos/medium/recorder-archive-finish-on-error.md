# [S] Finish the MoQ archive whatever ends the recording

Next: in `record_part` (`services/recorder/src/archive.rs`), finish the archive when a track read, a SUBSCRIBE or the session fails, as a refused catalog already does.

## Goal

What was buffered and the chunk manifest survive every failure. Today those errors return before `Archive::finish`, so the chunks already uploaded have no manifest.

## Plan

Open: whether the local JSON lines file of a failed archive should still end with `{"complete": true}`.
