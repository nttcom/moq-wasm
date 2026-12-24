use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use object_store::{
    ObjectMeta, ObjectStore, ObjectStoreExt, ObjectStoreScheme, PutPayload,
    gcp::{GcpCredentialProvider, GoogleCloudStorageBuilder},
    path::Path,
    signer::{Method, Signer},
};
use serde::{Serialize, de::DeserializeOwned};
use url::Url;

use crate::{
    bot_recordings::BotAccess,
    manifest::{MANIFEST_NAME, Manifest},
    room_state::{JobState, RecordingFormat, RoomRecord},
    transcript::{TRANSCRIPT_FILE_NAME, Transcript},
};

/// Everything of an app lives under `<app>/`: `state/<id>.json`,
/// `state/<id>.composite.json`, `state/<id>.transcript.json`,
/// `state/<id>.key.json`, `rooms/<namespace prefix>/<id>` and the files under
/// `recordings/<id>/`. A namespace prefix is one path element (its `/`
/// percent-encoded), so the room `anon/a` and the room `anon/a/b` never nest
/// in a directory store.
#[derive(Clone)]
pub(crate) struct RecordingStore {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
    signer: Option<Arc<dyn Signer>>,
}

/// Well above a UUID app id and a recording id.
const MAX_KEY_PART_BYTES: usize = 80;

/// A recording within its app, the first element of its room. Neither part is
/// empty, so every key built from it stays under `<app>/`, and neither is long
/// enough to fail as a file name. The id holds only ASCII letters, digits and
/// `-`, so it names no other object of `<app>/state/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RecordingKey {
    app: String,
    id: String,
}

impl RecordingKey {
    pub(crate) fn new(app: &str, id: &str) -> Option<Self> {
        let app_fits = !app.is_empty() && app.len() <= MAX_KEY_PART_BYTES;
        let id_fits = !id.is_empty()
            && id.len() <= MAX_KEY_PART_BYTES
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        (app_fits && id_fits).then(|| Self {
            app: app.to_string(),
            id: id.to_string(),
        })
    }

    pub(crate) fn in_room(namespace_prefix: &str, id: &str) -> Option<Self> {
        Self::new(app_of(namespace_prefix), id)
    }

