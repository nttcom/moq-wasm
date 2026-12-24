# [S] Keep converted datagrams off a publisher's own Subgroup IDs

Next: pick what a single-preference session gets for a stream subgroup at or above `CONVERTED_DATAGRAM_SUBGROUPS` (`services/relay/src/modules/domain/single_preference.rs:3`).

## Goal

A draft-14 subscriber of a mixed draft-18 track never gets two subgroups under one ID: a datagram with Object ID n goes on subgroup 2^61+n, which a publisher may also use for a stream in the same group.

## Plan

Open (decision needed): skip such a stream subgroup with a WARN, or end the subscription; limit either to tracks that carry datagrams, as every draft-14 session is single-preference and stream-only tracks must keep flowing.
Only 2^61..2^62 is open (higher IDs are already skipped), no reserved range is free for a draft-18 publisher, and FETCH (`SinglePreference::forwarding`) must decide the same way.
