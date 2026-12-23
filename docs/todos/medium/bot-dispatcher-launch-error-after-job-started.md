# [S] Keep one bot per room when a launch fails after its job started

Next: in the launch-error branch of `Bots::start` (`services/bot-dispatcher/src/bots.rs`), settle the start as cancelled (`BotStore::settle_start`) before writing `failed`.

## Goal

A launcher that times out or errors after its job was created leaves a job that never joins. Today the record turns `failed` and frees the room, and a job that already took its token joins beside the next bot: a test with a token taken during the failing launch got tokens for two bots in one room.

## Plan

Open question: what `start` answers and records when the bot was already admitted, since it is running.