    pub(crate) fn app(&self) -> &str {
        &self.app
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredFile {
    pub(crate) name: String,
    pub(crate) size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordingFiles {
    pub(crate) files: Vec<StoredFile>,
    pub(crate) cover_frame: Option<String>,
}

/// The bucket of a `gs://` URL, the only store a token can be narrowed for.
pub(crate) fn gcs_bucket(url: &Url) -> Option<&str> {
    url.host_str().filter(|_| url.scheme() == "gs")
}

pub(crate) async fn get_json<T: DeserializeOwned>(
    store: &dyn ObjectStore,
    key: &Path,
) -> Result<Option<T>> {
    get(store, key)
        .await?
        .map(|bytes| serde_json::from_slice(&bytes).with_context(|| format!("malformed {key}")))
        .transpose()
}

async fn get(store: &dyn ObjectStore, key: &Path) -> Result<Option<bytes::Bytes>> {
    match store.get(key).await {
        Ok(object) => Ok(Some(object.bytes().await?)),
        Err(object_store::Error::NotFound { .. }) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {key}")),
    }
}

impl RecordingStore {
    pub(crate) fn open(url: &Url) -> Result<Self> {
        let (store, prefix) = object_store::parse_url_opts(url, std::env::vars())
            .with_context(|| format!("cannot use {url} as the recording store"))?;
        let signer: Option<Arc<dyn Signer>> = match gcs_bucket(url) {
            Some(bucket) => Some(Arc::new(
                GoogleCloudStorageBuilder::from_env()
                    .with_bucket_name(bucket)
                    .build()?,
            )),
            None => None,
        };
        Ok(Self {
            store: Arc::from(store),
            prefix,
            signer,
        })
    }

    /// The `gs://` store of `url`, authorized by `credentials` alone and never
    /// by the account of the workload: `object_store` looks for none of its own
    /// when given explicit ones. It cannot sign URLs.
    pub(crate) fn scoped(
        url: &Url,
        builder: GoogleCloudStorageBuilder,
        credentials: GcpCredentialProvider,
    ) -> Result<Self> {
        let bucket =
            gcs_bucket(url).with_context(|| format!("{url} is not a gs:// recording store"))?;
        let (_, prefix) = ObjectStoreScheme::parse(url)
            .with_context(|| format!("cannot use {url} as the recording store"))?;
        let store = builder
            .with_bucket_name(bucket)
            .with_credentials(credentials)
            .build()?;
        Ok(Self {
            store: Arc::new(store),
            prefix,
            signer: None,
        })
    }

    pub(crate) fn object_store(&self) -> Arc<dyn ObjectStore> {
        Arc::clone(&self.store)
    }

    pub(crate) fn recording_dir(&self, key: &RecordingKey) -> Path {
        self.app_dir(&key.app)
            .join("recordings")
            .join(key.id.as_str())
    }

    pub(crate) async fn write_state(&self, record: &RoomRecord) -> Result<()> {
        let key = record_key(record)?;
        self.put_json(&self.state_key(&key, "json"), record).await
    }

    /// `None` also when the stored room belongs to another app, as on a
    /// case-insensitive directory store where `App` and `app` share a folder.
    pub(crate) async fn read_state(&self, key: &RecordingKey) -> Result<Option<RoomRecord>> {
        let record: Option<RoomRecord> = self.get_json(&self.state_key(key, "json")).await?;
        Ok(record.filter(|record| record_key(record).is_ok_and(|stored| stored == *key)))
    }

    pub(crate) async fn write_composite(&self, key: &RecordingKey, state: &JobState) -> Result<()> {
        self.write_job_state(key, "composite.json", state).await
    }

    pub(crate) async fn read_composite(&self, key: &RecordingKey) -> Result<Option<JobState>> {
        self.read_job_state(key, "composite.json").await
    }

    pub(crate) async fn write_transcript_state(
        &self,
        key: &RecordingKey,
        state: &JobState,
    ) -> Result<()> {
        self.write_job_state(key, "transcript.json", state).await
    }

    pub(crate) async fn read_transcript_state(
        &self,
        key: &RecordingKey,
    ) -> Result<Option<JobState>> {
        self.read_job_state(key, "transcript.json").await
    }

    /// Whether the recording's manifest, which the recording job uploads last,
    /// is in the store.
    pub(crate) async fn has_manifest(&self, key: &RecordingKey) -> Result<bool> {
        let path = self.recording_dir(key).join(MANIFEST_NAME);
        match self.store.head(&path).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(error) => Err(error).with_context(|| format!("cannot read {path}")),
        }
    }

    pub(crate) async fn write_bot_access(
        &self,
        key: &RecordingKey,
        access: &BotAccess,
    ) -> Result<()> {
        self.put_json(&self.state_key(key, "key.json"), access)
            .await
    }

    pub(crate) async fn read_bot_access(&self, key: &RecordingKey) -> Result<Option<BotAccess>> {
        self.get_json(&self.state_key(key, "key.json")).await
    }

    pub(crate) async fn write_transcript(
        &self,
        key: &RecordingKey,
        transcript: &Transcript,
    ) -> Result<()> {
        self.put_json(
            &self.recording_dir(key).join(TRANSCRIPT_FILE_NAME),
            transcript,
        )
        .await
    }

    pub(crate) async fn read_transcript(&self, key: &RecordingKey) -> Result<Option<Transcript>> {
        self.get_json(&self.recording_dir(key).join(TRANSCRIPT_FILE_NAME))
            .await
    }

    async fn write_job_state(
        &self,
        key: &RecordingKey,
        file: &str,
        state: &JobState,
    ) -> Result<()> {
        self.put_json(&self.state_key(key, file), state).await
    }

    async fn read_job_state(&self, key: &RecordingKey, file: &str) -> Result<Option<JobState>> {
        self.get_json(&self.state_key(key, file)).await
    }

    /// Refused when it names a file outside the recording's own directory.
    pub(crate) async fn read_manifest(&self, key: &RecordingKey) -> Result<Manifest> {
        let directory = self.recording_dir(key);
        let manifest: Manifest = self
            .get_json(&directory.clone().join(MANIFEST_NAME))
            .await?
            .with_context(|| format!("recording {} has no manifest", key.id))?;
        for member in &manifest.members {
            for file in member.files.iter().chain(&member.screen_share) {
                ensure!(
                    Path::parse(&file.key).is_ok_and(|named| named.prefix_matches(&directory)),
                    "the manifest of recording {} names a file outside it: {}",
                    key.id,
                    file.key
                );
            }
        }
        Ok(manifest)
    }

    pub(crate) async fn add_to_room(&self, record: &RoomRecord) -> Result<()> {
        let key = record_key(record)?;
        let marker = self
            .room_dir(&key.app, &record.namespace_prefix)
            .join(key.id.as_str());
        self.store
            .put(&marker, PutPayload::new())
            .await
            .with_context(|| format!("cannot write {marker}"))?;
        Ok(())
    }

    /// Undoes `write_state`, `write_bot_access` and `add_to_room` for a
    /// recording that never joined its room.
    pub(crate) async fn remove_recording(&self, record: &RoomRecord) -> Result<()> {
        let key = record_key(record)?;
        let marker = self
            .room_dir(&key.app, &record.namespace_prefix)
            .join(key.id.as_str());
        let state = self.state_key(&key, "json");
        let access = self.state_key(&key, "key.json");
        // The state first: a listing skips a room marker without one.
        for path in [state, access, marker] {
            match self.store.delete(&path).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
                Err(error) => return Err(error).with_context(|| format!("cannot delete {path}")),
            }
        }
        Ok(())
    }

    pub(crate) async fn room_recordings(
        &self,
        namespace_prefix: &str,
    ) -> Result<Vec<RecordingKey>> {
        let app = app_of(namespace_prefix);
        if app.is_empty() {
            return Ok(Vec::new());
        }
        let listed = self
            .store
            .list_with_delimiter(Some(&self.room_dir(app, namespace_prefix)))
            .await?;
        Ok(listed
            .objects
            .iter()
            .filter_map(|object| RecordingKey::new(app, object.location.filename()?))
            .collect())
    }

    /// Newest first: an id starts with the Unix milliseconds it was minted at.
    pub(crate) async fn app_recordings(&self, app: &str) -> Result<Vec<RecordingKey>> {
        let listed = self
            .store
            .list_with_delimiter(Some(&self.app_dir(app).join("recordings")))
            .await?;
        let mut keys: Vec<RecordingKey> = listed
            .common_prefixes
            .iter()
            .filter_map(|prefix| RecordingKey::new(app, prefix.filename()?))
            .collect();
        keys.sort_unstable_by(|a, b| b.id.cmp(&a.id));
        Ok(keys)
    }

    /// A MoQ archive holds no MP4 file but many chunk directories, so only its
    /// frames are listed.
    pub(crate) async fn recording_files(
        &self,
        key: &RecordingKey,
        format: RecordingFormat,
    ) -> Result<RecordingFiles> {
        let prefix = self.recording_dir(key);
        let listed = match format {
            RecordingFormat::Mp4 => prefix.clone(),
            RecordingFormat::Moq => prefix.clone().join("frames"),
        };
        let mut files = Vec::new();
        let mut frames = Vec::new();
        for object in self.list_recursively(&listed).await? {
            let Some(parts) = object.location.prefix_match(&prefix) else {
                continue;
            };
            let parts: Vec<String> = parts.map(|part| part.as_ref().to_string()).collect();
            match object.location.extension() {
                Some("mp4") => files.push(StoredFile {
                    name: parts.join("/"),
                    size_bytes: object.size,
                }),
                Some("jpg") if parts.len() == 2 && parts[0] == "frames" => {
                    frames.push(parts[1].clone());
                }
                _ => {}
            }
        }
        files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let cover_frame = cover_frame_name(&frames).map(str::to_string);
        Ok(RecordingFiles { files, cover_frame })
    }

    pub(crate) async fn file_url(
        &self,
        key: &RecordingKey,
        name: &str,
        expires_in: Duration,
    ) -> Result<Option<url::Url>> {
        let prefix = self.recording_dir(key);
        let Ok(file) = Path::parse(format!("{prefix}/{name}")) else {
            return Ok(None);
        };
        if !file.prefix_matches(&prefix) || file.extension() != Some("mp4") {
            return Ok(None);
        }
        match self.store.head(&file).await {
            Ok(_) => {}
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("cannot read {file}")),
        }
        let signer = self.signer.as_ref().context("the store cannot sign URLs")?;
        Ok(Some(
            signer.signed_url(Method::GET, &file, expires_in).await?,
        ))
    }

