# `google-cloud` Architecture

Minimal HTTP helpers (over `reqwest`) for Google Cloud APIs. Every call authenticates as the workload's own service account—no key file is ever read. `ObjectTokens` narrows that account's token before another workload gets it.

## Modules

| Module | Key types | Responsibility |
| --- | --- | --- |
| `metadata_token.rs` | `MetadataToken`, `identity_token` | Fetches service-account OAuth access tokens (`Authorization: Bearer`) and audience-scoped Google ID tokens from the metadata server. |
| `object_token.rs` | `ObjectTokens` | Exchanges the workload's access token for one limited to the Cloud Storage objects of one directory. |
| `jwt.rs` | `IapVerifier`, `IdTokenVerifier` | Verifies ES256 IAP assertions and RS256 Google ID tokens using a shared JWKS cache. |
| `testing.rs` | `SilentServer`, `TestIapKey`, `TestRsaKey`, `FakeTokenExchange` | Test doubles for keys, hanging servers, and the token exchange (behind the `testing` feature). |

## Key Details

- **Metadata tokens (`metadata_token.rs`)**:
  - `MetadataToken` reads `instance/service-accounts/default/token` on Cloud Run / Compute Engine and caches it until 1 minute before expiry. Outside Google Cloud, the call fails, so services that also run locally pair it with an environment token fallback.
  - `identity_token` reads `instance/service-accounts/default/identity` for a target audience (used, e.g., when a recorder job authenticates to `bot-dispatcher`).
- **Object tokens (`object_token.rs`)**: the source token comes from the metadata server, read again within 5 minutes of its end, and is exchanged at `https://sts.googleapis.com/v1/token` with a [Credential Access Boundary](https://docs.cloud.google.com/iam/docs/downscoping-short-lived-credentials): `roles/storage.objectUser` on the objects whose names start with `<directory>/`, with `\` and `'` escaped in the CEL literal. It lives as long as the answer's `expires_in`, or its source without one, and is refused within a minute of its end. The bucket needs uniform bucket-level access. No token type here implements `Debug`.
- **JWKS cache (`jwt.rs`)**: 5-second request timeout and 60-second refresh throttle, shared by both verifiers.

## Callers

| Caller | Uses |
| --- | --- |
| `console` | `IapVerifier` for IAP assertion verification |
| `recorder` | `identity_token` for calling `bot-dispatcher`; `ObjectTokens` for the storage tokens `recorder serve` hands its bots |
| `job-launcher` | `MetadataToken` to start Cloud Run Jobs |
| `bot-dispatcher` | `MetadataToken` (Cloud Run Jobs) and `IdTokenVerifier` (bot ID tokens) |
| `live-translate` | `MetadataToken` for Agent Platform calls |
