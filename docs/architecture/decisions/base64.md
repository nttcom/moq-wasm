# `base64` for Base64 and base64url Data

**Status:** Accepted (2026-10-13)

## What

`base64` encodes and decodes Base64 and unpadded base64url wherever a format carries binary data as text.

## Context

Formats that the workspace reads or writes embed binary data as Base64: SDP `sprop-parameter-sets`, MSF catalog init data, and JWT segments and JWK values.

## Alternatives

- **A hand-written Base64 encoder and decoder (about 40 lines):** Duplicates a crate that the workspace already uses.
- **Pass the raw text attribute to callers** (`mediapack`): Moves format-specific decoding out of the crate that owns RTP and SDP parsing.
- **Decode inside `msf`** (`broadcast`): Mixes media decoding into the catalog schema crate.

## Decision

Use `base64` at the version already in the workspace lock. `broadcast`, `auth-token`, `ingest-gateway pull`, `mediapack`, `google-cloud`, and `moqt` tests share it, so no package adds a crate.

## Usage

- **`mediapack`** (2026-10-13): `rtp::sdp` decodes and encodes `sprop-parameter-sets`, the Base64-encoded H.264 SPS and PPS that SDP announces out of band (RFC 6184 §8.1). `mediapack::rtp` carries H.264 and AAC over RTP, and the LOC publishers of this workspace need SPS and PPS in band before every IDR. The SDP parser decodes the attribute to seed `ParameterSetTracker`, and the muxer encodes it so generated SDPs play in FFmpeg and GStreamer.
- **`broadcast`** (2026-10-14): Encodes the LOC audio `AudioSpecificConfig` and CMAF init segments into the catalog (`broadcast.rs`), and decodes `AudioSpecificConfig` on read (`selection.rs`). MSF catalogs embed `AudioSpecificConfig` as Base64-encoded inline `initDataList` entries that `initRef` references (`draft-ietf-moq-msf-02` §5.1.7 and §5.2.14). `loc::Demuxer::audio` needs the raw bytes, which LOC objects do not carry.
- **`auth-token`**: Encodes the header and payload of HS256 JWTs ([aws-lc-rs.md](aws-lc-rs.md)).
- **`moqt`** (2026-12-17): Tests encode compact JWT-shaped token payloads for the token refresh tests without depending on `auth-token`.
- **`google-cloud`** (2026-11-21): Decodes the unpadded base64url segments of Google-signed JWTs (IAP assertions and Google ID tokens) and the values in Google's JWK sets (signatures, claims, P-256 coordinates, and RSA modulus and exponent), beside `aws-lc-rs` and `serde_json`.