    /// `None` for a name that is not one path element, so a frame name can
    /// never leave the recording's `frames/` directory.
    pub(crate) fn frame_key(&self, key: &RecordingKey, name: &str) -> Option<Path> {
        valid_frame_name(name).then(|| self.recording_dir(key).join("frames").join(name))
    }

    pub(crate) async fn write_frame(
        &self,
        key: &RecordingKey,
        name: &str,
        jpeg: &[u8],
    ) -> Result<String> {
        let path = self
            .frame_key(key, name)
            .with_context(|| format!("invalid frame name {name:?}"))?;
        self.store
            .put(&path, PutPayload::from(jpeg.to_vec()))
            .await
            .with_context(|| format!("cannot write {path}"))?;
        Ok(name.to_string())
    }

    pub(crate) async fn read_frame(
        &self,
        key: &RecordingKey,
        name: &str,
    ) -> Result<Option<bytes::Bytes>> {
        let Some(path) = self.frame_key(key, name) else {
            return Ok(None);
        };
        self.get(&path).await
    }

    async fn list_recursively(&self, prefix: &Path) -> Result<Vec<ObjectMeta>> {
        let mut pending = vec![prefix.clone()];
        let mut objects = Vec::new();
        while let Some(directory) = pending.pop() {
            let listed = self.store.list_with_delimiter(Some(&directory)).await?;
            objects.extend(listed.objects);
            pending.extend(listed.common_prefixes);
        }
        Ok(objects)
    }

