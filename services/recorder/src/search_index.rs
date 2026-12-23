use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::digest::{self, SHA256};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::{
    IndexArgs, IndexTarget, SearchArgs,
    archive_reader::StoredRecording,
    retry::{
        RetryBudget, RetryPolicy, delay_ms, fetch_identity_token, retry_after_seconds, retryable,
    },
    room_state::{RecordingFormat, RoomRecord, RoomState},
    store::{RecordingKey, RecordingStore},
    transcript,
};

pub(crate) const COLLECTION: &str = "recording_passages_embeddinggemma2_q8";
const EMBEDDING_MODEL: &str = "embeddinggemma-2";
pub(crate) const EMBEDDING_DIMENSIONS: usize = 768;
const EMBEDDING_BATCH_SIZE: usize = 32;
const UPSERT_BATCH_SIZE: usize = 256;
const SEARCH_GROUP_SIZE: usize = 3;
const MAX_PASSAGE_CHARS: usize = 400;
const MAX_PASSAGE_MS: u64 = 60_000;
const LINE_SEPARATOR: &str = "\n";
const INDEX_TIMEOUT: Duration = Duration::from_secs(600);
const EMBEDDING_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Passage {
    pub(crate) speaker: String,
    pub(crate) start_ms: u64,
    pub(crate) text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VisualPoint {
    pub(crate) vector: Vec<f32>,
    pub(crate) start_ms: u64,
    pub(crate) source: String,
    pub(crate) source_id: String,
    pub(crate) thumbnail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PointKind {
    #[default]
    Speech,
    Visual,
}

/// Consecutive lines of one speaker, joined until adding the next line would
/// pass 400 characters or 60 s after the passage start. A longer line is split
/// into 400-character chunks with the same start time.
pub(crate) fn passages(lines: &[(u64, &str, &str)]) -> Vec<Passage> {
    let mut passages: Vec<Passage> = Vec::new();
    for &(start_ms, speaker, text) in lines {
        let chars: Vec<char> = text.chars().collect();
        if chars.len() > MAX_PASSAGE_CHARS {
            for chunk in chars.chunks(MAX_PASSAGE_CHARS) {
                passages.push(Passage {
                    speaker: speaker.to_string(),
                    start_ms,
                    text: chunk.iter().collect(),
                });
            }
            continue;
        }
        if let Some(current) = passages.last_mut()
            && current.speaker == speaker
        {
            let chars = current.text.chars().count()
                + LINE_SEPARATOR.chars().count()
                + text.chars().count();
            let duration_ms = start_ms.saturating_sub(current.start_ms);
            if chars <= MAX_PASSAGE_CHARS && duration_ms <= MAX_PASSAGE_MS {
                current.text.push_str(LINE_SEPARATOR);
                current.text.push_str(text);
                continue;
            }
        }
        passages.push(Passage {
            speaker: speaker.to_string(),
            start_ms,
            text: text.to_string(),
        });
    }
    passages
}

fn scopes(room: &str) -> Vec<String> {
    let mut scopes = Vec::new();
    let mut prefix = String::new();
    for (index, segment) in room.split('/').enumerate() {
        if index > 0 {
            prefix.push('/');
        }
        prefix.push_str(segment);
        scopes.push(prefix.clone());
    }
    scopes
}

fn document_text(speaker: &str, text: &str) -> String {
    format!("title: {speaker} | text: {text}")
}

fn query_text(query: &str) -> String {
    format!("task: search result | query: {query}")
}

fn uuid_from_seed(input: &[u8]) -> String {
    let digest = digest::digest(&SHA256, input);
    let hex: String = digest.as_ref()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn point_id(key: &RecordingKey, index: usize) -> String {
    let mut input = Vec::new();
    input.extend_from_slice(key.app().as_bytes());
    input.push(0);
    input.extend_from_slice(key.id().as_bytes());
    input.push(0);
    input.extend_from_slice(&(index as u64).to_le_bytes());
    uuid_from_seed(&input)
}

fn visual_point_id(key: &RecordingKey, source_id: &str, start_ms: u64) -> String {
    let mut input = Vec::new();
    input.extend_from_slice(key.app().as_bytes());
    input.push(0);
    input.extend_from_slice(key.id().as_bytes());
    input.push(0);
    input.extend_from_slice(b"visual");
    input.push(0);
    input.extend_from_slice(source_id.as_bytes());
    input.push(0);
    input.extend_from_slice(&start_ms.to_le_bytes());
    uuid_from_seed(&input)
}

struct Embedder {
    base: Url,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    embedding: Vec<f32>,
}

impl Embedder {
    fn new(base: Url, http: reqwest::Client) -> Self {
        Self { base, http }
    }

    fn base_url(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    async fn token(&self, policy: RetryPolicy) -> Result<Option<String>> {
        if self.base.scheme() != "https" {
            return Ok(None);
        }
        let audience = self.base.origin().ascii_serialization();
        fetch_identity_token(&self.http, &audience, policy)
            .await
            .map(Some)
            .context("cannot get an ID token from the metadata server")
    }

    async fn embed(&self, texts: &[String], policy: RetryPolicy) -> Result<Vec<Vec<f32>>> {
        let token = self.token(policy).await?;
        let mut vectors = Vec::with_capacity(texts.len());
        for batch in texts.chunks(EMBEDDING_BATCH_SIZE) {
            vectors.extend(self.embed_batch(batch, token.as_deref(), policy).await?);
        }
        Ok(vectors)
    }

    async fn warm_up(&self) -> Result<()> {
        let token = self.token(RetryPolicy::NONE).await?;
        let url = format!("{}/health", self.base_url());
        let mut request = self.http.get(&url).timeout(EMBEDDING_TIMEOUT);
        if let Some(token) = token.as_deref() {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("cannot reach the embedding service at {url}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("embedding service answered {status} at {url}");
        }
        Ok(())
    }

    async fn embed_batch(
        &self,
        input: &[String],
        token: Option<&str>,
        policy: RetryPolicy,
    ) -> Result<Vec<Vec<f32>>> {
        let url = format!("{}/v1/embeddings", self.base_url());
        let body = json!({
            "input": input,
            "model": EMBEDDING_MODEL,
        });
        self.request(&url, &body, input.len(), token, policy).await
    }

    /// The embedding server documents one image content object per request, so
    /// images are embedded one request at a time. The ID token is fetched per
    /// request because metadata-server tokens expire after an hour.
    async fn embed_image(&self, jpeg: &[u8], policy: RetryPolicy) -> Result<Vec<f32>> {
        let token = self.token(policy).await?;
        let url = format!("{}/v1/embeddings", self.base_url());
        let image = format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg));
        let body = json!({
            "input": [{
                "content": [{
                    "type": "image_url",
                    "image_url": {"url": image},
                }],
            }],
            "model": EMBEDDING_MODEL,
        });
        self.request(&url, &body, 1, token.as_deref(), policy)
            .await?
            .into_iter()
            .next()
            .context("embedding service returned no image vector")
    }

    async fn request(
        &self,
        url: &str,
        body: &Value,
        input_count: usize,
        token: Option<&str>,
        policy: RetryPolicy,
    ) -> Result<Vec<Vec<f32>>> {
        let mut retry = RetryBudget::new(policy);
        loop {
            let mut request = self.http.post(url).json(body).timeout(EMBEDDING_TIMEOUT);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    if retryable(&error) && wait_to_retry(&mut retry, &error).await {
                        continue;
                    }
                    return Err(error)
                        .with_context(|| format!("cannot reach the embedding service at {url}"));
                }
            };
            let status = response.status();
            if status.is_success() {
                let bytes = match response.bytes().await {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        if wait_to_retry(&mut retry, &error).await {
                            continue;
                        }
                        return Err(error).with_context(|| {
                            format!("cannot read the embedding response from {url}")
                        });
                    }
                };
                let body: EmbeddingResponse = serde_json::from_slice(&bytes)
                    .with_context(|| format!("embedding service answered invalid JSON at {url}"))?;
                ensure!(
                    body.data.len() == input_count,
                    "embedding service returned {} vectors for {} inputs",
                    body.data.len(),
                    input_count
                );
                let mut vectors = Vec::with_capacity(body.data.len());
                for item in body.data {
                    ensure!(
                        item.embedding.len() == EMBEDDING_DIMENSIONS,
                        "embedding has {} dimensions, expected {EMBEDDING_DIMENSIONS}",
                        item.embedding.len()
                    );
                    vectors.push(item.embedding);
                }
                return Ok(vectors);
            }
            let retry_after = retry_after_seconds(&response);
            let body = response.text().await.unwrap_or_default();
            if !matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            ) {
                bail!("embedding service answered {status} at {url}: {body}");
            }
            let Some((attempt, delay)) = retry.next(retry_after) else {
                bail!("embedding service answered {status} at {url}: {body}");
            };
            tracing::warn!(
                http_status = status.as_u16(),
                retry_delay_ms = delay_ms(delay),
                attempt,
                "retrying the embedding request"
            );
            tokio::time::sleep(delay).await;
        }
    }
}

async fn wait_to_retry(retry: &mut RetryBudget, error: &reqwest::Error) -> bool {
    let Some((attempt, delay)) = retry.next(None) else {
        return false;
    };
    tracing::warn!(
        error = %format!("{error:#}"),
        retry_delay_ms = delay_ms(delay),
        attempt,
        "retrying the embedding request"
    );
    tokio::time::sleep(delay).await;
    true
}

