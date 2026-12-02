# [S] Decide whether `/bots/*` requires an app-wide page token

Next: decide what scope claims `bots` (`services/temporary-apps/src/server.rs:148-156`) must require before calling `sign_launch` (`server.rs:177-180`).

## Goal

A room-scoped bot token for a temporary app cannot be exchanged for an app-wide `bots: ""` launch token unless that trust boundary is explicitly accepted.
Today `bots` calls `state.issuer.verify` (`server.rs:149`), which checks only the signature, `temp-` `appId`, and `exp`, so any valid temporary-app token — including a room-scoped token `bot-dispatcher` minted with the same shared secret — gets an app-wide `bots: ""` launch token.

## Plan

Open decision: require app-wide scope on `/bots/*` vs keep app-level trust for temporary apps.
Options: (1) require `publish == ""` and `subscribe == ""` (an app-wide page token from `POST /tokens`) on `/bots/*`, (2) narrow the minted launch token's `bots` claim to the caller token's room prefix, or (3) accept that all tokens of one temporary app share one trust boundary and document it in `docs/architecture/temporary-apps/architecture.md`.
