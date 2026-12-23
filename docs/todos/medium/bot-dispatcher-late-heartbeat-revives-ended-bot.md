# [S] Ignore a late heartbeat of a bot that has ended

Next: make the record write in `Bots::heartbeat` (`services/bot-dispatcher/src/bots.rs`) conditional on the version it read.

## Goal

A `running` heartbeat the bot gave up on after its 10 s timeout cannot overwrite a later `finished`. Today both write unconditionally, so the ended bot shows as `running` and its room answers `409` for 90 s (reproduced by interleaving the two calls).

## Plan

A `file://` store has no conditional replace (see `BotStore::take_room`), so it keeps today's behaviour.