    async fn put_json(&self, key: &Path, value: &impl Serialize) -> Result<()> {
        let json = serde_json::to_value(value)?.to_string();
        self.store
            .put(key, PutPayload::from(json))
            .await
            .with_context(|| format!("cannot write {key}"))?;
        Ok(())
    }

    async fn get_json<T: DeserializeOwned>(&self, key: &Path) -> Result<Option<T>> {
        get_json(&*self.store, key).await
    }

    async fn get(&self, key: &Path) -> Result<Option<bytes::Bytes>> {
        get(&*self.store, key).await
    }

    /// `app` is not empty: an empty one would put its keys beside the apps.
    fn app_dir(&self, app: &str) -> Path {
        self.prefix.clone().join(app)
    }

    fn state_key(&self, key: &RecordingKey, extension: &str) -> Path {
        self.app_dir(&key.app)
            .join("state")
            .join(format!("{}.{extension}", key.id))
    }

    fn room_dir(&self, app: &str, namespace_prefix: &str) -> Path {
        self.app_dir(app).join("rooms").join(namespace_prefix)
    }
}

pub(crate) const MAX_FRAME_NAME_BYTES: usize = 200;

pub(crate) fn valid_frame_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name.len() <= MAX_FRAME_NAME_BYTES
        && !name.contains('/')
        && !name.contains("..")
}

/// Picks the stored frame at index `len / 10` after ordering by the leading
/// start time in milliseconds, skipping the opening frames that are often black.
fn cover_frame_name(names: &[String]) -> Option<&str> {
    let mut ordered: Vec<&String> = names.iter().collect();
    ordered.sort_by_key(|name| (leading_ms(name), name.as_str()));
    ordered.get(ordered.len() / 10).map(|name| name.as_str())
}

fn leading_ms(name: &str) -> u64 {
    name.split_once('-')
        .and_then(|(ms, _)| ms.parse().ok())
        .unwrap_or(u64::MAX)
}

fn app_of(namespace_prefix: &str) -> &str {
    namespace_prefix.split('/').next().unwrap_or_default()
}

