# `object_store` for Object Storage

**Status:** Accepted (2026-10-16)

## What

`object_store` (`default-features = false`, features: `fs`, `gcp`) stores objects in Google Cloud Storage, or in a local directory through `file://` URLs.

## Context

- `recorder` uploads closed recording files to object storage (GCS first, S3 later) instead of keeping them on local disk. Uploads must authenticate through VM or Cloud Run service accounts or developer ADC, refresh tokens, retry transient errors, and stream files of tens of megabytes without buffering them in RAM.
- `bot-dispatcher` scales to zero and runs several instances, so its state lives outside memory. Allowing at most one active bot per `(type, room)` needs atomic create-if-absent and conditional replace writes.
- `app-registry` shares one JSON object across VTS, console, and bot-dispatcher; concurrent writers need conditional replace.

## Alternatives

- **A custom `Uploader` trait and a GCS client over `reqwest`:** Reimplements OAuth token refresh, retries, resumable and multipart uploads, a local-filesystem backend, and later S3 SigV4 signing.
- **Vendor SDKs (`google-cloud-storage`, `aws-sdk-s3`):** Large dependency trees with their own client and error types, which still need a custom abstraction layer.
- **Sidecar sync (`gcsfuse` or `rclone`)** (`recorder`): Adds a process per recorder, and the recorder cannot tell when an upload finished.
- **A database (Firestore or Cloud SQL)** (`bot-dispatcher`): The operational cost of another service for a handful of small JSON objects.

## Decision

Use `object_store` with `fs` and `gcp`.

- `fs` (`LocalFileSystem`) serves `file://` URLs for local runs with the same object layout. It adds `walkdir` and `nix` to the lock.
- The store is an `Arc<dyn ObjectStore>` built from the store URL, so S3 needs only the `aws` feature and an `s3://` URL.
- It reads service-account files, ADC, or the GCE metadata server automatically, and reuses `reqwest` 0.13 and `aws-lc-rs` from the workspace lock.
- `PutMode::Create` and `PutMode::Update` map directly to GCS generation preconditions.

`object_store` stores the app registry, bot state, and recordings; `google-cloud` covers metadata tokens and token verification.