pub(crate) struct SearchIndex {
    qdrant: Url,
    collection: String,
    api_key: Option<String>,
    embedder: Embedder,
    http: reqwest::Client,
    indexes_ensured: AtomicBool,
    retry: RetryPolicy,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct RecordingHits {
    pub(crate) recording_id: String,
    pub(crate) room: String,
    pub(crate) recorded_at: u64,
    pub(crate) score: f32,
    pub(crate) passages: Vec<PassageHit>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PassageHit {
    pub(crate) kind: PointKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) speaker: Option<String>,
    pub(crate) start_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thumbnail: Option<String>,
    pub(crate) score: f32,
}

#[derive(Deserialize)]
struct GroupsResponse {
    result: GroupsResult,
}

#[derive(Deserialize)]
struct GroupsResult {
    #[serde(default)]
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    hits: Vec<ScoredPoint>,
}

#[derive(Deserialize)]
struct ScoredPoint {
    score: f32,
    payload: Payload,
}

#[derive(Deserialize)]
struct Payload {
    recording_id: String,
    room: String,
    recorded_at: u64,
    #[serde(default)]
    kind: PointKind,
    speaker: Option<String>,
    start_ms: u64,
    text: Option<String>,
    source: Option<String>,
    thumbnail: Option<String>,
}

impl SearchIndex {
    pub(crate) fn new(qdrant: Url, embedding_url: Url, api_key: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            qdrant,
            collection: COLLECTION.to_string(),
            api_key,
            embedder: Embedder::new(embedding_url, http.clone()),
            http,
            indexes_ensured: AtomicBool::new(false),
            retry: RetryPolicy::STANDARD,
        })
    }

    #[cfg(test)]
    fn with_retry(
        qdrant: Url,
        embedding_url: Url,
        api_key: Option<String>,
        retry: RetryPolicy,
    ) -> Result<Self> {
        let mut index = Self::new(qdrant, embedding_url, api_key)?;
        index.retry = retry;
        Ok(index)
    }

    /// Both URLs enable the index, neither disables it, and one alone is a
    /// startup error.
    pub(crate) fn from_args(args: &SearchArgs) -> Result<Option<Self>> {
        match (&args.search_qdrant_url, &args.search_embedding_url) {
            (Some(qdrant), Some(embedding)) => Ok(Some(Self::new(
                qdrant.clone(),
                embedding.clone(),
                args.search_qdrant_api_key.clone(),
            )?)),
            (None, None) => Ok(None),
            _ => bail!("--search-qdrant-url and --search-embedding-url must be set together"),
        }
    }

    pub(crate) async fn embed_images(&self, images: &[Vec<u8>]) -> Result<Vec<Vec<f32>>> {
        let mut vectors = Vec::with_capacity(images.len());
        for image in images {
            vectors.push(self.embedder.embed_image(image, self.retry).await?);
        }
        Ok(vectors)
    }

    fn collection_url(&self) -> String {
        format!(
            "{}/collections/{}",
            self.qdrant.as_str().trim_end_matches('/'),
            self.collection
        )
    }

    async fn qdrant_request(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response> {
        let mut request = self.http.request(method, url);
        if let Some(key) = &self.api_key {
            request = request.header("api-key", key);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        request
            .send()
            .await
            .with_context(|| format!("cannot reach Qdrant at {url}"))
    }

    /// Creates the collection when missing, and creates the payload indexes
    /// when the collection was just created, a concurrent create won (409), or
    /// this is the first call in the process. Index creation is idempotent.
    async fn ensure_collection(&self) -> Result<()> {
        let url = self.collection_url();
        let response = self.qdrant_request(Method::GET, &url, None).await?;
        let created = match response.status() {
            StatusCode::OK => false,
            StatusCode::NOT_FOUND => {
                let body = json!({
                    "vectors": {"size": EMBEDDING_DIMENSIONS, "distance": "Cosine"},
                    "quantization_config": {"scalar": {"type": "int8"}},
                });
                self.create_collection(&url, &body).await?;
                true
            }
            status => {
                let body = response.text().await.unwrap_or_default();
                bail!("Qdrant answered {status} at {url}: {body}");
            }
        };
        if created || !self.indexes_ensured.load(Ordering::Acquire) {
            for (field, schema) in [
                ("app", json!({"type": "keyword", "is_tenant": true})),
                ("recording_id", json!("keyword")),
                ("scopes", json!("keyword")),
                ("recorded_at", json!("integer")),
                ("kind", json!("keyword")),
            ] {
                let body = json!({"field_name": field, "field_schema": schema});
                self.send_json(
                    Method::PUT,
                    &format!("{url}/index"),
                    &body,
                    "create payload index",
                )
                .await?;
            }
            self.indexes_ensured.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Creates the collection, treating a concurrent creation (409) as success.
    async fn create_collection(&self, url: &str, body: &Value) -> Result<()> {
        let response = self.qdrant_request(Method::PUT, url, Some(body)).await?;
        let status = response.status();
        if status.is_success() || status == StatusCode::CONFLICT {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        bail!("cannot create collection: Qdrant answered {status} at {url}: {body}");
    }

    async fn send_json(&self, method: Method, url: &str, body: &Value, action: &str) -> Result<()> {
        let response = self.qdrant_request(method, url, Some(body)).await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("cannot {action}: Qdrant answered {status} at {url}: {body}");
        }
        Ok(())
    }

    /// Embeds the passages, upserts them under deterministic point IDs, then
    /// deletes the recording's other speech points (`wait=true`). Running it
    /// twice converges.
    pub(crate) async fn replace(
        &self,
        key: &RecordingKey,
        room: &str,
        recorded_at_ms: u64,
        passages: &[Passage],
    ) -> Result<()> {
        let texts: Vec<String> = passages
            .iter()
            .map(|passage| document_text(&passage.speaker, &passage.text))
            .collect();
        let vectors = if passages.is_empty() {
            Vec::new()
        } else {
            self.embedder.embed(&texts, self.retry).await?
        };
        self.ensure_collection().await?;
        let ids: Vec<String> = (0..passages.len())
            .map(|index| point_id(key, index))
            .collect();
        if !passages.is_empty() {
            let scopes = scopes(room);
            let points: Vec<Value> = passages
                .iter()
                .zip(vectors)
                .zip(&ids)
                .map(|((passage, vector), id)| {
                    json!({
                        "id": id,
                        "vector": vector,
                        "payload": {
                            "app": key.app(),
                            "recording_id": key.id(),
                            "room": room,
                            "scopes": scopes.clone(),
                            "kind": PointKind::Speech,
                            "speaker": &passage.speaker,
                            "start_ms": passage.start_ms,
                            "text": &passage.text,
                            "recorded_at": recorded_at_ms,
                        },
                    })
                })
                .collect();
            self.upsert_points(&points).await?;
        }
        self.delete_recording(key, &ids).await
    }

    async fn upsert_points(&self, points: &[Value]) -> Result<()> {
        let url = format!("{}/points?wait=true", self.collection_url());
        for chunk in points.chunks(UPSERT_BATCH_SIZE) {
            self.send_json(
                Method::PUT,
                &url,
                &json!({"points": chunk}),
                "upsert points",
            )
            .await?;
        }
        Ok(())
    }

    /// Upserts the embedded visual points under deterministic point IDs
    /// (`wait=true`) and returns those IDs. The caller deletes stale points
    /// after every source has been upserted, so a failed run keeps the points
    /// already upserted, deletes nothing, and leaves the failing source's
    /// already-written frames in the store (a rerun overwrites them).
    pub(crate) async fn upsert_visual(
        &self,
        key: &RecordingKey,
        room: &str,
        recorded_at_ms: u64,
        points: &[VisualPoint],
    ) -> Result<Vec<String>> {
        self.ensure_collection().await?;
        let ids: Vec<String> = points
            .iter()
            .map(|point| visual_point_id(key, &point.source_id, point.start_ms))
            .collect();
        if points.is_empty() {
            return Ok(ids);
        }
        let scopes = scopes(room);
        let body_points: Vec<Value> = points
            .iter()
            .zip(&ids)
            .map(|(point, id)| {
                json!({
                    "id": id,
                    "vector": point.vector,
                    "payload": {
                        "app": key.app(),
                        "recording_id": key.id(),
                        "room": room,
                        "scopes": scopes.clone(),
                        "kind": PointKind::Visual,
                        "source": &point.source,
                        "start_ms": point.start_ms,
                        "thumbnail": &point.thumbnail,
                        "recorded_at": recorded_at_ms,
                    },
                })
            })
            .collect();
        self.upsert_points(&body_points).await?;
        Ok(ids)
    }

    /// Deletes the recording's visual points whose IDs are not in `keep`.
    pub(crate) async fn delete_stale_visual(
        &self,
        key: &RecordingKey,
        keep: &[String],
    ) -> Result<()> {
        self.ensure_collection().await?;
        let must = json!([
            {"key": "app", "match": {"value": key.app()}},
            {"key": "recording_id", "match": {"value": key.id()}},
            {"key": "kind", "match": {"value": PointKind::Visual}},
        ]);
        let mut filter = json!({"must": must});
        if !keep.is_empty() {
            filter["must_not"] = json!([{"has_id": keep}]);
        }
        self.delete_points(filter).await
    }

    async fn delete_recording(&self, key: &RecordingKey, keep: &[String]) -> Result<()> {
        let must = json!([
            {"key": "app", "match": {"value": key.app()}},
            {"key": "recording_id", "match": {"value": key.id()}},
        ]);
        let mut must_not = Vec::new();
        if !keep.is_empty() {
            must_not.push(json!({"has_id": keep}));
        }
        must_not.push(json!({"key": "kind", "match": {"value": PointKind::Visual}}));
        self.delete_points(json!({"must": must, "must_not": must_not}))
            .await
    }

    async fn delete_points(&self, filter: Value) -> Result<()> {
        let url = format!("{}/points/delete?wait=true", self.collection_url());
        let body = json!({"filter": filter});
        self.send_json(Method::POST, &url, &body, "delete points")
            .await
    }

    /// Starts the embedding server, when it scales to zero, and waits until
    /// it answers its health check.
    pub(crate) async fn warm_up(&self) -> Result<()> {
        self.embedder.warm_up().await
    }

    /// Searches `app`'s passages with `scopes` limited to `scope` when given,
    /// grouped by recording and ordered by score.
    pub(crate) async fn search(
        &self,
        app: &str,
        scope: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RecordingHits>> {
        let vector = self
            .embedder
            .embed(&[query_text(query)], RetryPolicy::NONE)
            .await?
            .into_iter()
            .next()
            .context("embedding service returned no query vector")?;
        let mut must = vec![json!({"key": "app", "match": {"value": app}})];
        if let Some(scope) = scope {
            must.push(json!({"key": "scopes", "match": {"value": scope}}));
        }
        let body = json!({
            "query": vector,
            "group_by": "recording_id",
            "limit": limit,
            "group_size": SEARCH_GROUP_SIZE,
            "with_payload": true,
            "filter": {"must": must},
        });
        let url = format!("{}/points/query/groups", self.collection_url());
        let response = self.qdrant_request(Method::POST, &url, Some(&body)).await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("Qdrant answered {status} at {url}: {body}");
        }
        let response: GroupsResponse = response
            .json()
            .await
            .with_context(|| format!("Qdrant answered invalid JSON at {url}"))?;
        let mut hits: Vec<RecordingHits> = response
            .result
            .groups
            .into_iter()
            .filter_map(|group| {
                let mut metadata = None;
                let mut passages = Vec::with_capacity(group.hits.len());
                for point in group.hits {
                    let payload = point.payload;
                    if metadata.is_none() {
                        metadata = Some((payload.recording_id, payload.room, payload.recorded_at));
                    }
                    passages.push(PassageHit {
                        kind: payload.kind,
                        speaker: payload.speaker,
                        start_ms: payload.start_ms,
                        text: payload.text,
                        source: payload.source,
                        thumbnail: payload.thumbnail,
                        score: point.score,
                    });
                }
                let (recording_id, room, recorded_at) = metadata?;
                passages.sort_by(|a, b| b.score.total_cmp(&a.score));
                let score = passages.first()?.score;
                Some(RecordingHits {
                    recording_id,
                    room,
                    recorded_at,
                    score,
                    passages,
                })
            })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        Ok(hits)
    }

    /// Deletes passages recorded before `before_ms`. A missing collection is
    /// not an error.
    pub(crate) async fn forget_before(&self, before_ms: u64) -> Result<()> {
        let url = format!("{}/points/delete?wait=true", self.collection_url());
        let body = json!({
            "filter": {
                "must": [{"key": "recorded_at", "range": {"lt": before_ms}}],
            },
        });
        let response = self.qdrant_request(Method::POST, &url, Some(&body)).await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND || status.is_success() {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        bail!("cannot delete expired points: Qdrant answered {status} at {url}: {body}")
    }
}

fn lines(records: &[(u64, Value)]) -> Vec<(u64, &str, &str)> {
    records
        .iter()
        .filter_map(|(m, record)| {
            let text = record["data"]["text"].as_str()?;
            if text.trim().is_empty() {
                return None;
            }
            Some((*m, record["data"]["speaker"].as_str()?, text))
        })
        .collect()
}

fn indexable(state: &RoomRecord) -> bool {
    state.state == RoomState::Finished
}

enum IndexableState {
    Finished(RoomRecord),
    Missing,
    Unfinished,
}

async fn read_indexable_state(
    store: &RecordingStore,
    key: &RecordingKey,
) -> Result<IndexableState> {
    match store.read_state(key).await? {
        None => Ok(IndexableState::Missing),
        Some(state) if indexable(&state) => Ok(IndexableState::Finished(state)),
        Some(_) => Ok(IndexableState::Unfinished),
    }
}

/// Whether indexing wrote the recording's data or skipped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexOutcome {
    Indexed,
    Skipped,
}

/// Indexes a finished recording's transcript passages. The room comes from the
/// stored recording state, and `recorded_at` from the manifest's `started_at_ms`
/// for MoQ or `transcript.origin_unix_us / 1000` for MP4. An MP4 recording with
/// no transcript yet or an empty MoQ room returns `IndexOutcome::Skipped`.
pub(crate) async fn index_recording(
    store: &RecordingStore,
    key: &RecordingKey,
    state: &RoomRecord,
    search: &SearchIndex,
) -> Result<IndexOutcome> {
    let (records, recorded_at_ms) = match state.format {
        RecordingFormat::Moq => {
            let Some(recording) =
                StoredRecording::open_if_any(store, key, &state.namespace_prefix).await?
            else {
                tracing::debug!(recording_id = %key.id(), "recording has no media");
                return Ok(IndexOutcome::Skipped);
            };
            let records = transcript::records(&recording).await?;
            (records, recording.started_at_ms)
        }
        RecordingFormat::Mp4 => {
            let Some(transcript) = store.read_transcript(key).await? else {
                tracing::debug!(recording_id = %key.id(), "recording has no transcript yet");
                return Ok(IndexOutcome::Skipped);
            };
            let records = transcript::records_from_transcript(&transcript, &state.namespace_prefix);
            (records, transcript.origin_unix_us / 1000)
        }
    };
    let lines = lines(&records);
    let passages = passages(&lines);
    search
        .replace(key, &state.namespace_prefix, recorded_at_ms, &passages)
        .await?;
    tracing::info!(
        recording_id = %key.id(),
        passage_count = passages.len(),
        "recording indexed for search"
    );
    Ok(IndexOutcome::Indexed)
}

/// Indexes a finished recording when search is configured, logging a
/// failure or timeout at `ERROR` instead of returning it.
pub(crate) async fn index_if_configured(
    store: &RecordingStore,
    key: &RecordingKey,
    search: Option<&SearchIndex>,
) {
    let Some(search) = search else {
        return;
    };
    let state = match read_indexable_state(store, key).await {
        Ok(IndexableState::Finished(state)) => state,
        Ok(IndexableState::Missing) => {
            tracing::error!(
                recording_id = %key.id(),
                error = "recording has no state",
                "search indexing failed"
            );
            return;
        }
        Ok(IndexableState::Unfinished) => return,
        Err(error) => {
            tracing::error!(
                recording_id = %key.id(),
                error = %format!("{error:#}"),
                "search indexing failed"
            );
            return;
        }
    };
    let error = match tokio::time::timeout(INDEX_TIMEOUT, async {
        let had_transcript = store.read_transcript(key).await?.is_some();
        index_recording(store, key, &state, search).await?;
        if !had_transcript && store.read_transcript(key).await?.is_some() {
            index_recording(store, key, &state, search).await?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    {
        Ok(Ok(_)) => None,
        Ok(Err(error)) => Some(format!("{error:#}")),
        Err(_) => Some(format!(
            "search indexing timed out after {} seconds",
            INDEX_TIMEOUT.as_secs()
        )),
    };
    if let Some(error) = error {
        tracing::error!(recording_id = %key.id(), error = %error, "search indexing failed");
    }
}

#[derive(Clone, Copy)]
pub(crate) enum BackfillKind {
    Speech,
    Visual,
}

impl BackfillKind {
    fn failure(self) -> &'static str {
        match self {
            Self::Speech => "search indexing failed",
            Self::Visual => "visual index failed",
        }
    }

    fn warn_failed(self, key: &RecordingKey, error: &anyhow::Error) {
        match self {
            Self::Speech => tracing::warn!(
                recording_id = %key.id(),
                error = format!("{error:#}"),
                "search indexing failed"
            ),
            Self::Visual => tracing::warn!(
                recording_id = %key.id(),
                error = format!("{error:#}"),
                "visual index failed"
            ),
        }
    }

    fn log_finished(self, indexed: usize, skipped: usize, failed: usize) {
        match self {
            Self::Speech => tracing::info!(
                indexed_count = indexed,
                skipped_count = skipped,
                failed_count = failed,
                "search backfill finished"
            ),
            Self::Visual => tracing::info!(
                indexed_count = indexed,
                skipped_count = skipped,
                failed_count = failed,
                "recording visual index backfill finished"
            ),
        }
    }

    fn id_skipped(self, id: &str) -> Result<()> {
        match self {
            Self::Speech => bail!("recording {id} has no transcript yet"),
            Self::Visual => Ok(()),
        }
    }
}

pub(crate) async fn backfill<F>(
    target: &IndexTarget,
    search: &SearchArgs,
    kind: BackfillKind,
    index: F,
) -> Result<()>
where
    F: AsyncFn(&RecordingStore, &RecordingKey, &RoomRecord, &SearchIndex) -> Result<IndexOutcome>,
{
    let search = SearchIndex::from_args(search)?
        .context("--search-qdrant-url and --search-embedding-url are required for indexing")?;
    ensure!(!target.app.is_empty(), "--app must not be empty");
    let store = RecordingStore::open(&target.store)?;
    match (&target.id, target.all) {
        (Some(id), false) => {
            let key =
                RecordingKey::new(&target.app, id).context("--app and --id must not be empty")?;
            let state = match read_indexable_state(&store, &key).await? {
                IndexableState::Finished(state) => state,
                IndexableState::Missing => bail!("recording {id} has no state"),
                IndexableState::Unfinished => bail!("recording {id} is not finished"),
            };
            match index(&store, &key, &state, &search).await? {
                IndexOutcome::Indexed => Ok(()),
                IndexOutcome::Skipped => kind.id_skipped(id),
            }
        }
        (None, true) => {
            let mut indexed = 0usize;
            let mut skipped = 0usize;
            let mut failed = 0usize;
            for key in store.app_recordings(&target.app).await? {
                let state = match read_indexable_state(&store, &key).await {
                    Ok(IndexableState::Finished(state)) => state,
                    Ok(IndexableState::Missing | IndexableState::Unfinished) => {
                        skipped += 1;
                        continue;
                    }
                    Err(error) => {
                        kind.warn_failed(&key, &error);
                        failed += 1;
                        continue;
                    }
                };
                match index(&store, &key, &state, &search).await {
                    Ok(IndexOutcome::Indexed) => indexed += 1,
                    Ok(IndexOutcome::Skipped) => skipped += 1,
                    Err(error) => {
                        kind.warn_failed(&key, &error);
                        failed += 1;
                    }
                }
            }
            kind.log_finished(indexed, skipped, failed);
            ensure!(failed == 0, "{} for {failed} recording(s)", kind.failure());
            Ok(())
        }
        _ => bail!("give either --id <id> or --all"),
    }
}

pub(crate) async fn run(args: IndexArgs) -> Result<()> {
    backfill(
        &args.target,
        &args.search,
        BackfillKind::Speech,
        index_recording,
    )
    .await
}

#[cfg(test)]
mod tests {
    use auth_token::{Claims, SignedToken};
    use proptest::prelude::*;

    use super::*;
    use crate::{
        api_auth::{SearchScope, Viewer},
        room_state::RoomRecord,
        test_support::{
            FakeSearchServer, Recorded, fake_search_server, fake_search_server_with,
            missing_collection_server, room_record, room_record_key, search_index, stored_object,
            stored_room,
        },
    };

    fn index(server: &FakeSearchServer) -> SearchIndex {
        SearchIndex::new(
            Url::parse(&server.url).unwrap(),
            Url::parse(&server.url).unwrap(),
            Some("testkey".to_string()),
        )
        .unwrap()
    }

    fn fast_retry() -> RetryPolicy {
        RetryPolicy {
            initial_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
            max_elapsed: Duration::from_millis(100),
        }
    }

    fn index_with_retry(server: &FakeSearchServer, retry: RetryPolicy) -> SearchIndex {
        SearchIndex::with_retry(
            Url::parse(&server.url).unwrap(),
            Url::parse(&server.url).unwrap(),
            Some("testkey".to_string()),
            retry,
        )
        .unwrap()
    }

    fn sample_passages() -> Vec<Passage> {
        vec![
            Passage {
                speaker: "alice".to_string(),
                start_ms: 1_000,
                text: "hello".to_string(),
            },
            Passage {
                speaker: "bob".to_string(),
                start_ms: 2_000,
                text: "こんにちは".to_string(),
            },
        ]
    }

    #[test]
    fn scopes_are_every_ancestor_of_the_room() {
        // Act / Assert
        assert_eq!(scopes("app/rooms/r1"), ["app", "app/rooms", "app/rooms/r1"]);
        assert_eq!(scopes("app"), ["app"]);
        assert_eq!(scopes("app//x"), ["app", "app/", "app//x"]);
        assert_eq!(scopes("app/room/"), ["app", "app/room", "app/room/"]);
    }

    #[test]
    fn speech_point_ids_are_unchanged() {
        // Arrange
        let key = RecordingKey::new("app", "rec-1").unwrap();

        // Act
        let speech = point_id(&key, 0);

        // Assert: speech ids hash app, recording id and index only
        assert_eq!(speech, "d68cb4cb-fd84-1c0c-cb11-e313e9998305");
    }

    fn viewer_token(app_id: &str, is_relay: bool, subscribe: Option<&str>) -> Viewer {
        Viewer::Token(Box::new(SignedToken {
            app_id: app_id.to_string(),
            is_relay,
            claims: Claims {
                app_id: app_id.to_string(),
                publish: None,
                subscribe: subscribe.map(str::to_string),
                bots: None,
                calls: None,
                iat: None,
                exp: None,
                relay_id: None,
            },
        }))
    }

    fn room_tail_element() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            2 => Just("site"),
            2 => Just("room"),
            2 => Just("room2"),
            1 => Just("x"),
        ]
    }

    fn token_shapes() -> impl Strategy<Value = Viewer> {
        prop_oneof![
            Just(Viewer::Anyone),
            Just(viewer_token("app", false, Some(""))),
            Just(viewer_token("app", false, Some("site/room"))),
            Just(viewer_token("app", false, None)),
            Just(viewer_token("app", true, Some("site/room"))),
            Just(viewer_token("other", false, Some("site/room"))),
        ]
    }

    fn rooms() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => (
                prop_oneof![Just("app"), Just("other")],
                prop_oneof![Just("site"), Just("room")],
                room_tail_element(),
                prop::collection::vec(room_tail_element(), 0..=1),
            )
                .prop_map(|(app, before, after, mut rest)| {
                    let mut elements = vec![app, before, "", after];
                    elements.append(&mut rest);
                    elements.join("/")
                }),
            2 => prop::collection::vec(room_tail_element(), 0..=3).prop_map(|mut elements| {
                elements.insert(0, "app");
                elements.push("");
                elements.join("/")
            }),
            1 => prop::collection::vec(room_tail_element(), 1..=3).prop_map(|mut elements| {
                elements.insert(0, "");
                elements.insert(1, "app");
                elements.join("/")
            }),
        ]
    }

    proptest! {
        #[test]
        fn search_scope_matches_may_view_for_rooms_with_empty_elements(
            viewer in token_shapes(),
            room in rooms(),
        ) {
            // Arrange
            let may_view = viewer.may_view(&room);

            // Act
            let scoped = match viewer.search_scope() {
                SearchScope::Everything => true,
                SearchScope::Prefix(prefix) => scopes(&room).contains(&prefix),
                SearchScope::Nothing => false,
            };

            // Assert
            prop_assert_eq!(scoped, may_view, "room = {:?}", room);
        }
    }

    #[test]
    fn joins_consecutive_lines_of_one_speaker_and_splits_on_a_speaker_change() {
        // Arrange
        let lines = [
            (0, "alice", "hello"),
            (1_000, "alice", "world"),
            (2_000, "bob", "hi"),
        ];

        // Act
        let result = passages(&lines);

        // Assert
        assert_eq!(
            result,
            [
                Passage {
                    speaker: "alice".to_string(),
                    start_ms: 0,
                    text: "hello\nworld".to_string(),
                },
                Passage {
                    speaker: "bob".to_string(),
                    start_ms: 2_000,
                    text: "hi".to_string(),
                },
            ]
        );
    }

    #[test]
    fn starts_a_new_passage_when_the_next_line_would_pass_400_characters() {
        // Arrange: 200 + 1 + 199 = 400 characters joins, and the next line would make 402
        let first = "a".repeat(200);
        let second = "b".repeat(199);
        let third = "c".to_string();
        let lines = [
            (0, "alice", first.as_str()),
            (1, "alice", second.as_str()),
            (2, "alice", third.as_str()),
        ];

        // Act
        let result = passages(&lines);

        // Assert
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].text.chars().count(), 400);
        assert_eq!(result[1].text, "c");
        assert_eq!(result[1].start_ms, 2);
    }

    #[test]
    fn starts_a_new_passage_when_the_next_line_would_pass_60_seconds() {
        // Arrange: 60 s after the passage start joins, and 60.001 s splits
        let lines = [
            (0, "alice", "a"),
            (60_000, "alice", "b"),
            (60_001, "alice", "c"),
        ];

        // Act
        let result = passages(&lines);

        // Assert
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].text, "a\nb");
        assert_eq!(result[1].start_ms, 60_001);
        assert_eq!(result[1].text, "c");
    }

    #[test]
    fn splits_a_long_line_into_400_character_chunks_with_the_same_start_ms() {
        // Arrange
        let long = "あ".repeat(401);
        let lines = [(0, "alice", long.as_str()), (1_000, "bob", "next")];

        // Act
        let result = passages(&lines);

        // Assert
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].speaker, "alice");
        assert_eq!(result[0].start_ms, 0);
        assert_eq!(result[0].text, "あ".repeat(400));
        assert_eq!(result[1].speaker, "alice");
        assert_eq!(result[1].start_ms, 0);
        assert_eq!(result[1].text, "あ");
        assert_eq!(result[2].text, "next");
        assert_eq!(result[2].start_ms, 1_000);
    }

    #[test]
    fn no_lines_make_no_passages() {
        // Act / Assert
        assert!(passages(&[]).is_empty());
    }

    #[test]
    fn search_args_require_both_urls_or_neither() {
        // Arrange
        let url = Url::parse("http://127.0.0.1:6333").unwrap();
        let neither = SearchArgs {
            search_qdrant_url: None,
            search_embedding_url: None,
            search_qdrant_api_key: None,
        };
        let only_one = SearchArgs {
            search_qdrant_url: Some(url.clone()),
            search_embedding_url: None,
            search_qdrant_api_key: None,
        };
        let both = SearchArgs {
            search_qdrant_url: Some(url.clone()),
            search_embedding_url: Some(url),
            search_qdrant_api_key: Some("key".to_string()),
        };

        // Act / Assert
        assert!(SearchIndex::from_args(&neither).unwrap().is_none());
        assert!(SearchIndex::from_args(&only_one).is_err());
        assert!(SearchIndex::from_args(&both).unwrap().is_some());
    }

    #[test]
    fn indexable_requires_a_finished_recording() {
        // Arrange
        let finished_moq = RoomRecord {
            format: RecordingFormat::Moq,
            ..room_record(RoomState::Finished)
        };
        let recording_moq = RoomRecord {
            format: RecordingFormat::Moq,
            ..room_record(RoomState::Recording)
        };
        let finished_mp4 = RoomRecord {
            format: RecordingFormat::Mp4,
            ..room_record(RoomState::Finished)
        };

        // Act
        let results = [
            indexable(&finished_moq),
            indexable(&recording_moq),
            indexable(&finished_mp4),
        ];

        // Assert
        assert_eq!(results, [true, false, true]);
    }

    #[tokio::test]
    async fn an_mp4_recording_without_a_transcript_sends_no_request() {
        // Arrange: a finished MP4 recording with no transcript.json
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);
        let store = RecordingStore::open(&Url::parse("memory:///").unwrap()).unwrap();
        let state = room_record(RoomState::Finished);
        store.write_state(&state).await.unwrap();
        let key = room_record_key();

        // Act
        let outcome = index_recording(&store, &key, &state, &search)
            .await
            .unwrap();

        // Assert
        assert_eq!(outcome, IndexOutcome::Skipped);
        assert!(server.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn index_id_fails_for_an_mp4_recording_without_a_transcript() {
        // Arrange: a finished MP4 recording with no transcript.json
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let root = crate::test_support::scratch_dir();
        let store_url = Url::from_directory_path(&root).unwrap();
        RecordingStore::open(&store_url)
            .unwrap()
            .write_state(&room_record(RoomState::Finished))
            .await
            .unwrap();
        let args = IndexArgs {
            target: IndexTarget {
                app: "anon".to_string(),
                id: Some("id".to_string()),
                all: false,
                store: store_url,
            },
            search: SearchArgs {
                search_qdrant_url: Some(Url::parse(&server.url).unwrap()),
                search_embedding_url: Some(Url::parse(&server.url).unwrap()),
                search_qdrant_api_key: None,
            },
        };

        // Act
        let error = run(args).await.unwrap_err();

        // Assert: the command fails instead of skipping quietly, and sends no request
        assert_eq!(error.to_string(), "recording id has no transcript yet");
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn replace_creates_the_collection_and_payload_indexes_when_missing() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-1").unwrap();
        let passages = sample_passages();

        // Act
        index
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();

        // Assert: the collection is created only when missing, with payload indexes
        let requests = server.requests.lock().unwrap().clone();
        let collection = format!("/collections/{COLLECTION}");
        let created: Vec<&Recorded> = requests
            .iter()
            .filter(|request| request.method == "PUT" && request.uri == collection)
            .collect();
        assert_eq!(created.len(), 1);
        assert_eq!(
            created[0].body["vectors"],
            json!({"size": 768, "distance": "Cosine"})
        );
        assert_eq!(
            created[0].body["quantization_config"],
            json!({"scalar": {"type": "int8"}})
        );
        let payload_indexes: Vec<&Recorded> = requests
            .iter()
            .filter(|request| request.uri == format!("{collection}/index"))
            .collect();
        let fields: Vec<&str> = payload_indexes
            .iter()
            .filter_map(|request| request.body["field_name"].as_str())
            .collect();
        for field in ["app", "recording_id", "scopes", "recorded_at", "kind"] {
            assert!(fields.contains(&field), "{field}");
        }
        let app_index = payload_indexes
            .iter()
            .find(|request| request.body["field_name"] == "app")
            .unwrap();
        assert_eq!(
            app_index.body["field_schema"],
            json!({"type": "keyword", "is_tenant": true})
        );
        let kind_index = payload_indexes
            .iter()
            .find(|request| request.body["field_name"] == "kind")
            .unwrap();
        assert_eq!(kind_index.body["field_schema"], json!("keyword"));
    }

    #[tokio::test]
    async fn replace_embeds_first_then_upserts_and_deletes_old_points() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-1").unwrap();
        let passages = sample_passages();

        // Act
        index
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();

        // Assert: the embedding request carries the document prompts without auth for http
        let requests = server.requests.lock().unwrap().clone();
        let collection = format!("/collections/{COLLECTION}");
        let embeddings: Vec<&Recorded> = requests
            .iter()
            .filter(|request| request.uri == "/v1/embeddings")
            .collect();
        assert_eq!(embeddings.len(), 1);
        assert_eq!(embeddings[0].body["model"], "embeddinggemma-2");
        assert_eq!(
            embeddings[0].body["input"],
            json!([
                "title: alice | text: hello",
                "title: bob | text: こんにちは"
            ])
        );
        assert_eq!(embeddings[0].authorization, None);

        // Assert: embedding happens before any Qdrant request, and upsert before delete
        let embedding_at = requests
            .iter()
            .position(|request| request.uri == "/v1/embeddings")
            .unwrap();
        let first_qdrant_at = requests
            .iter()
            .position(|request| request.uri.starts_with("/collections/"))
            .unwrap();
        let upsert_uri = format!("{collection}/points?wait=true");
        let upsert_at = requests
            .iter()
            .position(|request| request.method == "PUT" && request.uri == upsert_uri)
            .unwrap();
        let delete_uri = format!("{collection}/points/delete?wait=true");
        let delete_at = requests
            .iter()
            .position(|request| request.method == "POST" && request.uri == delete_uri)
            .unwrap();
        assert!(embedding_at < first_qdrant_at);
        assert!(upsert_at < delete_at);

        // Assert: delete keeps the new point IDs and filters by app and recording_id
        let delete = &requests[delete_at];
        let must = delete.body["filter"]["must"].as_array().unwrap();
        assert!(
            must.iter()
                .any(|clause| { clause["key"] == "app" && clause["match"]["value"] == "app" })
        );
        assert!(must.iter().any(|clause| {
            clause["key"] == "recording_id" && clause["match"]["value"] == "rec-1"
        }));

        // Assert: payloads, scopes and vectors
        let upsert = &requests[upsert_at];
        let points = upsert.body["points"].as_array().unwrap();
        assert_eq!(points.len(), 2);
        let new_ids: Vec<&Value> = points.iter().map(|point| &point["id"]).collect();
        assert_eq!(
            delete.body["filter"]["must_not"],
            json!([
                {"has_id": new_ids},
                {"key": "kind", "match": {"value": "visual"}},
            ])
        );
        assert_eq!(
            points[0]["payload"],
            json!({
                "app": "app",
                "recording_id": "rec-1",
                "room": "app/rooms/r1",
                "scopes": ["app", "app/rooms", "app/rooms/r1"],
                "kind": "speech",
                "speaker": "alice",
                "start_ms": 1_000,
                "text": "hello",
                "recorded_at": 1_700_000_000_000_u64,
            })
        );
        assert_eq!(points[1]["payload"]["speaker"], "bob");
        assert_eq!(points[1]["payload"]["text"], "こんにちは");
        assert_eq!(points[0]["vector"].as_array().unwrap().len(), 768);
        assert_ne!(points[0]["id"], points[1]["id"]);
    }

    fn sample_visual_points() -> Vec<VisualPoint> {
        vec![
            VisualPoint {
                vector: vec![0.5; EMBEDDING_DIMENSIONS],
                start_ms: 1_000,
                source: "app/room/alice/camera".to_string(),
                source_id: "app/room/recordings/rec-1/alice/camera/0/video".to_string(),
                thumbnail: "1000-app_room_alice_camera.jpg".to_string(),
            },
            VisualPoint {
                vector: vec![0.25; EMBEDDING_DIMENSIONS],
                start_ms: 2_000,
                source: "app/room/alice/screen_share".to_string(),
                source_id: "app/room/recordings/rec-1/alice/screen_share/0/video".to_string(),
                thumbnail: "2000-app_room_alice_screen_share.jpg".to_string(),
            },
        ]
    }

    #[tokio::test]
    async fn upsert_and_delete_stale_visual_write_visual_payloads_and_keep_their_ids() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-1").unwrap();
        let points = sample_visual_points();

        // Act
        let ids = index
            .upsert_visual(&key, "app/rooms/r1", 1_700_000_000_000, &points)
            .await
            .unwrap();
        index.delete_stale_visual(&key, &ids).await.unwrap();

        // Assert: no embedding request, returned ids match, upsert then delete scoped to kind=visual
        let requests = server.requests.lock().unwrap().clone();
        let collection = format!("/collections/{COLLECTION}");
        assert!(
            !requests
                .iter()
                .any(|request| request.uri == "/v1/embeddings")
        );
        let upsert_uri = format!("{collection}/points?wait=true");
        let upsert_at = requests
            .iter()
            .position(|request| request.method == "PUT" && request.uri == upsert_uri)
            .unwrap();
        let delete_uri = format!("{collection}/points/delete?wait=true");
        let delete_at = requests
            .iter()
            .position(|request| request.method == "POST" && request.uri == delete_uri)
            .unwrap();
        assert!(upsert_at < delete_at);

        let upsert = &requests[upsert_at];
        let stored = upsert.body["points"].as_array().unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(
            stored[0]["payload"],
            json!({
                "app": "app",
                "recording_id": "rec-1",
                "room": "app/rooms/r1",
                "scopes": ["app", "app/rooms", "app/rooms/r1"],
                "kind": "visual",
                "source": "app/room/alice/camera",
                "start_ms": 1_000,
                "thumbnail": "1000-app_room_alice_camera.jpg",
                "recorded_at": 1_700_000_000_000_u64,
            })
        );
        assert!(stored[0]["payload"].get("speaker").is_none());
        assert!(stored[0]["payload"].get("text").is_none());
        assert_eq!(stored[0]["vector"].as_array().unwrap().len(), 768);
        assert_eq!(
            stored[1]["payload"]["source"],
            "app/room/alice/screen_share"
        );
        assert_eq!(stored[1]["payload"]["start_ms"], 2_000);

        let new_ids: Vec<String> = stored
            .iter()
            .map(|point| point["id"].as_str().unwrap().to_string())
            .collect();
        let new_id_values: Vec<&Value> = stored.iter().map(|point| &point["id"]).collect();
        assert_eq!(ids, new_ids);
        let delete = &requests[delete_at];
        assert_eq!(
            delete.body["filter"]["must"],
            json!([
                {"key": "app", "match": {"value": "app"}},
                {"key": "recording_id", "match": {"value": "rec-1"}},
                {"key": "kind", "match": {"value": "visual"}},
            ])
        );
        assert_eq!(
            delete.body["filter"]["must_not"],
            json!([{"has_id": new_id_values}])
        );
    }

    #[tokio::test]
    async fn visual_point_ids_differ_from_speech_ids_and_each_other() {
        // Arrange
        let key = RecordingKey::new("app", "rec-1").unwrap();
        let speech: Vec<String> = (0..=2).map(|index| point_id(&key, index)).collect();

        // Act
        let visual = visual_point_id(&key, "app/room/recordings/rec-1/alice/camera/0/video", 0);
        let repeated = visual_point_id(&key, "app/room/recordings/rec-1/alice/camera/0/video", 0);
        let other_source =
            visual_point_id(&key, "app/room/recordings/rec-1/alice/camera/1/video", 0);
        let other_start =
            visual_point_id(&key, "app/room/recordings/rec-1/alice/camera/0/video", 1);

        // Assert: deterministic, distinct per source and start, and never a speech id
        assert_eq!(visual, repeated);
        assert_ne!(visual, other_source);
        assert_ne!(visual, other_start);
        for index in 0..=2 {
            assert_ne!(visual, point_id(&key, index), "speech index {index}");
        }
        assert!(!speech.contains(&visual));
    }

    #[tokio::test]
    async fn delete_stale_visual_with_no_points_deletes_all_visual_points_of_the_recording() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-1").unwrap();

        // Act
        index.delete_stale_visual(&key, &[]).await.unwrap();

        // Assert: no embedding or upsert, and the delete filter names kind=visual
        let requests = server.requests.lock().unwrap().clone();
        assert!(
            !requests
                .iter()
                .any(|request| request.uri == "/v1/embeddings")
        );
        assert!(
            !requests
                .iter()
                .any(|request| request.uri.ends_with("/points?wait=true"))
        );
        let delete = requests
            .iter()
            .find(|request| request.uri.ends_with("/points/delete?wait=true"))
            .unwrap();
        assert_eq!(
            delete.body,
            json!({
                "filter": {
                    "must": [
                        {"key": "app", "match": {"value": "app"}},
                        {"key": "recording_id", "match": {"value": "rec-1"}},
                        {"key": "kind", "match": {"value": "visual"}},
                    ],
                },
            })
        );
    }

    #[tokio::test]
    async fn embeds_images_one_request_each_in_order() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let images = vec![vec![1u8, 2, 3], vec![4u8, 5]];

        // Act
        let vectors = index.embed_images(&images).await.unwrap();

        // Assert: one image per request, each a JPEG data URI with no prompt or auth
        assert_eq!(vectors.len(), 2);
        assert!(vectors.iter().all(|vector| vector.len() == 768));
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        for (request, image) in requests.iter().zip(&images) {
            assert_eq!(request.uri, "/v1/embeddings");
            assert_eq!(request.body["model"], "embeddinggemma-2");
            assert_eq!(
                request.body["input"],
                json!([{
                    "content": [{
                        "type": "image_url",
                        "image_url": {
                            "url": format!(
                                "data:image/jpeg;base64,{}",
                                STANDARD.encode(image)
                            ),
                        },
                    }],
                }])
            );
            assert_eq!(request.authorization, None);
            assert_eq!(request.api_key, None);
        }
        assert!(index.embed_images(&[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn retries_embedding_429_and_503_then_succeeds() {
        // Arrange: the embedding server answers 429, then 503, then success
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        server.script_embeddings(vec![(429, None), (503, Some(1))]);
        let index = index_with_retry(&server, fast_retry());

        // Act
        let vectors = index.embed_images(&[vec![1, 2, 3]]).await.unwrap();

        // Assert: the retry succeeds after three embedding requests
        assert_eq!(vectors.len(), 1);
        assert_eq!(vectors[0].len(), EMBEDDING_DIMENSIONS);
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.uri == "/v1/embeddings")
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn embedding_retry_stops_when_the_budget_is_spent() {
        // Arrange: the embedding server keeps answering 503
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        server.script_embeddings(vec![(503, None); 100]);
        let index = index_with_retry(&server, fast_retry());

        // Act
        let error = index.embed_images(&[vec![1, 2, 3]]).await.unwrap_err();

        // Assert: retries stop at the budget and the last status is reported
        assert!(error.to_string().contains("503"), "{error:#}");
        let attempts = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.uri == "/v1/embeddings")
            .count();
        assert!(attempts >= 2, "attempts {attempts}");
        assert!(attempts < 100, "attempts {attempts}");
    }

    #[tokio::test]
    async fn second_replace_is_idempotent_and_a_create_conflict_is_tolerated() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);
        let key = RecordingKey::new("app", "rec-1").unwrap();
        let passages = sample_passages();
        search
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();
        let first = server.requests.lock().unwrap().clone();
        let conflict_server = fake_search_server_with(EMBEDDING_DIMENSIONS, true).await;
        let conflict_index = index(&conflict_server);

        // Act
        search
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();
        let all = server.requests.lock().unwrap().clone();
        conflict_index
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();
        let conflict_requests = conflict_server.requests.lock().unwrap().clone();

        // Assert: the second run skips creating the collection and upserts the same points
        let collection = format!("/collections/{COLLECTION}");
        let second = &all[first.len()..];
        assert_eq!(
            second
                .iter()
                .filter(|request| request.method == "PUT" && request.uri == collection)
                .count(),
            0
        );
        assert_eq!(
            second
                .iter()
                .filter(|request| request.uri == format!("{collection}/index"))
                .count(),
            0
        );
        let upsert_uri = format!("{collection}/points?wait=true");
        let first_upsert = first
            .iter()
            .find(|request| request.method == "PUT" && request.uri == upsert_uri)
            .unwrap();
        let second_upsert = second
            .iter()
            .find(|request| request.method == "PUT" && request.uri == upsert_uri)
            .unwrap();
        assert_eq!(second_upsert.body, first_upsert.body);

        // Assert: a 409 from the create PUT is treated as success
        assert!(
            conflict_requests
                .iter()
                .any(|request| { request.method == "PUT" && request.uri == collection })
        );
        assert_eq!(
            conflict_requests
                .iter()
                .filter(|request| request.method == "GET" && request.uri == collection)
                .count(),
            1
        );
        let fields: Vec<&str> = conflict_requests
            .iter()
            .filter(|request| request.uri == format!("{collection}/index"))
            .filter_map(|request| request.body["field_name"].as_str())
            .collect();
        for field in ["app", "recording_id", "scopes", "recorded_at", "kind"] {
            assert!(fields.contains(&field), "{field}");
        }
    }

    #[tokio::test]
    async fn a_new_process_ensures_payload_indexes_once_when_the_collection_already_exists() {
        // Arrange: the first process creates the collection, then a new process starts
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let key = RecordingKey::new("app", "rec-1").unwrap();
        let passages = sample_passages();
        search_index(&server)
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();
        server.requests.lock().unwrap().clear();
        let restarted = search_index(&server);
        let collection = format!("/collections/{COLLECTION}");
        let index_uri = format!("{collection}/index");

        // Act: the first call in the new process runs the idempotent index loop
        restarted
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();
        let first = server.requests.lock().unwrap().clone();
        restarted
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();
        let all = server.requests.lock().unwrap().clone();

        // Assert: the collection is not created again, and indexes are ensured once
        assert_eq!(
            first
                .iter()
                .filter(|request| request.method == "PUT" && request.uri == collection)
                .count(),
            0
        );
        let fields: Vec<&str> = first
            .iter()
            .filter(|request| request.uri == index_uri)
            .filter_map(|request| request.body["field_name"].as_str())
            .collect();
        for field in ["app", "recording_id", "scopes", "recorded_at", "kind"] {
            assert!(fields.contains(&field), "{field}");
        }
        let second = &all[first.len()..];
        assert_eq!(
            second
                .iter()
                .filter(|request| request.uri == index_uri)
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn sends_the_qdrant_api_key_only_to_qdrant() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-1").unwrap();

        // Act
        index
            .replace(&key, "app/rooms/r1", 0, &sample_passages())
            .await
            .unwrap();

        // Assert: every Qdrant request carries api-key and embeddings carry none
        let requests = server.requests.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .any(|request| request.uri == "/v1/embeddings")
        );
        assert!(
            requests
                .iter()
                .any(|request| request.uri.starts_with("/collections/"))
        );
        for request in &requests {
            if request.uri == "/v1/embeddings" {
                assert_eq!(request.api_key, None);
            } else if request.uri.starts_with("/collections/") {
                assert_eq!(request.api_key.as_deref(), Some("testkey"));
            }
        }
    }

    #[tokio::test]
    async fn embeds_passages_in_batches_of_at_most_32() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-2").unwrap();
        let passages: Vec<Passage> = (0..33)
            .map(|i| Passage {
                speaker: "alice".to_string(),
                start_ms: i * 1_000,
                text: format!("line {i}"),
            })
            .collect();

        // Act
        index.replace(&key, "app/room", 0, &passages).await.unwrap();

        // Assert
        let requests = server.requests.lock().unwrap().clone();
        let batches: Vec<usize> = requests
            .iter()
            .filter(|request| request.uri == "/v1/embeddings")
            .map(|request| request.body["input"].as_array().unwrap().len())
            .collect();
        assert_eq!(batches, [32, 1]);
        let upsert = requests
            .iter()
            .find(|request| request.uri.ends_with("/points?wait=true"))
            .unwrap();
        assert_eq!(upsert.body["points"].as_array().unwrap().len(), 33);
    }

    #[tokio::test]
    async fn upserts_points_in_chunks_of_256() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-5").unwrap();
        let passages: Vec<Passage> = (0..257)
            .map(|i| Passage {
                speaker: "alice".to_string(),
                start_ms: i,
                text: format!("line {i}"),
            })
            .collect();

        // Act
        index.replace(&key, "app/room", 0, &passages).await.unwrap();

        // Assert
        let requests = server.requests.lock().unwrap().clone();
        let upserts: Vec<usize> = requests
            .iter()
            .filter(|request| request.uri.ends_with("/points?wait=true"))
            .map(|request| request.body["points"].as_array().unwrap().len())
            .collect();
        assert_eq!(upserts, [256, 1]);
        let delete = requests
            .iter()
            .find(|request| request.uri.ends_with("/points/delete?wait=true"))
            .unwrap();
        assert_eq!(
            delete.body["filter"]["must_not"][0]["has_id"]
                .as_array()
                .unwrap()
                .len(),
            257
        );
    }

    #[tokio::test]
    async fn replace_with_no_passages_still_deletes_the_recordings_points() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-3").unwrap();

        // Act
        index.replace(&key, "app/room", 0, &[]).await.unwrap();

        // Assert
        let requests = server.requests.lock().unwrap().clone();
        let delete = requests
            .iter()
            .find(|request| request.uri.ends_with("/points/delete?wait=true"))
            .unwrap();
        let must = delete.body["filter"]["must"].as_array().unwrap();
        assert!(
            must.iter()
                .any(|clause| { clause["key"] == "app" && clause["match"]["value"] == "app" })
        );
        assert!(must.iter().any(|clause| {
            clause["key"] == "recording_id" && clause["match"]["value"] == "rec-3"
        }));
        assert_eq!(
            delete.body["filter"]["must_not"],
            json!([{"key": "kind", "match": {"value": "visual"}}])
        );
        assert!(
            !requests
                .iter()
                .any(|request| request.uri == "/v1/embeddings")
        );
        assert!(
            !requests
                .iter()
                .any(|request| request.uri.ends_with("/points?wait=true"))
        );
    }

    #[tokio::test]
    async fn rejects_an_embedding_of_the_wrong_length() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS - 1).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-4").unwrap();

        // Act
        let error = index
            .replace(&key, "app/room", 0, &sample_passages())
            .await
            .unwrap_err();

        // Assert
        assert!(error.to_string().contains("768"), "{error:#}");
    }

    #[tokio::test]
    async fn indexes_only_complete_transcript_records_from_a_stored_recording() {
        // Arrange: records missing M, speaker or text, or with blank text, plus two valid ones
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);
        let documents = json!([
            {"M": 1_000, "data": {"speaker": "alice", "text": "hello"}},
            {"M": 1_500, "data": {"speaker": "alice", "text": "   "}},
            {"data": {"speaker": "alice", "text": "no time"}},
            {"M": 2_000, "data": {"speaker": "bob"}},
            {"M": 2_500, "data": {"speaker": "bob", "text": ""}},
            {"M": 3_000, "data": {"speaker": "bob", "text": "world"}},
        ]);
        let transcript = vec![stored_object(7, 0, documents.to_string())];
        let (store, _) = stored_room(vec![
            (
                "anon/room/alice",
                vec![vec![("video", vec![stored_object(0, 0, "frame")])]],
            ),
            (
                "anon/room/bob",
                vec![vec![("video", vec![stored_object(0, 0, "frame")])]],
            ),
            (
                "anon/room/bots/transcriber",
                vec![vec![("transcript", transcript)]],
            ),
        ])
        .await;
        let key = RecordingKey::new("anon", "id").unwrap();
        let state = RoomRecord {
            format: RecordingFormat::Moq,
            ..room_record(RoomState::Finished)
        };
        store.write_state(&state).await.unwrap();

        // Act
        index_recording(&store, &key, &state, &search)
            .await
            .unwrap();

        // Assert
        let requests = server.requests.lock().unwrap().clone();
        let embedding = requests
            .iter()
            .find(|request| request.uri == "/v1/embeddings")
            .unwrap();
        assert_eq!(
            embedding.body["input"],
            json!(["title: alice | text: hello", "title: bob | text: world"])
        );
        let upsert = requests
            .iter()
            .find(|request| request.uri.ends_with("/points?wait=true"))
            .unwrap();
        let points = upsert.body["points"].as_array().unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0]["payload"]["room"], "anon/room");
        assert_eq!(points[0]["payload"]["scopes"], json!(["anon", "anon/room"]));
        assert_eq!(points[0]["payload"]["recorded_at"], 1_700_000_000_000_u64);
    }

    #[tokio::test]
    async fn index_if_configured_reindexes_when_the_batch_transcript_appears_during_the_first_pass()
    {
        // Arrange: a MoQ recording with live captions and a held first embedding request
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let release = server.hold_embeddings();
        let (store, _) = crate::test_support::recorded_meeting_with_store(vec![json!([
            crate::test_support::transcript_record(1_000, "alice"),
        ])])
        .await;
        let key = room_record_key();
        let state = RoomRecord {
            format: RecordingFormat::Moq,
            ..room_record(RoomState::Finished)
        };
        store.write_state(&state).await.unwrap();
        let url = Url::parse(&server.url).unwrap();

        // Act
        let task = tokio::spawn({
            let store = store.clone();
            let key = key.clone();
            async move {
                let search =
                    SearchIndex::new(url.clone(), url, Some("testkey".to_string())).unwrap();
                index_if_configured(&store, &key, Some(&search)).await;
            }
        });
        server.wait_for_embedding_requests(1).await;
        store
            .write_transcript(
                &key,
                &crate::transcript::Transcript {
                    version: 1,
                    asr: "cohere-transcribe-2".to_string(),
                    origin_unix_us: 0,
                    segments: vec![crate::transcript::TranscriptSegment {
                        speaker: "anon/room/alice".to_string(),
                        start_ms: 5_000,
                        end_ms: 6_000,
                        text: "batch text".to_string(),
                    }],
                },
            )
            .await
            .unwrap();
        release.send(true).unwrap();
        task.await.unwrap();

        // Assert: the last upsert carries the batch transcript, not the live captions
        let requests = server.requests.lock().unwrap().clone();
        let upsert = requests
            .iter()
            .rev()
            .find(|request| request.uri.ends_with("/points?wait=true"))
            .unwrap();
        let points = upsert.body["points"].as_array().unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0]["payload"]["text"], "batch text");
    }

    #[tokio::test]
    async fn indexes_only_records_of_recorded_participants_from_the_live_track() {
        // Arrange: a live transcript with one record by alice and one by the transcriber's notice
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);
        let (store, _) = crate::test_support::recorded_meeting_with_store(vec![json!([
            crate::test_support::transcript_record(1_000, "alice"),
            crate::test_support::transcript_record(2_000, "transcriber"),
        ])])
        .await;
        let key = room_record_key();
        let state = RoomRecord {
            format: RecordingFormat::Moq,
            ..room_record(RoomState::Finished)
        };
        store.write_state(&state).await.unwrap();

        // Act
        index_recording(&store, &key, &state, &search)
            .await
            .unwrap();

        // Assert: only alice's record is embedded
        let requests = server.requests.lock().unwrap().clone();
        let embedding = requests
            .iter()
            .find(|request| request.uri == "/v1/embeddings")
            .unwrap();
        assert_eq!(
            embedding.body["input"],
            json!(["title: alice | text: alice at 1000"])
        );
    }

    #[tokio::test]
    async fn search_embeds_the_query_prompt_and_maps_grouped_results_ordered_by_score() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        server.set_groups(json!([
            {
                "id": "rec-low",
                "hits": [{
                    "id": "low-1",
                    "score": 0.4,
                    "payload": {
                        "app": "app", "recording_id": "rec-low", "room": "app/room",
                        "scopes": ["app", "app/room"],
                        "speaker": "bob", "start_ms": 2_000, "text": "低い",
                        "recorded_at": 1_700_000_000_000_u64,
                    }
                }]
            },
            {
                "id": "rec-high",
                "hits": [{
                    "id": "high-2",
                    "score": 0.5,
                    "payload": {
                        "app": "app", "recording_id": "rec-high", "room": "app/rooms/r1",
                        "scopes": ["app", "app/rooms", "app/rooms/r1"],
                        "speaker": "alice", "start_ms": 3_000, "text": "二番目",
                        "recorded_at": 1_700_000_000_000_u64,
                    }
                }, {
                    "id": "high-1",
                    "score": 0.9,
                    "payload": {
                        "app": "app", "recording_id": "rec-high", "room": "app/rooms/r1",
                        "scopes": ["app", "app/rooms", "app/rooms/r1"],
                        "speaker": "alice", "start_ms": 1_000, "text": "こんにちは",
                        "recorded_at": 1_700_000_000_000_u64,
                    }
                }]
            }
        ]));
        let search = index(&server);

        // Act
        let hits = search
            .search("app", Some("app/rooms"), "こんにちは", 5)
            .await
            .unwrap();

        // Assert: the query is embedded with the query prompt and filtered by app and scope
        let requests = server.requests.lock().unwrap().clone();
        let embedding = requests
            .iter()
            .find(|request| request.uri == "/v1/embeddings")
            .unwrap();
        assert_eq!(embedding.body["model"], "embeddinggemma-2");
        assert_eq!(
            embedding.body["input"],
            json!(["task: search result | query: こんにちは"])
        );
        let query = requests
            .iter()
            .find(|request| request.uri == format!("/collections/{COLLECTION}/points/query/groups"))
            .unwrap();
        assert_eq!(query.method, "POST");
        assert_eq!(query.api_key.as_deref(), Some("testkey"));
        assert_eq!(
            query.body["query"].as_array().unwrap().len(),
            EMBEDDING_DIMENSIONS
        );
        assert_eq!(query.body["group_by"], "recording_id");
        assert_eq!(query.body["limit"], 5_u64);
        assert_eq!(query.body["group_size"], 3_u64);
        assert_eq!(query.body["with_payload"], true);
        assert_eq!(
            query.body["filter"]["must"],
            json!([
                {"key": "app", "match": {"value": "app"}},
                {"key": "scopes", "match": {"value": "app/rooms"}},
            ])
        );

        // Assert: groups are ordered by their best hit and passages by score
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].recording_id, "rec-high");
        assert_eq!(hits[0].room, "app/rooms/r1");
        assert_eq!(hits[0].recorded_at, 1_700_000_000_000);
        assert_eq!(hits[0].score, 0.9);
        assert_eq!(
            hits[0].passages,
            [
                PassageHit {
                    kind: PointKind::Speech,
                    speaker: Some("alice".to_string()),
                    start_ms: 1_000,
                    text: Some("こんにちは".to_string()),
                    source: None,
                    thumbnail: None,
                    score: 0.9,
                },
                PassageHit {
                    kind: PointKind::Speech,
                    speaker: Some("alice".to_string()),
                    start_ms: 3_000,
                    text: Some("二番目".to_string()),
                    source: None,
                    thumbnail: None,
                    score: 0.5,
                },
            ]
        );
        assert_eq!(hits[1].recording_id, "rec-low");
        assert_eq!(hits[1].score, 0.4);
    }

    #[tokio::test]
    async fn search_json_carries_kind_and_omits_absent_optional_fields() {
        // Arrange: a legacy speech point without kind and a visual point with optional fields
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        server.set_groups(json!([{
            "id": "rec-1",
            "hits": [{
                "id": "speech-1",
                "score": 0.9,
                "payload": {
                    "app": "app", "recording_id": "rec-1", "room": "app/room",
                    "scopes": ["app", "app/room"],
                    "speaker": "alice", "start_ms": 1_000, "text": "こんにちは",
                    "recorded_at": 1_700_000_000_000_u64,
                }
            }, {
                "id": "visual-1",
                "score": 0.8,
                "payload": {
                    "app": "app", "recording_id": "rec-1", "room": "app/room",
                    "scopes": ["app", "app/room"],
                    "kind": "visual", "source": "screen", "start_ms": 2_000,
                    "thumbnail": "app/recordings/rec-1/thumbs/2000.jpg",
                    "recorded_at": 1_700_000_000_000_u64,
                }
            }]
        }]));
        let search = index(&server);

        // Act
        let hits = search.search("app", None, "hello", 10).await.unwrap();

        // Assert: legacy points read as speech, and absent optional fields are omitted
        let json = serde_json::to_value(&hits).unwrap();
        let passages = json[0]["passages"].as_array().unwrap();
        let speech = passages
            .iter()
            .find(|passage| passage["speaker"] == "alice")
            .unwrap();
        assert_eq!(speech["kind"], "speech");
        assert_eq!(speech["speaker"], "alice");
        assert_eq!(speech["text"], "こんにちは");
        assert!(speech.get("source").is_none());
        assert!(speech.get("thumbnail").is_none());
        let visual = passages
            .iter()
            .find(|passage| passage["kind"] == "visual")
            .unwrap();
        assert!(visual.get("speaker").is_none());
        assert!(visual.get("text").is_none());
        assert_eq!(visual["source"], "screen");
        assert_eq!(visual["thumbnail"], "app/recordings/rec-1/thumbs/2000.jpg");
    }

    #[tokio::test]
    async fn search_without_a_scope_filters_only_by_app() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);

        // Act
        let hits = search.search("app", None, "hello", 10).await.unwrap();

        // Assert
        assert!(hits.is_empty());
        let requests = server.requests.lock().unwrap().clone();
        let query = requests
            .iter()
            .find(|request| request.uri == format!("/collections/{COLLECTION}/points/query/groups"))
            .unwrap();
        assert_eq!(
            query.body["filter"]["must"],
            json!([{"key": "app", "match": {"value": "app"}}])
        );
    }

    #[tokio::test]
    async fn search_returns_no_results_when_the_collection_is_missing() {
        // Arrange
        let server = missing_collection_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);

        // Act
        let hits = search.search("app", None, "hello", 10).await.unwrap();

        // Assert
        assert!(hits.is_empty());
        let requests = server.requests.lock().unwrap().clone();
        assert!(requests.iter().any(|request| {
            request.uri == format!("/collections/{COLLECTION}/points/query/groups")
        }));
    }

    #[tokio::test]
    async fn search_gives_up_on_503_without_retrying() {
        // Arrange: the embedding server keeps answering 503
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        server.script_embeddings(vec![(503, None); 100]);
        let search = index_with_retry(&server, fast_retry());

        // Act
        let error = search.search("app", None, "hello", 10).await.unwrap_err();

        // Assert: the query embedding is attempted once and not retried
        assert!(error.to_string().contains("503"), "{error:#}");
        let attempts = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.uri == "/v1/embeddings")
            .count();
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn forget_before_deletes_points_recorded_before_the_cutoff() {
        // Arrange
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);

        // Act
        search.forget_before(1_700_000_000_000).await.unwrap();

        // Assert
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].uri,
            format!("/collections/{COLLECTION}/points/delete?wait=true")
        );
        assert_eq!(
            requests[0].body,
            json!({
                "filter": {
                    "must": [{"key": "recorded_at", "range": {"lt": 1_700_000_000_000_u64}}],
                },
            })
        );
    }

    #[tokio::test]
    async fn forget_before_treats_a_missing_collection_as_success() {
        // Arrange
        let server = missing_collection_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);

        // Act / Assert
        search.forget_before(1_700_000_000_000).await.unwrap();
    }

    #[tokio::test]
    async fn backfill_skips_an_empty_finished_moq_room() {
        // Arrange: a finished MoQ recording whose manifest lists no members
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let root = crate::test_support::scratch_dir();
        let store = RecordingStore::open(&Url::from_directory_path(&root).unwrap()).unwrap();
        let mut record = room_record(RoomState::Finished);
        record.format = RecordingFormat::Moq;
        store.write_state(&record).await.unwrap();
        let recording_dir = root.join("anon/recordings/id");
        std::fs::create_dir_all(&recording_dir).unwrap();
        std::fs::write(
            recording_dir.join("manifest.json"),
            r#"{"version":2,"format":"moq","started_at_ms":"1700000000000","members":[]}"#,
        )
        .unwrap();
        let args = IndexArgs {
            target: IndexTarget {
                app: "anon".to_string(),
                id: None,
                all: true,
                store: Url::from_directory_path(&root).unwrap(),
            },
            search: SearchArgs {
                search_qdrant_url: Some(Url::parse(&server.url).unwrap()),
                search_embedding_url: Some(Url::parse(&server.url).unwrap()),
                search_qdrant_api_key: None,
            },
        };

        // Act
        run(args).await.unwrap();

        // Assert: skipped instead of failing, with no request to the server
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn index_all_counts_an_unreadable_state_as_a_failure_and_continues() {
        // Arrange: two listed recordings whose state is malformed JSON
        let server = fake_search_server(EMBEDDING_DIMENSIONS).await;
        let root = crate::test_support::scratch_dir();
        std::fs::create_dir_all(root.join("app/state")).unwrap();
        for id in ["1", "2"] {
            std::fs::write(root.join(format!("app/state/{id}.json")), "{").unwrap();
            let recording = root.join(format!("app/recordings/{id}"));
            std::fs::create_dir_all(&recording).unwrap();
            std::fs::write(recording.join("manifest.json"), "{}").unwrap();
        }
        let args = IndexArgs {
            target: IndexTarget {
                app: "app".to_string(),
                id: None,
                all: true,
                store: Url::from_directory_path(&root).unwrap(),
            },
            search: SearchArgs {
                search_qdrant_url: Some(Url::parse(&server.url).unwrap()),
                search_embedding_url: Some(Url::parse(&server.url).unwrap()),
                search_qdrant_api_key: None,
            },
        };

        // Act
        let error = run(args).await.unwrap_err();

        // Assert: both failures are counted and nothing reached the embedding or Qdrant server
        assert_eq!(
            error.to_string(),
            "search indexing failed for 2 recording(s)"
        );
        assert!(server.requests.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    mod passage_properties {
        use super::*;

        const SPEAKERS: [&str; 3] = ["alice", "bob", "carol"];

        #[derive(Debug, Clone)]
        struct TestLine {
            start_ms: u64,
            speaker: String,
            text: String,
        }

        fn timestamp_delta() -> impl Strategy<Value = u64> {
            prop_oneof![
                Just(0u64),
                Just(1),
                Just(59_999),
                Just(60_000),
                Just(60_001),
                0..=120_000u64,
                any::<u64>(),
            ]
        }

        fn line_length() -> impl Strategy<Value = usize> {
            prop_oneof![
                Just(0usize),
                Just(1),
                Just(199),
                Just(200),
                Just(201),
                Just(399),
                Just(400),
                Just(401),
                Just(450),
                0..=450usize,
            ]
        }

        fn speaker() -> impl Strategy<Value = usize> {
            prop_oneof![3 => Just(0usize), 3 => Just(1usize), 1 => Just(2usize)]
        }

        fn test_lines() -> impl Strategy<Value = Vec<TestLine>> {
            prop::collection::vec((timestamp_delta(), speaker(), line_length()), 0..=20).prop_map(
                |raw| {
                    let mut start_ms = 0u64;
                    raw.into_iter()
                        .enumerate()
                        .map(|(index, (delta, speaker, length))| {
                            start_ms = start_ms.saturating_add(delta);
                            let unique = char::from_u32('A' as u32 + index as u32).unwrap();
                            let text = if length == 0 {
                                String::new()
                            } else {
                                format!("{unique}{}", "あ".repeat(length - 1))
                            };
                            TestLine {
                                start_ms,
                                speaker: SPEAKERS[speaker].to_string(),
                                text,
                            }
                        })
                        .collect()
                },
            )
        }

        proptest! {
            #[test]
            fn passages_partition_lines_within_the_caps(lines in test_lines()) {
                // Arrange: each input line is split into 400-character chunks
                let input: Vec<(u64, &str, &str)> = lines
                    .iter()
                    .map(|line| (line.start_ms, line.speaker.as_str(), line.text.as_str()))
                    .collect();
                let expected: Vec<(u64, &str, String)> = lines
                    .iter()
                    .flat_map(|line| {
                        let start_ms = line.start_ms;
                        let speaker = line.speaker.as_str();
                        let chars: Vec<char> = line.text.chars().collect();
                        let chunks: Vec<String> = if chars.is_empty() {
                            vec![String::new()]
                        } else {
                            chars
                                .chunks(MAX_PASSAGE_CHARS)
                                .map(|chunk| chunk.iter().collect())
                                .collect()
                        };
                        chunks
                            .into_iter()
                            .map(move |text| (start_ms, speaker, text))
                    })
                    .collect();

                // Act
                let result = passages(&input);

                // Assert: every chunk appears once, in order, under its speaker
                let mut flat = Vec::new();
                let mut offsets = Vec::new();
                for passage in &result {
                    offsets.push(flat.len());
                    for text in passage.text.split('\n') {
                        flat.push((passage.speaker.as_str(), text));
                    }
                }
                let expected_flat: Vec<(&str, &str)> = expected
                    .iter()
                    .map(|(_, speaker, text)| (*speaker, text.as_str()))
                    .collect();
                prop_assert_eq!(&flat, &expected_flat);

                // Assert: start_ms is the first chunk's M and is non-decreasing
                for (passage, &offset) in result.iter().zip(&offsets) {
                    prop_assert_eq!(passage.start_ms, expected[offset].0);
                }
                prop_assert!(
                    result
                        .windows(2)
                        .all(|pair| pair[0].start_ms <= pair[1].start_ms)
                );

                // Assert: every passage stays within the character and duration caps
                for (passage, &offset) in result.iter().zip(&offsets) {
                    let chunk_count = passage.text.split('\n').count();
                    prop_assert!(passage.text.chars().count() <= MAX_PASSAGE_CHARS);
                    let last = offset + chunk_count - 1;
                    prop_assert!(expected[last].0 - passage.start_ms <= MAX_PASSAGE_MS);
                }
            }
        }
    }
}
