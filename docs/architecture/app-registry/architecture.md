# `app-registry` Architecture

## Status
Living document. Update alongside any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
`app-registry` reads and writes the shared app registry—a single JSON array matching the VTS apps file shape, stored in Cloud Storage (production) or a local file (development, tests, single on-premises server).

Each app row holds:
- **Core**: `appId`, `secret`, `isRelay`
- **Metadata** (optional): `name`, `projectId` (the console project that owns the app, [`console/architecture.md`](../console/architecture.md)), legacy owner `sub` (from before projects; the console moves such apps into a project and clears it), `createdAt`, `rotatedAt` (last secret rotation)
- **SIP gateway `phone` settings** ([`sip-gateway/architecture.md`](../sip-gateway/architecture.md)): E.164 inbound `numbers`, `callWebhook` queried for inbound calls, and `allowedDestinations` outbound prefixes
- **Ingest `streamKeys`**: long-lived keys an encoder (OBS, ffmpeg) uses to publish over RTMPS or SRT through `ingest-gateway`. Each has a public `keyId` (`sk_` + 32 lowercase hex, shown in plaintext in the SRT stream ID), a `secret` (the SRT passphrase and the part after `.` in the RTMP key `<keyId>.<secret>`), the `namespace` it publishes to under the app (`<appId>/<namespace>`), an optional `name`, and `createdAt`. `Apps::stream_key` finds a key and its app by `keyId`; `is_stream_key_id` checks the `keyId` shape.

Access control (who may create an app or stream key), limits, and secret and key ID generation belong to callers, not this crate.

`temporary_signing_secret` implements the temporary-app branch of the signing secret rule so a caller that must not read the registry for `temp-` IDs (`bot-dispatcher`) shares it. `Apps::signing_secret` is the full rule for which secret signs or verifies an app's tokens: `temp-` IDs (`auth_token::TEMPORARY_APP_ID_PREFIX`) are reserved for temporary apps and use the caller's temporary secret when configured (never a relay), failing with `SigningSecretError::MissingTemporarySecret` when none is configured even if the registry has that ID; other IDs are looked up in the registry (`SigningSecretError::UnknownApp` if absent). The returned `SigningSecret` carries `is_relay` so each caller decides whether relay apps are allowed.

## Modules

| Module | Key types | Responsibility |
| --- | --- | --- |
| `app.rs` | `App`, `Apps`, `Phone`, `StreamKey`, `SigningSecret`, `SigningSecretError` | Row schema and validation. `Apps::new` enforces row invariants; `Apps::parse_skipping_invalid` applies the same rules and leaves out what breaks them; `Phone::allows_destination` checks outbound prefixes; `Apps::stream_key` looks up a stream key by `keyId`; `temporary_signing_secret` and `Apps::signing_secret` resolve an app's signing secret and relay flag. |
| `store.rs` | `Document`, `DocumentStore`, `RegistryStore` | `DocumentStore<D>` keeps one JSON document `D` (`load`, and `update`: load, mutate, validate, conditional write, retry). `Document` is how a document parses, serializes, and validates its rows, and what it reads as while missing; `RegistryStore` is `DocumentStore<Apps>`. Other documents (the console's projects) reuse the same storage. |
| `reader.rs` | `RegistryReader` | The registry of a service that only reads it: a tolerant `load` and no write. |
| `location.rs` | `Location` | Backend selector. `Location::from_env` accepts caller-chosen env var names so VTS and console keep their own names. `Location::same_document` compares object paths as `object_store` parses them and file paths after resolving `.`, `..`, and symlinks, so console can refuse a projects location that is the registry. |
| `object_storage.rs` | `ObjectStorage` | Cloud Storage backend over `object_store`'s `GoogleCloudStorage` (object version from load + `PutMode::Update`). Reads and writes text; knows no document. |
| `file.rs` | `DocumentFile` | Local file backend. Uses a content hash as generation; checks it, writes a temp file, and atomically renames over the document. |

### Validation Rules (`Apps::new`)
Rejects:
- Empty `appId` or `secret`, or duplicate `appId`
- Non-E.164 phone numbers or destination prefixes
- `numbers` set without `callWebhook`
- The same inbound phone number listed on two apps
- A stream key whose `keyId` is not `sk_` + 32 lowercase hex or appears twice across all apps, whose `secret` is not 10 to 79 characters (the SRT passphrase range), or whose `namespace` has an empty `/`-separated element

## Update Flow

```mermaid
sequenceDiagram
    participant C as Caller
    participant S as DocumentStore
    participant B as Backend
    loop up to 5 attempts
        S->>B: load
        B-->>S: text, generation N
        S->>S: Document::parse
        S->>C: change(&mut rows)
        S->>S: Document::from_rows (validate)
        S->>B: store if generation == N
        alt concurrent writer won
            B-->>S: conflict
        else
            B-->>S: written
        end
    end
```

## Invariants

**Concurrency & atomicity**
- **Optimistic concurrency**: Every write checks the generation read at load; a losing writer reloads and retries. Cloud Storage enforces this across machines; the file backend serializes check-and-rename within one process only (no cross-process lock).
- **Atomic local reads**: Readers of the file backend never see partial writes because stores rename a complete temporary file into place.
- **Pure mutation callbacks**: `update` may invoke `change` multiple times on retry, so callbacks must have no external side effects.

**Data safety & rollout**
- **No invalid or no-op writes**: Invalid mutations are never written; an unchanged document skips the store entirely.
- **Pre-provisioned registry**: `load` fails if the registry does not exist; it is initialized out of band with the relay's app. A document whose `Document::when_missing` returns a value (the console's projects) reads as that value while missing, and the first `update` creates it (`PutMode::Create` on Cloud Storage, an existence check under the write lock for files), so two first writers still conflict and retry.
- **Unknown fields survive a write**: every stored struct (`App`, `Phone`, `StreamKey`, and the console's `Project` and `Member`) keeps the fields it does not know, so an older or rolled back writer does not erase a newer one's. They never appear in a response, since they may hold secrets. A version older than this rule still drops them.
- **Strict writers, tolerant readers**: `load` and `update` fail on any broken rule, so a bad row is never rewritten away. Services that only read the registry hold a `RegistryReader`, which has no write. It leaves out as little as possible and logs each part at ERROR once per stored version, so one bad row does not stop them; a part left out still takes the IDs and numbers it names. It fails the load when the document is evidently not a usable registry, such as one with no readable app.
