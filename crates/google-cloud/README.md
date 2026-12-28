# google-cloud

Minimal Google Cloud HTTP client using workload identity (no service-account key files): metadata server tokens and Google IAP / ID token JWKS verification.

> **Workspace crate**: Internal library shared by [`job-launcher`](../job-launcher/README.md), `console`, `bot-dispatcher`, and `recorder`. Native-only.

## Usage

Runs inside an `async fn` returning `anyhow::Result<()>`.

### Verify an IAP assertion or Google ID token

```rust
use google_cloud::{GOOGLE_IAP_KEYS_URL, IapVerifier};

let verifier = IapVerifier::new(audience, GOOGLE_IAP_KEYS_URL.parse()?)?;
let caller = verifier.verify(iap_jwt_header, now_unix_secs).await?;
```

Use `IdTokenVerifier::new(GOOGLE_CERTS_URL.parse()?, audience, service_accounts)?` to verify RS256 Google OIDC ID tokens from allowed service accounts.

## Key types & features

| Item | Role |
| --- | --- |
| `MetadataToken`, `identity_token` | Fetches OAuth access tokens (cached) and OIDC ID tokens (uncached) from `http://metadata.google.internal` |
| `IapVerifier`, `IapCaller`, `GOOGLE_IAP_KEYS_URL` | Verifies ES256 Cloud IAP JWT assertions against Google's JWK set |
| `IdTokenVerifier`, `GOOGLE_CERTS_URL` | Verifies RS256 Google ID tokens for an allowlist of service account emails |
| `testing` feature | Exposes `testing::{FakeTokenExchange, TestIapKey, TestRsaKey}` for tests (`[dev-dependencies]` only) |

## Behavior & caveats

- **Workload identity only**: `MetadataToken` and `identity_token` call `metadata.google.internal` with a 5 s timeout and fail outside GCP. `MetadataToken` caches tokens until `expires_in - 60 s`.
- **JWKS refresh & clock skew**: Unknown `kid` triggers a JWKS refetch at most once per 60 s after a successful fetch (failed fetches do not start the cooldown, so subsequent calls retry immediately). `IapVerifier` allows ±30 s clock skew on `iat`/`exp`; `IdTokenVerifier` checks strict `exp > now` and `email_verified: true`.

## Further reading

- Architecture: [docs/architecture/google-cloud/architecture.md](../../docs/architecture/google-cloud/architecture.md)
