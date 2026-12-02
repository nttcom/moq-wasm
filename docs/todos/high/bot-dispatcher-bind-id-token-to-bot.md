# [S] Decide whether to bind bot ID-token auth to the specific bot ID

Next: decide whether to bind `Bots::authenticated` (`services/bot-dispatcher/src/bots.rs:378-406`) to the launching bot instance or document the shared-service-account trust boundary in `docs/architecture/bot-dispatcher/architecture.md:66`.

## Goal

A compromised bot job cannot use its Google ID token to call `/token` or `/heartbeat` for another app's active bot, or the cross-bot trust boundary is explicitly documented and accepted.
Today `authenticated` (`bots.rs:378-406`) accepts any ID token from an allowed `BOT_DISPATCHER_JOB_SERVICE_ACCOUNT` (`:392-398`) for any `id` when `record.key_sha256` is `None` (all Cloud Run jobs), letting one job mint relay tokens for or terminate other apps' bots (`bots.rs:315-376`).

## Plan

Open decision: bind Cloud Run job calls to one bot ID vs accept service-account-level isolation.
Options: (1) pass a random per-bot nonce/key at launch (like local launcher's `BOT_DISPATCHER_BOT_KEY` + `key_sha256` at `bots.rs:170,180,388-391`) and require both ID token and nonce (note `architecture.md:155` flagged that Cloud Run execution overrides expose args/env to IAM viewers), or (2) keep ID-token-only auth and document the shared-job-SA limitation in `docs/architecture/bot-dispatcher/architecture.md:66,150`.
