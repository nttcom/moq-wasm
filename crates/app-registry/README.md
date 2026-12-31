# app-registry

Loads and atomically updates the JSON registry of apps whose secrets sign client JWTs, backed by Google Cloud Storage or a local file.

> **Workspace crate**: Internal library shared by [`services/vts`](../../services/vts/README.md), [`services/console`](../../services/console/README.md), [`services/bot-dispatcher`](../../services/bot-dispatcher/README.md), and [`services/sip-gateway`](../../docs/architecture/sip-gateway/architecture.md). Native-only.

## Registry format

```json
[
  {
    "appId": "ac8adbc8-a2ff-4c41-9f5e-fdaed5e1e65e",
    "name": "camera site 1",
    "secret": "...",
    "isRelay": false,
    "projectId": "8b0c5a52-6f0e-4d5e-9f3a-2f4d6c1b7e90",
    "createdAt": 1760900000,
    "rotatedAt": 1760990000
  }
]
```

Every entry requires non-empty `appId` and `secret` plus `isRelay`. `projectId` names the console project that owns the app; `sub` is the IAP `sub` of an app's owner from before projects, which the console clears when it moves the app into a project. An optional `phone` block (`numbers`, `callWebhook`, `allowedDestinations`) configures SIP gateway routing, and an optional `streamKeys` array (`keyId`, `secret`, `namespace`, `name`, `createdAt`) holds the app's ingest stream keys. Seed a new file or GCS object with `[]` before calling `load()` or `update()`.

## Usage

Inside an `async fn` returning `anyhow::Result<()>`:

```rust
use app_registry::{App, Location, LocationVariables, RegistryStore};

let location = Location::from_env(&LocationVariables {
    file: "APPS_FILE",
    bucket: "APPS_BUCKET",
    object: "APPS_OBJECT",
})?
.expect("set APPS_FILE or APPS_BUCKET");

let store = RegistryStore::new(location)?;
let apps = store.load().await?;
let _app = apps.get("ac8adbc8-a2ff-4c41-9f5e-fdaed5e1e65e");

// Mutate and persist (keep the callback side-effect free; retries on conflict).
store
    .update(|rows: &mut Vec<App>| {
        if let Some(app) = rows.iter_mut().find(|a| a.app_id == "ac8adbc8-a2ff-4c41-9f5e-fdaed5e1e65e") {
            app.name = Some("camera site 1".into());
        }
        Ok(())
    })
    .await?;
```

## Key types & features

| Item | Role |
| --- | --- |
| `RegistryStore` | `DocumentStore<Apps>`: async `load()` → `Apps` and optimistic-concurrency `update(\|&mut Vec<App>\| ...)` |
| `RegistryReader` | The registry of a service that only reads it: `load()` leaves out and logs what breaks a rule, and there is no write |
| `DocumentStore`, `Document` | The same storage for another JSON document: implement `Document` (parse, serialize, validate rows, and optionally `when_missing` to read a missing document as empty) and use `DocumentStore<D>` |
| `Location`, `LocationVariables` | Selects `Location::File(PathBuf)` or `Location::CloudStorage { bucket, object }` (directly or via `Location::from_env`); `Location::same_document` tells whether two locations name one document |
| `Apps`, `App`, `Phone`, `StreamKey`, `SigningSecret`, `SigningSecretError`, `temporary_signing_secret`, `is_e164`, `is_stream_key_id` | Validated app collection, SIP phone configuration, and ingest stream keys (`Apps::stream_key` looks one up by `keyId`); `temporary_signing_secret` and `Apps::signing_secret` are the shared rule for `temp-` vs registry signing secrets |
| `testing` feature | Exposes `testing::TemporaryRegistryFile` (`store()` for the registry, `document_store::<D>()` for another document) for tests (`[dev-dependencies]` only) |

## Backends & caveats

| Backend | Generation check | Concurrency |
| --- | --- | --- |
| `Location::CloudStorage` | `object_store` `PutMode::Update` (GCS generation precondition, 2 s timeout, no retries) | Safe across multiple writers/processes |
| `Location::File` | Content hash + `<path>.tmp` rename | Single writer process only |

- **Environment resolution**: `Location::from_env` returns `Ok(None)` when neither env var is set, fails if both are set, defaults `object` to `"registry.json"`. Cloud Storage uses `object_store`'s Application Default Credentials (service-account files, ADC, or the GCE metadata server).
- **Optimistic retries**: `update()` skips writing when unchanged, validates via `Document::from_rows` (`Apps::new` for the registry), and retries up to 5 attempts on conflict.
- **Validation**: `Apps::new` rejects empty `appId`/`secret`, duplicate `appId`, invalid E.164 numbers/prefixes, phone numbers without `callWebhook`, phone numbers shared across two apps, and stream keys with a `keyId` other than `sk_` + 32 lowercase hex (`is_stream_key_id`) or shared across apps, a `secret` outside 10 to 79 characters, or a `namespace` with an empty `/`-separated element. Unknown JSON fields are kept on write.
- **Readers**: [strict writers, tolerant readers](../../docs/architecture/app-registry/architecture.md#invariants).

## Further reading

- Architecture: [docs/architecture/app-registry/architecture.md](../../docs/architecture/app-registry/architecture.md)
