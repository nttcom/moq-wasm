# [S] Record a room even when the composite job is misconfigured

Next: build the composite launcher at `services/recorder/src/bot_job.rs:155` only when `composite` is requested, and turn its error into a failed composite as `transcribe_launch` does.

## Goal

A missing or unreadable `--composite-job` fails only the composite. Today every recording fails before it joins the room, also those without `composite`, for anyone running `recorder bot` with `--launcher cloud-run` or `kubernetes`.
The error comes after the `Starting` state was written (line 146), so the recording stays listed and turns into "the recording job stopped" 90 s later instead of naming the flag.
