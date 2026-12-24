# [S] Keep converted datagrams off a publisher's own Subgroup IDs

Next: pick what a single-preference session gets for a stream subgroup at or above `CONVERTED_DATAGRAM_SUBGROUPS` (`services/relay/src/modules/domain/single_preference.rs:3`).

## Goal

A draft-14 subscriber of a mixed draft-18 track never gets two subgroups under one ID: a datagram with Object ID n goes on subgroup 2^61+n, which a publisher may also use for a stream in the same group.

## Plan

Open (decision needed): skip such a stream subgroup with a WARN, or end the subscription. No reserved range is free, as a draft-18 publisher may use any Subgroup ID.
