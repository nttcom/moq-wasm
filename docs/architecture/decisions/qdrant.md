# Qdrant for Recording Search

**Status:** Accepted (2026-12-21)

## What

Self-hosted Qdrant as a single-node StatefulSet with a PersistentVolumeClaim in the existing GKE cluster, added as an optional component of `deploy/helm/moq-wasm` (`qdrant.enabled`, off by default). The Service is cluster-internal and exposes only the REST port 6333. `recorder` calls the REST API with `reqwest` ([reqwest.md](reqwest.md)).

One collection holds the passages of every app, with the `app` payload field as the tenant key. Qdrant is a derived index: the source of truth is the transcript in the object store, so it needs no backups and can be rebuilt from the store.

## Context

`recorder` embeds recording passages with EmbeddingGemma 2 ([embeddinggemma.md](embeddinggemma.md)) for natural-language search ([recorder/architecture.md](../recorder/architecture.md#recording-search-index)). Search must filter by app, find nearest neighbors among passages of one app, and return the stored passage metadata.

The service runs in the existing GKE cluster, where the Helm chart already deploys optional components. Traffic is a few inserts during transcription and a few queries per user action, not a hot path.

## Alternatives

- **pgvector on PostgreSQL:** A general-purpose database with vector search, but the repository runs no PostgreSQL yet. It adds a database StatefulSet or operator, upgrades, and backups for one index, and payload filtering for per-app search fits Qdrant directly.
- **In-process brute force:** Load all passage vectors into `recorder` memory and scan them per query. Simple for a small dataset, but the index must be shared across stateless `recorder` replicas, grows with every app's recordings, and would be rebuilt or fetched per instance.
- **Managed vector databases:** Offload operations, but add per-vector or per-instance cost, send recording content or embeddings outside the cluster, and add another cloud service and credential path. Self-hosted Qdrant stays in the cluster and is deployed by the chart the services already use.
- **`qdrant-client` crate:** A typed API over gRPC, but adds a crate family and gRPC stack for a few REST calls.

## Decision

Deploy self-hosted Qdrant with the Helm chart as described above, from the `qdrant/qdrant:v1.20.4-unprivileged` image pinned by digest.

The chart generates an API key Secret (`<release>-qdrant`, key `api-key`) that survives upgrades and sets `QDRANT__SERVICE__API_KEY` from it; clients send the key in the `api-key` header.

## Consequences

- **Negative:** Operators run and upgrade Qdrant and its PVC. A single replica interrupts search during restarts and upgrades, and losing the PVC requires reindexing from the object store.
