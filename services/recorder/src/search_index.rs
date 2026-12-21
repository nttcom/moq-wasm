use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::{
    IndexArgs, SearchArgs,
    archive_reader::StoredRecording,
    room_state::{RecordingFormat, RoomState},
    store::{RecordingKey, RecordingStore},
    transcript,
};

const COLLECTION: &str = "recording_passages_embeddinggemma2_q8";
const EMBEDDING_MODEL: &str = "embeddinggemma-2";
const EMBEDDING_DIMENSIONS: usize = 768;
const EMBEDDING_BATCH_SIZE: usize = 32;
const MAX_PASSAGE_CHARS: usize = 400;
const MAX_PASSAGE_MS: u64 = 60_000;
const LINE_SEPARATOR: &str = "\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Passage {
    pub(crate) speaker: String,
    pub(crate) start_ms: u64,
    pub(crate) text: String,
}

/// Consecutive lines of one speaker, joined until adding the next line would
/// pass 400 characters or 60 s after the passage start. A single longer line
/// is its own passage.
pub(crate) fn passages(lines: &[(u64, &str, &str)]) -> Vec<Passage> {
    let mut passages: Vec<Passage> = Vec::new();
    for &(start_ms, speaker, text) in lines {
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
    for segment in room.split('/').filter(|segment| !segment.is_empty()) {
        if !prefix.is_empty() {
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

fn point_id(key: &RecordingKey, index: usize) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let bytes = key
        .app()
        .bytes()
        .chain([0])
        .chain(key.id().bytes())
        .chain([0])
        .chain(index.to_le_bytes());
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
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

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let token = if self.base.scheme() == "https" {
            Some(
                google_cloud::identity_token(&self.http, self.base_url())
                    .await
                    .context("cannot get an ID token from the metadata server")?,
            )
        } else {
            None
        };
        let mut vectors = Vec::with_capacity(texts.len());
        for batch in texts.chunks(EMBEDDING_BATCH_SIZE) {
            vectors.extend(self.embed_batch(batch, token.as_deref()).await?);
        }
        Ok(vectors)
    }

    async fn embed_batch(&self, input: &[String], token: Option<&str>) -> Result<Vec<Vec<f32>>> {
        let url = format!("{}/v1/embeddings", self.base_url());
        let mut request = self.http.post(&url).json(&json!({
            "input": input,
            "model": EMBEDDING_MODEL,
        }));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("cannot reach the embedding service at {url}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("embedding service answered {status} at {url}: {body}");
        }
        let body: EmbeddingResponse = response
            .json()
            .await
            .with_context(|| format!("embedding service answered invalid JSON at {url}"))?;
        ensure!(
            body.data.len() == input.len(),
            "embedding service returned {} vectors for {} inputs",
            body.data.len(),
            input.len()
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
        Ok(vectors)
    }
}

pub(crate) struct SearchIndex {
    qdrant: Url,
    collection: String,
    embedder: Embedder,
    http: reqwest::Client,
}

impl SearchIndex {
    pub(crate) fn new(qdrant: Url, embedding_url: Url) -> Self {
        let http = reqwest::Client::new();
        Self {
            qdrant,
            collection: COLLECTION.to_string(),
            embedder: Embedder::new(embedding_url, http.clone()),
            http,
        }
    }

    /// Both URLs enable the index, neither disables it, and one alone is a
    /// startup error.
    pub(crate) fn from_args(args: &SearchArgs) -> Result<Option<Self>> {
        match (&args.search_qdrant_url, &args.search_embedding_url) {
            (Some(qdrant), Some(embedding)) => {
                Ok(Some(Self::new(qdrant.clone(), embedding.clone())))
            }
            (None, None) => Ok(None),
            _ => bail!("--search-qdrant-url and --search-embedding-url must be set together"),
        }
    }

    fn collection_url(&self) -> String {
        format!(
            "{}/collections/{}",
            self.qdrant.as_str().trim_end_matches('/'),
            self.collection
        )
    }

    /// Creates the collection and payload indexes if missing (idempotent).
    async fn ensure_collection(&self) -> Result<()> {
        let url = self.collection_url();
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("cannot reach Qdrant at {url}"))?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => {
                let body = json!({
                    "vectors": {"size": EMBEDDING_DIMENSIONS, "distance": "Cosine"},
                    "quantization_config": {"scalar": {"type": "int8"}},
                });
                self.send_json(Method::PUT, &url, &body, "create collection")
                    .await?;
            }
            status => {
                let body = response.text().await.unwrap_or_default();
                bail!("Qdrant answered {status} at {url}: {body}");
            }
        }
        for (field, schema) in [
            ("app", json!({"type": "keyword", "is_tenant": true})),
            ("recording_id", json!("keyword")),
            ("scopes", json!("keyword")),
            ("recorded_at", json!("integer")),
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
        Ok(())
    }

    async fn send_json(&self, method: Method, url: &str, body: &Value, action: &str) -> Result<()> {
        let response = self
            .http
            .request(method, url)
            .json(body)
            .send()
            .await
            .with_context(|| format!("cannot reach Qdrant at {url}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("cannot {action}: Qdrant answered {status} at {url}: {body}");
        }
        Ok(())
    }

    /// Deletes every point of the recording, then upserts its passages
    /// (`wait=true`). Running it twice converges.
    pub(crate) async fn replace(
        &self,
        key: &RecordingKey,
        room: &str,
        recorded_at_ms: u64,
        passages: &[Passage],
    ) -> Result<()> {
        self.ensure_collection().await?;
        let texts: Vec<String> = passages
            .iter()
            .map(|passage| document_text(&passage.speaker, &passage.text))
            .collect();
        let vectors = if passages.is_empty() {
            Vec::new()
        } else {
            self.embedder.embed(&texts).await?
        };
        self.delete_recording(key).await?;
        if passages.is_empty() {
            return Ok(());
        }
        let scopes = scopes(room);
        let points: Vec<Value> = passages
            .iter()
            .zip(vectors)
            .enumerate()
            .map(|(index, (passage, vector))| {
                json!({
                    "id": point_id(key, index),
                    "vector": vector,
                    "payload": {
                        "app": key.app(),
                        "recording_id": key.id(),
                        "room": room,
                        "scopes": scopes.clone(),
                        "speaker": &passage.speaker,
                        "start_ms": passage.start_ms,
                        "text": &passage.text,
                        "recorded_at": recorded_at_ms,
                    },
                })
            })
            .collect();
        let url = format!("{}/points?wait=true", self.collection_url());
        self.send_json(
            Method::PUT,
            &url,
            &json!({"points": points}),
            "upsert points",
        )
        .await
    }

    async fn delete_recording(&self, key: &RecordingKey) -> Result<()> {
        let url = format!("{}/points/delete?wait=true", self.collection_url());
        let body = json!({
            "filter": {"must": [
                {"key": "app", "match": {"value": key.app()}},
                {"key": "recording_id", "match": {"value": key.id()}},
            ]},
        });
        self.send_json(Method::POST, &url, &body, "delete points")
            .await
    }
}

fn lines(records: &[(u64, Value)]) -> Vec<(u64, &str, &str)> {
    records
        .iter()
        .filter_map(|(m, record)| {
            Some((
                *m,
                record["data"]["speaker"].as_str()?,
                record["data"]["text"].as_str()?,
            ))
        })
        .collect()
}

/// Indexes a stored MoQ recording's transcript passages. The room comes from
/// the stored recording state and `recorded_at` from the manifest's
/// `started_at_ms`.
pub(crate) async fn index_recording(
    store: &RecordingStore,
    key: &RecordingKey,
    search: &SearchIndex,
) -> Result<()> {
    let state = store
        .read_state(key)
        .await?
        .with_context(|| format!("recording {} has no state", key.id()))?;
    let recording = StoredRecording::open(store, key, &state.namespace_prefix).await?;
    let records = transcript::records(&recording).await?;
    let lines = lines(&records);
    let passages = passages(&lines);
    search
        .replace(
            key,
            &state.namespace_prefix,
            recording.started_at_ms,
            &passages,
        )
        .await?;
    tracing::info!(
        recording_id = %key.id(),
        passage_count = passages.len(),
        "recording indexed for search"
    );
    Ok(())
}

pub(crate) async fn run(args: IndexArgs) -> Result<()> {
    let search = SearchIndex::from_args(&args.search)?
        .context("--search-qdrant-url and --search-embedding-url are required for indexing")?;
    ensure!(!args.app.is_empty(), "--app must not be empty");
    let store = RecordingStore::open(&args.store)?;
    match (&args.id, args.all) {
        (Some(id), false) => {
            let key =
                RecordingKey::new(&args.app, id).context("--app and --id must not be empty")?;
            let state = store
                .read_state(&key)
                .await?
                .with_context(|| format!("recording {id} has no state"))?;
            ensure!(
                state.format == RecordingFormat::Moq,
                "recording {id} is not a MoQ archive"
            );
            ensure!(
                state.state == RoomState::Finished,
                "recording {id} is not finished"
            );
            index_recording(&store, &key, &search).await
        }
        (None, true) => {
            for key in store.app_recordings(&args.app).await? {
                let Some(state) = store.read_state(&key).await? else {
                    continue;
                };
                if state.format != RecordingFormat::Moq || state.state != RoomState::Finished {
                    continue;
                }
                index_recording(&store, &key, &search).await?;
            }
            Ok(())
        }
        _ => bail!("give either --id <id> or --all"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use http_body_util::BodyExt;
    use http_server::{HttpServer, json_response};
    use hyper::{Request, StatusCode as HttpStatus, body::Incoming};
    use proptest::prelude::*;
    use tokio::net::TcpListener;

    use super::*;
    use crate::{
        room_state::RoomRecord,
        test_support::{room_record, stored_object, stored_room},
    };

    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        uri: String,
        authorization: Option<String>,
        body: Value,
    }

    struct FakeServer {
        url: String,
        requests: Arc<Mutex<Vec<Recorded>>>,
        _server: HttpServer,
    }

    async fn fake_server(dimensions: usize) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests: Arc<Mutex<Vec<Recorded>>> = Arc::default();
        let exists = Arc::new(Mutex::new(false));
        let recorded = Arc::clone(&requests);
        let exists_in_handler = Arc::clone(&exists);
        let server = HttpServer::run(listener, move |request: Request<Incoming>, _peer| {
            let recorded = Arc::clone(&recorded);
            let exists = Arc::clone(&exists_in_handler);
            async move {
                let (parts, body) = request.into_parts();
                let bytes = body
                    .collect()
                    .await
                    .map(|collected| collected.to_bytes())
                    .unwrap_or_default();
                let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let method = parts.method.to_string();
                let uri = parts.uri.to_string();
                let authorization = parts
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                recorded.lock().unwrap().push(Recorded {
                    method: method.clone(),
                    uri: uri.clone(),
                    authorization,
                    body: body.clone(),
                });
                if uri == "/v1/embeddings" {
                    let inputs = body["input"].as_array().cloned().unwrap_or_default();
                    let data: Vec<Value> = inputs
                        .iter()
                        .enumerate()
                        .map(|(index, _)| {
                            json!({
                                "index": index,
                                "embedding": vec![index as f32; dimensions],
                            })
                        })
                        .collect();
                    return json_response(HttpStatus::OK, &json!({"data": data}));
                }
                let collection = format!("/collections/{COLLECTION}");
                if uri == collection {
                    return match method.as_str() {
                        "GET" => {
                            if *exists.lock().unwrap() {
                                json_response(HttpStatus::OK, &json!({"result": {}}))
                            } else {
                                json_response(
                                    HttpStatus::NOT_FOUND,
                                    &json!({"status": {"error": "not found"}}),
                                )
                            }
                        }
                        "PUT" => {
                            *exists.lock().unwrap() = true;
                            json_response(HttpStatus::OK, &json!({"result": true}))
                        }
                        _ => json_response(HttpStatus::BAD_REQUEST, &json!({})),
                    };
                }
                json_response(HttpStatus::OK, &json!({"result": {"status": "ok"}}))
            }
        });
        FakeServer {
            url,
            requests,
            _server: server,
        }
    }

    fn index(server: &FakeServer) -> SearchIndex {
        SearchIndex::new(
            Url::parse(&server.url).unwrap(),
            Url::parse(&server.url).unwrap(),
        )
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
    fn keeps_a_single_long_line_as_its_own_passage() {
        // Arrange
        let long = "あ".repeat(401);
        let lines = [(0, "alice", long.as_str()), (1_000, "alice", "next")];

        // Act
        let result = passages(&lines);

        // Assert
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].text, long);
        assert_eq!(result[1].text, "next");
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
        };
        let only_one = SearchArgs {
            search_qdrant_url: Some(url.clone()),
            search_embedding_url: None,
        };
        let both = SearchArgs {
            search_qdrant_url: Some(url.clone()),
            search_embedding_url: Some(url),
        };

        // Act / Assert
        assert!(SearchIndex::from_args(&neither).unwrap().is_none());
        assert!(SearchIndex::from_args(&only_one).is_err());
        assert!(SearchIndex::from_args(&both).unwrap().is_some());
    }

    #[tokio::test]
    async fn replace_creates_the_collection_deletes_old_points_and_upserts_passages() {
        // Arrange
        let server = fake_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-1").unwrap();
        let passages = sample_passages();

        // Act
        index
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();
        let first = server.requests.lock().unwrap().clone();
        index
            .replace(&key, "app/rooms/r1", 1_700_000_000_000, &passages)
            .await
            .unwrap();
        let all = server.requests.lock().unwrap().clone();

        // Assert: the collection is created only when missing, with payload indexes
        let collection = format!("/collections/{COLLECTION}");
        let created: Vec<&Recorded> = all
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
        let index_requests: Vec<&Recorded> = all
            .iter()
            .filter(|request| request.uri == format!("{collection}/index"))
            .collect();
        let fields: Vec<&str> = index_requests
            .iter()
            .filter_map(|request| request.body["field_name"].as_str())
            .collect();
        for field in ["app", "recording_id", "scopes", "recorded_at"] {
            assert!(fields.contains(&field), "{field}");
        }
        let app_index = index_requests
            .iter()
            .find(|request| request.body["field_name"] == "app")
            .unwrap();
        assert_eq!(
            app_index.body["field_schema"],
            json!({"type": "keyword", "is_tenant": true})
        );

        // Assert: the embedding request carries the document prompts without auth for http
        let embeddings: Vec<&Recorded> = first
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

        // Assert: delete by recording_id happens before the upsert
        let delete_uri = format!("{collection}/points/delete?wait=true");
        let upsert_uri = format!("{collection}/points?wait=true");
        let delete = first
            .iter()
            .find(|request| request.method == "POST" && request.uri == delete_uri)
            .unwrap();
        let must = delete.body["filter"]["must"].as_array().unwrap();
        assert!(must.iter().any(|clause| {
            clause["key"] == "recording_id" && clause["match"]["value"] == "rec-1"
        }));
        let delete_at = first
            .iter()
            .position(|request| request.method == "POST" && request.uri == delete_uri)
            .unwrap();
        let upsert_at = first
            .iter()
            .position(|request| request.method == "PUT" && request.uri == upsert_uri)
            .unwrap();
        assert!(delete_at < upsert_at);

        // Assert: payloads, scopes and vectors
        let upsert = &first[upsert_at];
        let points = upsert.body["points"].as_array().unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(
            points[0]["payload"],
            json!({
                "app": "app",
                "recording_id": "rec-1",
                "room": "app/rooms/r1",
                "scopes": ["app", "app/rooms", "app/rooms/r1"],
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

        // Assert: the second replace skips the collection GET's create and upserts the same points
        let second = &all[first.len()..];
        let second_upsert = second
            .iter()
            .find(|request| request.method == "PUT" && request.uri == upsert_uri)
            .unwrap();
        assert_eq!(second_upsert.body, upsert.body);
        assert_eq!(
            second
                .iter()
                .filter(|request| request.method == "GET" && request.uri == collection)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn embeds_passages_in_batches_of_at_most_32() {
        // Arrange
        let server = fake_server(EMBEDDING_DIMENSIONS).await;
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
    async fn replace_with_no_passages_still_deletes_the_recordings_points() {
        // Arrange
        let server = fake_server(EMBEDDING_DIMENSIONS).await;
        let index = index(&server);
        let key = RecordingKey::new("app", "rec-3").unwrap();

        // Act
        index.replace(&key, "app/room", 0, &[]).await.unwrap();

        // Assert
        let requests = server.requests.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .any(|request| request.uri.ends_with("/points/delete?wait=true"))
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
        let server = fake_server(EMBEDDING_DIMENSIONS - 1).await;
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
        // Arrange: records missing M, speaker or text, plus two valid ones
        let server = fake_server(EMBEDDING_DIMENSIONS).await;
        let search = index(&server);
        let documents = json!([
            {"M": 1_000, "data": {"speaker": "alice", "text": "hello"}},
            {"data": {"speaker": "alice", "text": "no time"}},
            {"M": 2_000, "data": {"speaker": "bob"}},
            {"M": 3_000, "data": {"speaker": "bob", "text": "world"}},
        ]);
        let transcript = vec![stored_object(7, 0, documents.to_string())];
        let (store, _) = stored_room(vec![
            (
                "anon/room/alice",
                vec![vec![("video", vec![stored_object(0, 0, "frame")])]],
            ),
            (
                "anon/room/bots/transcriber",
                vec![vec![("transcript", transcript)]],
            ),
        ])
        .await;
        let key = RecordingKey::new("anon", "id").unwrap();
        store
            .write_state(&RoomRecord {
                format: RecordingFormat::Moq,
                ..room_record(RoomState::Finished)
            })
            .await
            .unwrap();

        // Act
        index_recording(&store, &key, &search).await.unwrap();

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
                let input: Vec<(u64, &str, &str)> = lines
                    .iter()
                    .map(|line| (line.start_ms, line.speaker.as_str(), line.text.as_str()))
                    .collect();

                // Act
                let result = passages(&input);

                // Assert: every input line appears once, in order, under its speaker
                let mut flat = Vec::new();
                let mut offsets = Vec::new();
                for passage in &result {
                    offsets.push(flat.len());
                    for text in passage.text.split('\n') {
                        flat.push((passage.speaker.as_str(), text));
                    }
                }
                let expected: Vec<(&str, &str)> = lines
                    .iter()
                    .map(|line| (line.speaker.as_str(), line.text.as_str()))
                    .collect();
                prop_assert_eq!(&flat, &expected);

                // Assert: start_ms is the first line's M and is non-decreasing
                for (passage, &offset) in result.iter().zip(&offsets) {
                    prop_assert_eq!(passage.start_ms, lines[offset].start_ms);
                }
                prop_assert!(
                    result
                        .windows(2)
                        .all(|pair| pair[0].start_ms <= pair[1].start_ms)
                );

                // Assert: caps hold unless the passage is a single line
                for (passage, &offset) in result.iter().zip(&offsets) {
                    let line_count = passage.text.split('\n').count();
                    if line_count > 1 {
                        prop_assert!(passage.text.chars().count() <= MAX_PASSAGE_CHARS);
                        let last = offset + line_count - 1;
                        prop_assert!(lines[last].start_ms - passage.start_ms <= MAX_PASSAGE_MS);
                    }
                }
            }
        }
    }
}
