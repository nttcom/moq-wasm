# [S] Decide whether `/tokens/refresh` rejects or preserves launch-token lifetime

Next: decide how `TemporaryApps::refresh` (`services/temporary-apps/src/issuer.rs:56-62`) and `TemporaryApps::sign` (`:86-98`) should handle a `bots`-only launch token minted by `sign_launch` (`:77-83`).

## Goal

A 60 s `bot-dispatcher` launch token (`LAUNCH_TOKEN_LIFETIME`, `issuer.rs:13`) cannot be extended into a 1 h `bots`-scoped token through `POST /tokens/refresh`.
Today `refresh` preserves every scope claim (`bots: ""` without `publish`/`subscribe`) but always re-signs with `TOKEN_LIFETIME` (1 h, `issuer.rs:11,87`).

## Plan

Open decision: reject launch tokens on refresh vs keep the incoming token's original lifetime.
Options: (1) reject tokens with a `bots` claim (or without `publish`/`subscribe`) in `TemporaryApps::refresh`, or (2) cap the refreshed lifetime to `min(TOKEN_LIFETIME, original_exp - original_iat)` so a 60 s launch token stays 60 s.