fn record_key(record: &RoomRecord) -> Result<RecordingKey> {
    RecordingKey::in_room(&record.namespace_prefix, &record.id)
        .with_context(|| format!("the room {:?} names no app", record.namespace_prefix))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use http_server::{HttpServer, empty_response};
    use hyper::{
        StatusCode,
        header::{AUTHORIZATION, ETAG, HeaderValue},
    };
    use object_store::{ClientOptions, StaticCredentialProvider, gcp::GcpCredential};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{
        recording::Layout,
        room_state::{MemberStatus, RoomState},
        test_support::scratch_dir,
    };
    use serde_json::json;

    /// The path and `Authorization` of each request.
    type Requests = Arc<Mutex<Vec<(String, Option<String>)>>>;

    fn record() -> RoomRecord {
        RoomRecord {
            id: "1700000000000-a1b2c3".to_string(),
            namespace_prefix: "anon/research".to_string(),
            layout: Layout::Combined,
            format: RecordingFormat::Mp4,
            composite: false,
            transcribe: None,
            transcribe_language: "ja".to_string(),
            state: RoomState::Recording,
            members: vec![MemberStatus {
                namespace: "anon/research/ucchy".to_string(),
                started_at_ms: 1_700_000_000_100,
                finished: false,
                error: None,
            }],
            updated_at_ms: 1_700_000_000_000,
        }
    }

    fn key(app: &str, id: &str) -> RecordingKey {
        RecordingKey::new(app, id).unwrap()
    }

    /// The files under `dir`, relative to it, sorted.
    fn files_under(dir: &std::path::Path) -> Vec<String> {
        let mut pending = vec![dir.to_path_buf()];
        let mut files = Vec::new();
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let relative = path.strip_prefix(dir).unwrap();
                    files.push(relative.to_string_lossy().into_owned());
                }
            }
        }
        files.sort();
        files
    }

    #[tokio::test]
    async fn keeps_everything_of_a_recording_under_its_app() {
        // Arrange
        let dir = scratch_dir();
        let store = RecordingStore::open(&Url::from_directory_path(&dir).unwrap()).unwrap();
        let record = record();
        let recording = key("anon", &record.id);

        // Act
        store.write_state(&record).await.unwrap();
        store
            .write_composite(&recording, &JobState::Done)
            .await
            .unwrap();
        store
            .write_transcript_state(&recording, &JobState::Done)
            .await
            .unwrap();
        store
            .write_transcript(
                &recording,
                &Transcript {
                    version: 1,
                    asr: "cohere-transcribe-2".to_string(),
                    origin_unix_us: 0,
                    segments: Vec::new(),
                },
            )
            .await
            .unwrap();
        store.add_to_room(&record).await.unwrap();
        store
            .object_store()
            .put(
                &store.recording_dir(&recording).join("manifest.json"),
                PutPayload::from_static(b"{}"),
            )
            .await
            .unwrap();

        // Assert
        let files = files_under(&dir);
        let read = store.read_state(&recording).await.unwrap();
        let listed = store.room_recordings("anon/research").await.unwrap();
        let from_another_app = store.read_state(&key("other", &record.id)).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            files,
            [
                "anon/recordings/1700000000000-a1b2c3/manifest.json",
                "anon/recordings/1700000000000-a1b2c3/transcript.json",
                "anon/rooms/anon%2Fresearch/1700000000000-a1b2c3",
                "anon/state/1700000000000-a1b2c3.composite.json",
                "anon/state/1700000000000-a1b2c3.json",
                "anon/state/1700000000000-a1b2c3.transcript.json",
            ]
        );
        assert_eq!(read, Some(record));
        assert_eq!(listed, [recording]);
        assert_eq!(from_another_app.unwrap(), None);
    }

    #[tokio::test]
    async fn a_state_stored_for_another_app_is_not_read() {
        // Arrange: the state of `other`'s room sits where `anon`'s would, as when two app names share a folder
        let dir = scratch_dir();
        let store = RecordingStore::open(&Url::from_directory_path(&dir).unwrap()).unwrap();
        let record = RoomRecord {
            namespace_prefix: "other/research".to_string(),
            ..record()
        };
        let recording = key("anon", &record.id);
        store
            .put_json(&store.state_key(&recording, "json"), &record)
            .await
            .unwrap();

        // Act
        let read = store.read_state(&recording).await;

        // Assert
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(read.unwrap(), None);
    }

    #[tokio::test]
    async fn an_app_name_cannot_leave_its_directory() {
        // Arrange: apps that name a path, each in a directory store inside `dir`
        let dir = scratch_dir();
        let root = dir.join("store");
        let store = RecordingStore::open(&Url::from_directory_path(&root).unwrap()).unwrap();
        let apps = [".", "..", "%2E%2E", "a%2Fb", "a\\b"];

        // Act
        for app in apps {
            let record = RoomRecord {
                namespace_prefix: format!("{app}/room"),
                ..record()
            };
            store.write_state(&record).await.unwrap();
        }
        let empty = RoomRecord {
            namespace_prefix: "/room".to_string(),
            ..record()
        };
        let empty_written = store.write_state(&empty).await;

        // Assert: one directory per app inside the store, and nothing beside it
        let outside = std::fs::read_dir(&dir).unwrap().count();
        let files = files_under(&root);
        let mut read = Vec::new();
        for app in apps {
            read.push(store.read_state(&key(app, &record().id)).await.unwrap());
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(outside, 1);
        assert_eq!(
            files,
            [
                "%252E%252E/state/1700000000000-a1b2c3.json",
                "%2E%2E/state/1700000000000-a1b2c3.json",
                "%2E/state/1700000000000-a1b2c3.json",
                "a%252Fb/state/1700000000000-a1b2c3.json",
                "a%5Cb/state/1700000000000-a1b2c3.json",
            ]
        );
        assert!(read.iter().all(Option::is_some));
        assert!(empty_written.is_err());
        assert_eq!(RecordingKey::new("", "id"), None);
        assert_eq!(RecordingKey::new("app", ""), None);
    }

    #[tokio::test]
    async fn lists_an_apps_recordings_newest_first_with_their_mp4_files() {
        // Arrange
        let store = RecordingStore::open(&Url::parse("memory:///").unwrap()).unwrap();
        let put = |key: Path, bytes: &'static [u8]| {
            let store = store.object_store();
            async move { store.put(&key, PutPayload::from(bytes)).await.unwrap() }
        };
        let older = key("app", "1700000000000-000001");
        let newer = key("app", "1700000001000-000002");
        put(
            store
                .recording_dir(&older)
                .join("app")
                .join("room")
                .join("alice")
                .join("10-1.mp4"),
            b"12345",
        )
        .await;
        put(store.recording_dir(&older).join("manifest.json"), b"{}").await;
        put(store.recording_dir(&newer).join("composite.mp4"), b"1").await;
        put(
            store
                .recording_dir(&key("other", "1700000002000-000003"))
                .join("a.mp4"),
            b"1",
        )
        .await;
        store
            .write_state(&RoomRecord {
                id: "1700000003000-000004".to_string(),
                namespace_prefix: "app/room".to_string(),
                ..record()
            })
            .await
            .unwrap();

        // Act
        let keys = store.app_recordings("app").await.unwrap();
        let files = store
            .recording_files(&older, RecordingFormat::Mp4)
            .await
            .unwrap();

        // Assert: a recording with state but no files yet is not listed
        assert_eq!(keys, [newer, older]);
        assert_eq!(
            files,
            RecordingFiles {
                files: vec![StoredFile {
                    name: "app/room/alice/10-1.mp4".to_string(),
                    size_bytes: 5,
                }],
                cover_frame: None,
            }
        );
    }

    #[test]
    fn cover_frame_orders_by_numeric_start_time_and_takes_index_len_over_ten() {
        // Arrange: unsorted start times with 3, 4, and 5 digits
        let starts = [
            10000_u64, 900, 20000, 1000, 2000, 3000, 4000, 5000, 6000, 7000, 8000, 9000, 30000,
            11000, 12000, 13000, 14000, 15000, 16000, 17000,
        ];
        let names = |len: usize| -> Vec<String> {
            starts[..len]
                .iter()
                .map(|ms| format!("{ms}-camera.jpg"))
                .collect()
        };

        // Act / Assert: len / 10 changes at 10 and 20, and sorting is numeric
        for (len, expected) in [
            (9, Some("900-camera.jpg")),
            (10, Some("1000-camera.jpg")),
            (19, Some("1000-camera.jpg")),
            (20, Some("2000-camera.jpg")),
        ] {
            assert_eq!(cover_frame_name(&names(len)), expected, "len {len}");
        }
        assert_eq!(cover_frame_name(&[]), None);
        assert_eq!(
            cover_frame_name(&["5000-a.jpg".to_string()]),
            Some("5000-a.jpg")
        );
    }

    #[tokio::test]
    async fn a_manifest_naming_a_file_outside_its_recording_is_refused() {
        // Arrange
        let store = RecordingStore::open(&Url::parse("memory:///").unwrap()).unwrap();
        let own = key("anon", "1");
        let manifest_of = |file: &str| {
            let file = json!({ "key": file, "capture_origin_us": 1 });
            json!({ "members": [{ "namespace": "anon/room/a", "files": [], "screen_share_files": [file] }] })
        };

        for (file, accepted) in [
            ("anon/recordings/1/anon/room/a/1.mp4", true),
            ("anon/recordings/2/a.mp4", false),
            ("other/recordings/1/a.mp4", false),
            ("anon/recordings/10/a.mp4", false),
            ("anon/recordings/1/../2/a.mp4", false),
        ] {
            let path = store.recording_dir(&own).join(MANIFEST_NAME);
            let manifest = manifest_of(file).to_string();
            let objects = store.object_store();
            objects.put(&path, manifest.into()).await.unwrap();

            // Act
            let read = store.read_manifest(&own).await;

            // Assert
            assert_eq!(read.is_ok(), accepted, "{file}");
        }
    }

    #[tokio::test]
    async fn a_scoped_store_authorizes_with_the_given_credentials_alone() {
        // Arrange: a bucket endpoint collecting what each request authorizes with
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests: Requests = Arc::default();
        let seen = Arc::clone(&requests);
        let _server = HttpServer::run(listener, move |request, _| {
            let authorization = request
                .headers()
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let path = request.uri().path().to_string();
            seen.lock().unwrap().push((path, authorization));
            let mut response = empty_response(StatusCode::OK);
            response
                .headers_mut()
                .insert(ETAG, HeaderValue::from_static("\"1\""));
            async move { response }
        });
        let builder = GoogleCloudStorageBuilder::new()
            .with_base_url(&endpoint)
            .with_client_options(ClientOptions::new().with_allow_http(true));
        let token = GcpCredential {
            bearer: "scoped-token".to_string(),
        };
        let credentials = Arc::new(StaticCredentialProvider::new(token));
        let url = Url::parse("gs://bucket").unwrap();
        let store = RecordingStore::scoped(&url, builder, credentials).unwrap();

        // Act
        store
            .object_store()
            .put(&Path::from("a.mp4"), PutPayload::from_static(b"1"))
            .await
            .unwrap();

        // Assert
        assert_eq!(
            *requests.lock().unwrap(),
            [(
                "/bucket/a%2Emp4".to_string(),
                Some("Bearer scoped-token".to_string())
            )]
        );
    }

    #[test]
    fn a_scoped_store_keeps_the_prefix_of_its_url() {
        // Arrange
        let credentials = Arc::new(StaticCredentialProvider::new(GcpCredential {
            bearer: String::new(),
        }));
        let gs = Url::parse("gs://bucket/some/prefix").unwrap();
        let file = Url::parse("file:///tmp/store").unwrap();

        // Act
        let builder = GoogleCloudStorageBuilder::new;
        let store = RecordingStore::scoped(&gs, builder(), credentials.clone()).unwrap();
        let directory = RecordingStore::scoped(&file, builder(), credentials);

        // Assert
        assert_eq!(
            store.recording_dir(&key("anon", "1")).as_ref(),
            "some/prefix/anon/recordings/1"
        );
        assert!(directory.is_err());
        assert_eq!(gcs_bucket(&gs), Some("bucket"));
        assert_eq!(gcs_bucket(&file), None);
    }

    #[tokio::test]
    async fn signs_only_an_mp4_file_of_the_recording() {
        // Arrange: a memory store, which cannot sign
        let store = RecordingStore::open(&Url::parse("memory:///").unwrap()).unwrap();
        let prefix = store.recording_dir(&key("app", "1"));
        for name in ["a.mp4", "manifest.json"] {
            store
                .object_store()
                .put(&prefix.clone().join(name), PutPayload::from_static(b"1"))
                .await
                .unwrap();
        }
        store
            .object_store()
            .put(
                &store.recording_dir(&key("app", "2")).join("b.mp4"),
                PutPayload::from_static(b"1"),
            )
            .await
            .unwrap();
        let url = |name: &'static str| {
            let store = store.clone();
            async move {
                store
                    .file_url(&key("app", "1"), name, Duration::from_secs(60))
                    .await
            }
        };

        // Act / Assert
        assert!(url("missing.mp4").await.unwrap().is_none());
        assert!(url("manifest.json").await.unwrap().is_none());
        assert!(url("../2/b.mp4").await.unwrap().is_none());
        assert!(url("a.mp4").await.is_err());
    }

    #[test]
    fn frame_names_are_one_bounded_path_element() {
        // Act / Assert
        assert!(valid_frame_name("1000-a.jpg"));
        assert!(valid_frame_name(&"a".repeat(MAX_FRAME_NAME_BYTES)));
        assert!(!valid_frame_name(""));
        assert!(!valid_frame_name("."));
        assert!(!valid_frame_name("a/b.jpg"));
        assert!(!valid_frame_name("a..b.jpg"));
        assert!(!valid_frame_name(&"a".repeat(MAX_FRAME_NAME_BYTES + 1)));
    }
}
