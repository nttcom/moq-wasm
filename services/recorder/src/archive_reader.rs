use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path as LocalPath, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use mediapack::{
    MediaEvent,
    loc::{self, LocObject},
};
use moqt::object::{ExtensionHeaders, ForwardingPreference, Location, Object, ObjectStatus};
use msf::{CATALOG_TRACK_NAME, Catalog, KnownTrackRole};
use object_store::{ObjectStore, ObjectStoreExt, path::Path};
use serde_json::Value;
use transcode::EventSource;

use crate::{
    archive_chunks::{MAX_CHUNK_BYTES, digest},
    recorder::Content,
    room_recording::TRANSCRIBER_MEMBER,
    store::{self, RecordingKey, RecordingStore},
    transcript::{TRANSCRIPT_FILE_NAME, Transcript},
};

const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// The JSON documents of one track are held in memory together.
const MAX_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;
/// The chunk indexes read for one range are held in memory together.
const MAX_RANGE_INDEX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TRACKS: usize = 256;

/// Why a recording cannot be opened to be read or replayed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OpenError {
    /// The manifest names a draft of its tracks' contents that this build cannot read.
    #[error("the recording uses {spec} {recorded}, but this build reads {spec} {supported}")]
    UnsupportedDraft {
        spec: &'static str,
        recorded: String,
        supported: &'static str,
    },
    /// Every namespace that could be replayed was left out for its catalog.
    #[error("nothing can be replayed: a catalog track is too large to read or cannot be parsed")]
    NoReadableCatalog,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// The `drafts` of a room manifest this build writes.
pub(crate) fn current_drafts() -> Value {
    serde_json::json!({ "msf": msf::MSF_VERSION, "loc": loc::LOC_VERSION })
}

/// A manifest that names no drafts is from before manifests did. It is read as
/// MSF draft-02 and LOC draft-04 whatever this build reads; its catalogs are
/// draft-01 when recorded before 2026-11-18, which [`StoredRecording::catalogs`]
/// reads too.
fn check_drafts(manifest: &Value) -> Result<(), OpenError> {
    for (field, spec, unnamed, supported) in [
        ("msf", "MSF", "draft-02", msf::MSF_VERSION),
        ("loc", "LOC", "draft-04", loc::LOC_VERSION),
    ] {
        let recorded = match &manifest["drafts"][field] {
            Value::Null => unnamed.to_string(),
            Value::String(draft) => draft.clone(),
            other => other.to_string(),
        };
        if recorded != supported {
            return Err(OpenError::UnsupportedDraft {
                spec,
                recorded,
                supported,
            });
        }
    }
    Ok(())
}

pub(crate) struct StoredTrack {
    pub(crate) namespace: String,
    pub(crate) source_namespace: String,
    pub(crate) content: Content,
    pub(crate) name: String,
    pub(crate) chunks: Vec<Value>,
    pub(crate) first: Location,
    pub(crate) last: Location,
}

impl StoredTrack {
    pub(crate) fn group_starts(&self) -> Result<BTreeMap<u64, GroupStart>> {
        let mut starts: BTreeMap<u64, GroupStart> = BTreeMap::new();
        for chunk in &self.chunks {
            for group in chunk["groups"]
                .as_array()
                .context("archive chunk lists no groups")?
            {
                let start = GroupStart {
                    object_id: integer(group, "object")?,
                    timestamp_us: group["timestamp_us"]
                        .as_str()
                        .map(str::parse)
                        .transpose()
                        .context("invalid group timestamp")?,
                };
                let group_id = integer(group, "group")?;
                if starts
                    .get(&group_id)
                    .is_none_or(|known| start.object_id < known.object_id)
                {
                    starts.insert(group_id, start);
                }
            }
        }
        Ok(starts)
    }

    pub(crate) fn timestamp_range_us(&self) -> Option<(u64, u64)> {
        let bounds = |field: &'static str| {
            self.chunks
                .iter()
                .filter_map(move |chunk| chunk[field].as_str()?.parse::<u64>().ok())
        };
        Some((
            bounds("timestamp_start_us").min()?,
            bounds("timestamp_end_us").max()?,
        ))
    }
}

#[derive(Debug)]
pub(crate) struct GroupStart {
    pub(crate) object_id: u64,
    pub(crate) timestamp_us: Option<u64>,
}

pub(crate) struct StoredRecording {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
    pub(crate) room: String,
    pub(crate) started_at_ms: u64,
    pub(crate) tracks: Vec<Arc<StoredTrack>>,
    pub(crate) transcriber: Vec<StoredTrack>,
}

pub(crate) struct StoredEntry {
    pub(crate) chunk: usize,
    pub(crate) value: Value,
    pub(crate) location: Location,
}

pub(crate) struct TrackChunks {
    start: Location,
    end: Location,
    chunks: Vec<ChunkFiles>,
}

struct ChunkFiles {
    first: Location,
    last: Location,
    data: PathBuf,
    index: PathBuf,
}

impl TrackChunks {
    /// Streams the track's normal objects in location order, reading and
    /// parsing overlapping chunks together.
    pub(crate) fn objects(self) -> TrackObjects {
        TrackObjects {
            start: self.start,
            end: self.end,
            chunks: self.chunks.into_iter().peekable(),
            pending: VecDeque::new(),
            data: Vec::new(),
            failed: false,
        }
    }
}

pub(crate) struct TrackObjects {
    start: Location,
    end: Location,
    chunks: std::iter::Peekable<std::vec::IntoIter<ChunkFiles>>,
    pending: VecDeque<PendingEntry>,
    data: Vec<Bytes>,
    failed: bool,
}

struct PendingEntry {
    data: usize,
    value: Value,
}

impl Iterator for TrackObjects {
    type Item = Result<Object>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            if let Some(entry) = self.pending.pop_front() {
                match decode_object(&entry.value, &self.data[entry.data]) {
                    Ok(object) if object.status == ObjectStatus::Normal => return Some(Ok(object)),
                    Ok(_) => continue,
                    Err(error) => {
                        self.failed = true;
                        return Some(Err(error));
                    }
                }
            }
            self.chunks.peek()?;
            if let Err(error) = self.load_run() {
                self.failed = true;
                return Some(Err(error));
            }
        }
    }
}

impl TrackObjects {
    /// Loads the next run of chunks whose location ranges overlap, so their
    /// objects can be sorted together in global location order.
    fn load_run(&mut self) -> Result<()> {
        let Some(first) = self.chunks.next() else {
            return Ok(());
        };
        let mut max_last = first.last;
        let mut run = vec![first];
        while let Some(next) = self.chunks.peek() {
            if next.first > max_last {
                break;
            }
            let chunk = self.chunks.next().expect("a peeked chunk exists");
            max_last = max_last.max(chunk.last);
            run.push(chunk);
        }
        let mut entries = Vec::new();
        let mut data = Vec::new();
        for chunk in &run {
            let values = chunk_entries(chunk, self.start, self.end)?;
            if values.is_empty() {
                continue;
            }
            let bytes = std::fs::read(&chunk.data)
                .with_context(|| format!("cannot read {}", chunk.data.display()))?;
            let data_index = data.len();
            data.push(Bytes::from(bytes));
            entries.extend(
                values
                    .into_iter()
                    .map(|(at, value)| (at, data_index, value)),
            );
        }
        entries.sort_by_key(|(at, _, _)| *at);
        self.data = data;
        self.pending = entries
            .into_iter()
            .map(|(_, data, value)| PendingEntry { data, value })
            .collect();
        Ok(())
    }
}

/// Streams the track's LOC objects through `demuxer`, reading one chunk at a
/// time from `dir` without holding the whole track in memory.
pub(crate) async fn track_loc_events(
    recording: &StoredRecording,
    track: &StoredTrack,
    demuxer: loc::Demuxer,
    dir: &LocalPath,
) -> Result<EventSource> {
    let chunks = recording.download_track_chunks(track, dir).await?;
    Ok(Box::new(LocEvents {
        demuxer,
        objects: chunks.objects(),
        pending: VecDeque::new(),
        failed: false,
    }))
}

struct LocEvents {
    demuxer: loc::Demuxer,
    objects: TrackObjects,
    pending: VecDeque<MediaEvent>,
    failed: bool,
}

impl Iterator for LocEvents {
    type Item = Result<MediaEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(Ok(event));
            }
            let object = match self.objects.next()? {
                Ok(object) => object,
                Err(error) => {
                    self.failed = true;
                    return Some(Err(error));
                }
            };
            let object = LocObject {
                extensions: loc::from_extension_headers(&object.extension_headers),
                payload: object.payload,
            };
            match self.demuxer.push(&object) {
                Ok(events) => self.pending.extend(events),
                Err(error) => {
                    self.failed = true;
                    return Some(Err(error));
                }
            }
        }
    }
}

fn chunk_entries(
    chunk: &ChunkFiles,
    start: Location,
    end: Location,
) -> Result<Vec<(Location, Value)>> {
    let index = std::fs::read(&chunk.index)
        .with_context(|| format!("cannot read {}", chunk.index.display()))?;
    ranged_entries(&index, (chunk.first, chunk.last), start, end)
}

fn ranged_entries(
    index: &[u8],
    (first, last): (Location, Location),
    start: Location,
    end: Location,
) -> Result<Vec<(Location, Value)>> {
    let values: Vec<Value> = serde_json::from_slice(index)?;
    ensure!(
        values.len() <= 4096,
        "archive chunk contains too many entries"
    );
    let mut entries = Vec::new();
    for value in values.into_iter().filter(|entry| entry["type"] == "object") {
        let at = location(&value)?;
        ensure!(
            at >= first && at <= last,
            "object is outside its indexed location range"
        );
        if in_fetch_range(at, start, end) {
            entries.push((at, value));
        }
    }
    Ok(entries)
}

impl StoredRecording {
    pub(crate) async fn open(
        store: &RecordingStore,
        recording_key: &RecordingKey,
        room: &str,
    ) -> Result<Self, OpenError> {
        Ok(Self::open_if_any(store, recording_key, room)
            .await?
            .context("recording contains no objects")?)
    }

    /// `None` when the recording has no tracks, as an empty MoQ room does.
    pub(crate) async fn open_if_any(
        store: &RecordingStore,
        recording_key: &RecordingKey,
        room: &str,
    ) -> Result<Option<Self>, OpenError> {
        let recording = Self {
            store: store.object_store(),
            prefix: store.recording_dir(recording_key),
            room: room.to_string(),
            started_at_ms: 0,
            tracks: Vec::new(),
            transcriber: Vec::new(),
        };
        let path = recording.prefix.clone().join("manifest.json");
        let manifest = recording.read(path.as_ref(), MAX_MANIFEST_BYTES).await?;
        let manifest: Value = serde_json::from_slice(&manifest).context("invalid manifest")?;
        check_drafts(&manifest)?;
        let recording = recording.load(&manifest, recording_key.id()).await?;
        Ok((!recording.tracks.is_empty()).then_some(recording))
    }

    async fn load(mut self, manifest: &Value, recording_id: &str) -> Result<Self> {
        ensure!(
            manifest["version"] == 2 && manifest["format"] == "moq",
            "unsupported recording format"
        );
        self.started_at_ms = integer(manifest, "started_at_ms")?;
        let members = manifest["members"]
            .as_array()
            .context("recording has no members")?;
        for member in members {
            let source_namespace = string(member, "namespace")?;
            let replay_prefix = member_replay_prefix(&self.room, recording_id, source_namespace)?;
            let is_transcriber = source_namespace == format!("{}/{TRANSCRIBER_MEMBER}", self.room);
            for (content, kind) in [
                ("camera", Content::Camera),
                ("screen_share", Content::ScreenShare),
            ] {
                let sources = member[content]
                    .as_array()
                    .context("member has no archive list")?;
                for (source_index, source) in sources.iter().enumerate() {
                    let key = source.as_str().context("archive key is not a string")?;
                    let bytes = self.read(key, MAX_MANIFEST_BYTES).await?;
                    let archive: Value = serde_json::from_slice(&bytes)?;
                    ensure!(
                        archive["version"] == 2 && archive["namespace"] == source_namespace,
                        "invalid broadcast archive"
                    );
                    for track in archive["tracks"]
                        .as_array()
                        .context("archive has no tracks")?
                    {
                        ensure!(
                            self.tracks.len() + self.transcriber.len() < MAX_TRACKS,
                            "recording has too many tracks"
                        );
                        let chunks = track["chunks"]
                            .as_array()
                            .context("track has no chunks")?
                            .clone();
                        ensure!(chunks.len() <= 100_000, "track has too many chunks");
                        let mut locations = Vec::new();
                        for chunk in &chunks {
                            if chunk["first"].is_null() && chunk["last"].is_null() {
                                ensure!(
                                    integer(chunk, "data_size")? == 0,
                                    "payload chunk has no object locations"
                                );
                                continue;
                            }
                            let first = location(&chunk["first"])?;
                            let last = location(&chunk["last"])?;
                            ensure!(first <= last, "chunk has an invalid object range");
                            locations.push((first, last));
                        }
                        let Some(first) = locations.iter().map(|pair| pair.0).min() else {
                            continue;
                        };
                        let last = locations
                            .iter()
                            .map(|pair| pair.1)
                            .max()
                            .context("track has no last object")?;
                        ensure!(first <= last, "track has an invalid object range");
                        let track = StoredTrack {
                            namespace: format!("{replay_prefix}/{content}/{source_index}"),
                            source_namespace: source_namespace.to_string(),
                            content: kind,
                            name: string(track, "name")?.to_string(),
                            chunks,
                            first,
                            last,
                        };
                        if is_transcriber {
                            self.transcriber.push(track);
                        } else {
                            self.tracks.push(Arc::new(track));
                        }
                    }
                }
            }
        }
        Ok(self)
    }

    pub(crate) fn namespaces(&self) -> Vec<&str> {
        let mut namespaces: Vec<&str> = Vec::new();
        for track in &self.tracks {
            if !namespaces.contains(&track.namespace.as_str()) {
                namespaces.push(&track.namespace);
            }
        }
        namespaces
    }

    pub(crate) fn namespace_tracks(&self, namespace: &str) -> Vec<Arc<StoredTrack>> {
        self.tracks
            .iter()
            .filter(|track| track.namespace == namespace)
            .cloned()
            .collect()
    }

    /// `None` when the catalog track is left out, as [`Self::documents`] does.
    /// Read with plain serde: [`Catalog::parse`] would refuse the draft-01
    /// catalogs of recordings made before 2026-11-18.
    pub(crate) async fn catalogs(
        &self,
        tracks: &[Arc<StoredTrack>],
    ) -> Result<Option<Vec<Catalog>>> {
        let Some(catalog_track) = tracks.iter().find(|track| track.name == CATALOG_TRACK_NAME)
        else {
            return Ok(Some(Vec::new()));
        };
        self.documents(catalog_track, |payload| serde_json::from_slice(payload))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn objects(&self, chunk: &Value) -> Result<Vec<Object>> {
        let data = self.checked_bytes(chunk, "data").await?;
        let index = self.checked_bytes(chunk, "index").await?;
        let entries: Vec<Value> = serde_json::from_slice(&index)?;
        ensure!(
            entries.len() <= 4096,
            "archive chunk contains too many entries"
        );
        entries
            .iter()
            .filter(|entry| entry["type"] == "object")
            .map(|entry| decode_object(entry, &data))
            .collect()
    }

    /// `None`, before any payload is read, when the track holds more than
    /// [`MAX_DOCUMENT_BYTES`] or its indexes more than
    /// [`MAX_RANGE_INDEX_BYTES`].
    pub(crate) async fn track_objects(&self, track: &StoredTrack) -> Result<Option<Vec<Object>>> {
        let mut index_bytes = 0u64;
        for chunk in &track.chunks {
            index_bytes = index_bytes.saturating_add(integer(chunk, "index_size")?);
        }
        if index_bytes > MAX_RANGE_INDEX_BYTES {
            return Ok(None);
        }
        let mut objects = Vec::new();
        let mut cached_chunk = None;
        let mut data = Bytes::new();
        let entries = self
            .entries(track, track.first, track.last.end_after())
            .await?;
        let mut bytes = 0u64;
        for entry in &entries {
            bytes = bytes.saturating_add(integer(&entry.value, "length")?);
        }
        if bytes > MAX_DOCUMENT_BYTES {
            return Ok(None);
        }
        for entry in entries {
            if cached_chunk != Some(entry.chunk) {
                data = self.data(&track.chunks[entry.chunk]).await?;
                cached_chunk = Some(entry.chunk);
            }
            let object = decode_object(&entry.value, &data)?;
            if object.status == ObjectStatus::Normal {
                objects.push(object);
            }
        }
        Ok(Some(objects))
    }

    /// Writes the track's chunk data and indexes under `dir`, one chunk at a
    /// time, so a blocking iterator can stream them without holding the whole
    /// track.
    pub(crate) async fn download_track_chunks(
        &self,
        track: &StoredTrack,
        dir: &LocalPath,
    ) -> Result<TrackChunks> {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let start = track.first;
        let end = track.last.end_after();
        let mut chunks = Vec::new();
        for (chunk_index, chunk) in track.chunks.iter().enumerate() {
            let Some((first, last)) = chunk_range(chunk)? else {
                continue;
            };
            if !in_chunk_range(first, last, start, end) {
                continue;
            }
            let data_path = dir.join(format!("{chunk_index:08}.data"));
            let index_path = dir.join(format!("{chunk_index:08}.index"));
            let (data, index) = tokio::try_join!(
                self.checked_bytes(chunk, "data"),
                self.checked_bytes(chunk, "index"),
            )?;
            tokio::fs::write(&data_path, &data)
                .await
                .with_context(|| format!("cannot write {}", data_path.display()))?;
            drop(data);
            tokio::fs::write(&index_path, &index)
                .await
                .with_context(|| format!("cannot write {}", index_path.display()))?;
            chunks.push(ChunkFiles {
                first,
                last,
                data: data_path,
                index: index_path,
            });
        }
        chunks.sort_by_key(|chunk| chunk.first);
        Ok(TrackChunks { start, end, chunks })
    }

    pub(crate) async fn transcript(&self) -> Result<Option<Transcript>> {
        let key = self.prefix.clone().join(TRANSCRIPT_FILE_NAME);
        store::get_json(&*self.store, &key).await
    }

    /// `None` when the track is left out: too large to read, or holding
    /// payloads none of which parses.
    pub(crate) async fn documents<T>(
        &self,
        track: &StoredTrack,
        parse: impl Fn(&[u8]) -> serde_json::Result<T>,
    ) -> Result<Option<Vec<T>>> {
        let Some(objects) = self.track_objects(track).await? else {
            tracing::warn!(
                track_namespace = %track.namespace,
                track_name = %track.name,
                "stored track holds more JSON than is read at once; left out"
            );
            return Ok(None);
        };
        let documents: Vec<T> = objects
            .iter()
            .filter_map(|object| match parse(&object.payload) {
                Ok(document) => Some(document),
                Err(error) => {
                    tracing::warn!(
                        track_namespace = %track.namespace,
                        track_name = %track.name,
                        %error,
                        "stored object is not the JSON the track carries; left out"
                    );
                    None
                }
            })
            .collect();
        let unreadable =
            documents.is_empty() && objects.iter().any(|object| !object.payload.is_empty());
        Ok((!unreadable).then_some(documents))
    }

    pub(crate) async fn entries(
        &self,
        track: &StoredTrack,
        start: Location,
        end: Location,
    ) -> Result<Vec<StoredEntry>> {
        let mut entries = Vec::new();
        let mut index_bytes = 0u64;
        for (chunk_index, chunk) in track.chunks.iter().enumerate() {
            let Some((first, last)) = chunk_range(chunk)? else {
                continue;
            };
            if !in_chunk_range(first, last, start, end) {
                continue;
            }
            let index = self.checked_bytes(chunk, "index").await?;
            index_bytes = index_bytes
                .checked_add(index.len() as u64)
                .context("archive index size overflow")?;
            ensure!(
                index_bytes <= MAX_RANGE_INDEX_BYTES,
                "FETCH range indexes exceed 32 MiB; request a smaller range"
            );
            for (at, value) in ranged_entries(&index, (first, last), start, end)? {
                entries.push(StoredEntry {
                    chunk: chunk_index,
                    value,
                    location: at,
                });
            }
        }
        entries.sort_by_key(|entry| entry.location);
        Ok(entries)
    }

    pub(crate) async fn data(&self, chunk: &Value) -> Result<Bytes> {
        self.checked_bytes(chunk, "data").await
    }

    async fn checked_bytes(&self, chunk: &Value, field: &str) -> Result<Bytes> {
        let size = integer(chunk, &format!("{field}_size"))?;
        ensure!(size <= MAX_CHUNK_BYTES as u64, "archive chunk is too large");
        let bytes = self.read(string(chunk, field)?, MAX_CHUNK_BYTES).await?;
        ensure!(
            bytes.len() as u64 == size
                && digest(&bytes) == string(chunk, &format!("{field}_sha256"))?,
            "archive chunk checksum or size mismatch"
        );
        Ok(bytes)
    }

    async fn read(&self, key: &str, limit: usize) -> Result<Bytes> {
        ensure!(
            key.starts_with(&format!("{}/", self.prefix)),
            "archive key is outside the recording"
        );
        let result = self.store.get(&Path::parse(key)?).await?;
        ensure!(
            result.meta.size <= limit as u64,
            "archive object is too large"
        );
        let bytes = result.bytes().await?;
        ensure!(bytes.len() <= limit, "archive object is too large");
        Ok(bytes)
    }
}

/// The newest catalog that lists a recorded track with `role` and selects it
/// through `select`, with the stored track.
pub(crate) fn latest_listed_track<T>(
    catalogs: &[Catalog],
    tracks: &[Arc<StoredTrack>],
    role: KnownTrackRole,
    select: impl Fn(&Catalog, &str) -> Result<Option<T>>,
) -> Result<Option<(Arc<StoredTrack>, T)>> {
    for catalog in catalogs.iter().rev() {
        for listed in catalog.loc_tracks() {
            if !listed.has_role(role.clone()) {
                continue;
            }
            let Some(track) = tracks.iter().find(|track| track.name == listed.name) else {
                continue;
            };
            let Some(selected) = select(catalog, &listed.name)? else {
                continue;
            };
            return Ok(Some((Arc::clone(track), selected)));
        }
    }
    Ok(None)
}

fn member_replay_prefix(room: &str, id: &str, namespace: &str) -> Result<String> {
    let member = namespace
        .strip_prefix(room)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|member| !member.is_empty())
        .context("member is outside the recorded room")?;
    Ok(format!("{room}/recordings/{id}/{member}"))
}

fn chunk_range(chunk: &Value) -> Result<Option<(Location, Location)>> {
    let Some(first) = chunk["first"].as_object() else {
        return Ok(None);
    };
    let first = location(&Value::Object(first.clone()))?;
    let last = location(&chunk["last"])?;
    ensure!(first <= last, "chunk has an invalid object range");
    Ok(Some((first, last)))
}

fn in_chunk_range(first: Location, last: Location, start: Location, end: Location) -> bool {
    last >= start && (first < end || (end.object_id == 0 && first.group_id == end.group_id))
}

/// Whether a FETCH of `[start, end)` covers `at`; an `end` with object id 0
/// takes its whole group (draft-14 §9.16.1).
pub(crate) fn in_fetch_range(at: Location, start: Location, end: Location) -> bool {
    at >= start && (at < end || (at.group_id == end.group_id && end.object_id == 0))
}

pub(crate) fn decode_object(entry: &Value, data: &Bytes) -> Result<Object> {
    let offset = usize::try_from(integer(entry, "offset")?)?;
    let length = usize::try_from(integer(entry, "length")?)?;
    let end = offset
        .checked_add(length)
        .context("archive payload range overflow")?;
    ensure!(end <= data.len(), "archive payload is outside the chunk");
    let status = ObjectStatus::try_from(u8::try_from(
        entry["status"].as_u64().context("missing object status")?,
    )?)
    .map_err(|_| anyhow::anyhow!("invalid object status"))?;
    ensure!(
        length == 0 || status == ObjectStatus::Normal,
        "nonempty object has a non-normal status"
    );
    let extensions = STANDARD.decode(string(entry, "extensions")?)?;
    let mut cursor = extensions.as_slice();
    let extension_headers =
        ExtensionHeaders::decode(&mut cursor).context("invalid extension headers")?;
    ensure!(cursor.is_empty(), "trailing extension header data");
    let subgroup = match &entry["subgroup"] {
        Value::Null => ForwardingPreference::Datagram,
        _ => ForwardingPreference::Subgroup {
            subgroup_id: integer(entry, "subgroup")?,
        },
    };
    Ok(Object {
        location: location(entry)?,
        forwarding: subgroup,
        publisher_priority: u8::try_from(
            entry["priority"]
                .as_u64()
                .context("missing object priority")?,
        )?,
        status,
        extension_headers,
        payload: data.slice(offset..end),
        ends_group: entry["ends_group"]
            .as_bool()
            .context("missing ends_group")?,
    })
}

pub(crate) fn integer(value: &Value, key: &str) -> Result<u64> {
    string(value, key)?
        .parse()
        .with_context(|| format!("invalid {key}"))
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("missing {key}"))
}

pub(crate) fn location(value: &Value) -> Result<Location> {
    let group_id = integer(value, "group")?;
    let object_id = integer(value, "object")?;
    ensure!(
        group_id < (1 << 62) && object_id < (1 << 62) - 1,
        "object location exceeds MoQ varint range"
    );
    Ok(Location {
        group_id,
        object_id,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        archive_chunks::ChunkWriter,
        archive_receiver::Event,
        store::RecordingStore,
        test_support::{recorded_camera, recorded_meeting, scratch_dir, stored_room_in},
    };
    use object_store::{
        PutPayload,
        memory::InMemory,
        throttle::{ThrottleConfig, ThrottledStore},
    };
    use serde_json::json;

    #[test]
    fn a_member_replays_under_its_elements_after_the_room() {
        // Arrange: participants named transcriber and bots besides the transcriber bot
        let members = [
            "anon/room/alice",
            "anon/room/transcriber",
            "anon/room/bots",
            "anon/room/bots/transcriber",
        ];

        // Act
        let prefixes: Vec<String> = members
            .iter()
            .map(|member| member_replay_prefix("anon/room", "id", member).unwrap())
            .collect();

        // Assert
        assert_eq!(
            prefixes,
            [
                "anon/room/recordings/id/alice",
                "anon/room/recordings/id/transcriber",
                "anon/room/recordings/id/bots",
                "anon/room/recordings/id/bots/transcriber",
            ]
        );
    }

    #[tokio::test]
    async fn a_stored_archive_replays_under_its_member_content_and_index() {
        // Act
        let recording = recorded_camera().await;

        // Assert
        assert_eq!(
            recording.namespaces(),
            ["anon/room/recordings/id/alice/camera/0"]
        );
    }

    #[tokio::test]
    async fn the_transcriber_is_read_apart_from_the_replayed_namespaces() {
        // Act
        let recording = recorded_meeting(vec![json!([])]).await;

        // Assert
        assert_eq!(
            recording.namespaces(),
            [
                "anon/room/recordings/id/alice/camera/0",
                "anon/room/recordings/id/alice/camera/1",
                "anon/room/recordings/id/bob/camera/0",
            ]
        );
        let transcriber: Vec<&str> = recording
            .transcriber
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert_eq!(transcriber, ["transcript"]);
    }

    #[test]
    fn a_member_outside_the_room_is_rejected() {
        // Act / Assert
        for member in ["anon/room2/alice", "anon/room", "anon/room/", "anon/other"] {
            assert!(
                member_replay_prefix("anon/room", "id", member).is_err(),
                "{member}"
            );
        }
    }

    #[tokio::test]
    async fn restores_raw_objects_and_rejects_corrupt_chunks_and_escaping_keys() {
        // Arrange
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let prefix = Path::from("id");
        let mut writer = ChunkWriter::new(
            store.clone(),
            prefix.clone().join("archive"),
            "anon/room/alice".into(),
        );
        let original = Object {
            location: Location {
                group_id: 23,
                object_id: 4,
            },
            forwarding: ForwardingPreference::Datagram,
            publisher_priority: 17,
            status: ObjectStatus::Normal,
            extension_headers: ExtensionHeaders::from_immutable_extensions(vec![
                Bytes::from_static(b"unknown"),
            ]),
            payload: Bytes::from_static(b"payload"),
            ends_group: true,
        };
        writer
            .push("video", &Event::Object(original.clone()))
            .await
            .unwrap();
        let key = writer.finish().await.unwrap();
        let manifest: Value =
            serde_json::from_slice(&store.get(&key).await.unwrap().bytes().await.unwrap()).unwrap();
        let chunk = manifest["tracks"][0]["chunks"][0].clone();
        let reader = StoredRecording {
            store: store.clone(),
            prefix,
            room: "anon/room".to_string(),
            started_at_ms: 0,
            tracks: Vec::new(),
            transcriber: Vec::new(),
        };

        // Act / Assert
        assert_eq!(reader.objects(&chunk).await.unwrap(), [original]);
        store
            .put(
                &Path::from(chunk["data"].as_str().unwrap()),
                PutPayload::from("corrupt"),
            )
            .await
            .unwrap();
        assert!(
            reader
                .objects(&chunk)
                .await
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );
        assert!(reader.read("another-id/secret", 100).await.is_err());
        let mut entry = json!({ "offset": u64::MAX.to_string(), "length": "2" });
        assert!(decode_object(&entry, &Bytes::new()).is_err());
        entry["offset"] = json!("0");
        assert!(decode_object(&entry, &Bytes::new()).is_err());
    }

    #[tokio::test]
    async fn opens_a_recording_of_the_drafts_it_reads_or_of_none_named() {
        // Arrange: `stored_room` names the drafts this build writes
        let (store, _) = crate::test_support::stored_room(vec![(
            "anon/room/alice",
            vec![crate::test_support::recorded_video_archive(0)],
        )])
        .await;
        let key = crate::test_support::room_record_key();

        // Act
        let named = StoredRecording::open(&store, &key, "anon/room").await;
        crate::test_support::set_manifest_drafts(&store, &key, None).await;
        let unnamed = StoredRecording::open(&store, &key, "anon/room").await;

        // Assert
        assert!(unnamed.is_ok());
        assert!(named.is_ok());
    }

    #[tokio::test]
    async fn refuses_a_recording_of_another_draft_naming_both() {
        // Arrange
        let (store, _) = crate::test_support::stored_room(vec![(
            "anon/room/alice",
            vec![crate::test_support::recorded_video_archive(0)],
        )])
        .await;
        let key = crate::test_support::room_record_key();

        for (drafts, message) in [
            (
                json!({ "msf": "draft-99", "loc": "draft-04" }),
                "the recording uses MSF draft-99, but this build reads MSF draft-02",
            ),
            (
                json!({ "msf": "draft-02", "loc": "draft-99" }),
                "the recording uses LOC draft-99, but this build reads LOC draft-04",
            ),
        ] {
            crate::test_support::set_manifest_drafts(&store, &key, Some(drafts)).await;

            // Act
            let opened = StoredRecording::open(&store, &key, "anon/room").await;

            // Assert
            let Err(error) = opened else {
                panic!("opened a recording that {message}");
            };
            assert_eq!(error.to_string(), message);
        }
    }

    #[tokio::test]
    async fn a_track_is_left_out_when_it_holds_payloads_and_none_parses() {
        // Arrange: catalog tracks of an empty payload, of garbage, and of
        // garbage before a catalog
        let catalog = String::from_utf8(Catalog::new(Vec::new(), 0).to_json()).unwrap();
        let archive = |payloads: &[&str]| {
            let objects = (0..)
                .zip(payloads)
                .map(|(group, payload)| {
                    crate::test_support::stored_object(group, 0, payload.to_string())
                })
                .collect();
            vec![vec![(CATALOG_TRACK_NAME, objects)]]
        };
        let (_, recording) = crate::test_support::stored_room(vec![
            ("anon/room/empty", archive(&[""])),
            ("anon/room/garbage", archive(&["not a catalog"])),
            ("anon/room/mixed", archive(&["not a catalog", &catalog])),
        ])
        .await;

        // Act
        let mut parsed = Vec::new();
        for namespace in recording.namespaces() {
            let tracks = recording.namespace_tracks(namespace);
            let catalogs = recording.catalogs(&tracks).await.unwrap();
            parsed.push(catalogs.map(|catalogs| catalogs.len()));
        }

        // Assert
        assert_eq!(parsed, [Some(0), None, Some(1)]);
    }

    #[tokio::test]
    async fn a_catalog_track_with_too_much_json_is_left_out() {
        // Arrange
        let (_, recording) = crate::test_support::stored_room(vec![(
            "anon/room/alice",
            vec![crate::test_support::oversized_catalog_archive()],
        )])
        .await;

        // Act
        let catalogs = recording.catalogs(&recording.tracks).await;

        // Assert
        assert!(catalogs.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_catalog_track_with_too_large_indexes_is_left_out() {
        // Arrange: 3 chunks of 12 MiB of index each, without the bytes
        let catalog = crate::test_support::stored_object(0, 0, "{}");
        let (_, mut recording) = crate::test_support::stored_room(vec![(
            "anon/room/alice",
            vec![vec![(CATALOG_TRACK_NAME, vec![catalog])]],
        )])
        .await;
        let mut track = Arc::into_inner(recording.tracks.pop().unwrap()).unwrap();
        track.chunks[0]["index_size"] = json!((12 * 1024 * 1024).to_string());
        track.chunks = vec![track.chunks[0].clone(); 3];

        // Act
        let catalogs = recording.catalogs(&[Arc::new(track)]).await;

        // Assert
        assert!(catalogs.unwrap().is_none());
    }

    #[tokio::test]
    async fn streaming_track_objects_match_track_objects_for_a_multi_chunk_track() {
        // Arrange: more objects than one chunk holds, so the track spans two chunks
        let objects: Vec<Object> = (0..4097)
            .map(|index| crate::test_support::stored_object(index / 100, index % 100, "frame"))
            .collect();
        let (_, recording) = crate::test_support::stored_room(vec![(
            "anon/room/alice",
            vec![vec![("video", objects)]],
        )])
        .await;
        let track = Arc::clone(&recording.tracks[0]);
        assert_eq!(track.chunks.len(), 2);
        let dir = crate::test_support::scratch_dir();

        // Act
        let chunks = recording.download_track_chunks(&track, &dir).await.unwrap();
        let streamed: Vec<Object> = chunks.objects().collect::<Result<_>>().unwrap();
        let loaded = recording.track_objects(&track).await.unwrap().unwrap();

        // Assert
        assert_eq!(streamed, loaded);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn downloads_a_tracks_chunks_one_at_a_time_reading_each_chunks_data_and_index_together() {
        // Arrange: more objects than one chunk holds, on a store that delays each GET
        let delay = Duration::from_millis(100);
        let store = RecordingStore::from_object_store(Arc::new(ThrottledStore::new(
            InMemory::new(),
            ThrottleConfig {
                wait_get_per_call: delay,
                ..ThrottleConfig::default()
            },
        )));
        let objects: Vec<Object> = (0..4097)
            .map(|index| crate::test_support::stored_object(index / 100, index % 100, "frame"))
            .collect();
        let recording = stored_room_in(
            &store,
            vec![("anon/room/alice", vec![vec![("video", objects)]])],
        )
        .await;
        let track = Arc::clone(&recording.tracks[0]);
        assert_eq!(track.chunks.len(), 2);
        let dir = scratch_dir();

        // Act
        let started = tokio::time::Instant::now();
        recording.download_track_chunks(&track, &dir).await.unwrap();
        let elapsed = started.elapsed();

        // Assert: one GET wait per chunk, not two, and the chunks are not fetched together
        assert_eq!(elapsed, delay * 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn streaming_objects_merge_overlapping_chunks_in_global_location_order() {
        // Arrange: group 6 fills one chunk, then a late group-5 object starts the next
        let mut objects: Vec<Object> = (0..4096)
            .map(|object_id| crate::test_support::stored_object(6, object_id, "frame"))
            .collect();
        objects.push(crate::test_support::stored_object(5, 60, "late"));
        objects.push(crate::test_support::stored_object(6, 4096, "frame"));
        let (_, recording) = crate::test_support::stored_room(vec![(
            "anon/room/alice",
            vec![vec![("video", objects)]],
        )])
        .await;
        let track = Arc::clone(&recording.tracks[0]);
        assert_eq!(track.chunks.len(), 2);
        let dir = crate::test_support::scratch_dir();

        // Act
        let chunks = recording.download_track_chunks(&track, &dir).await.unwrap();
        let streamed: Vec<Object> = chunks.objects().collect::<Result<_>>().unwrap();
        let loaded = recording.track_objects(&track).await.unwrap().unwrap();

        // Assert: the late group-5 object is yielded before group 6
        assert_eq!(streamed, loaded);
        assert_eq!(
            streamed[0].location,
            Location {
                group_id: 5,
                object_id: 60,
            }
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    mod fetch_range_model {
        use std::collections::BTreeSet;

        use proptest::prelude::*;

        use super::*;

        /// Whether `[start, end)` names `at`: End Location is the last object
        /// plus 1, and an Object of 0 names the entire group (draft-14
        /// §9.16.1); the range is inclusive of the last object (draft-14
        /// §9.16.3).
        fn named(at: Location, start: Location, end: Location) -> bool {
            let up_to_last = if end.object_id == 0 {
                at.group_id <= end.group_id
            } else {
                let last = Location {
                    group_id: end.group_id,
                    object_id: end.object_id - 1,
                };
                at <= last
            };
            at >= start && up_to_last
        }

        fn grid(start: Location, end: Location) -> Vec<Location> {
            let near = |value: u64| {
                [
                    value.saturating_sub(1),
                    value,
                    value.saturating_add(1),
                    0,
                    1,
                    u64::MAX,
                ]
            };
            let groups: BTreeSet<u64> =
                [start, end].iter().flat_map(|l| near(l.group_id)).collect();
            let objects: BTreeSet<u64> = [start, end]
                .iter()
                .flat_map(|l| near(l.object_id))
                .collect();
            groups
                .iter()
                .flat_map(|&group_id| {
                    objects.iter().map(move |&object_id| Location {
                        group_id,
                        object_id,
                    })
                })
                .collect()
        }

        fn coordinate() -> impl Strategy<Value = u64> {
            prop_oneof![0..4u64, Just(u64::MAX), Just(u64::MAX - 1), any::<u64>()]
        }

        fn any_location() -> impl Strategy<Value = Location> {
            (coordinate(), coordinate()).prop_map(|(group_id, object_id)| Location {
                group_id,
                object_id,
            })
        }

        fn fetch() -> impl Strategy<Value = (Location, Location)> {
            any_location().prop_flat_map(|start| {
                let group = prop_oneof![
                    Just(start.group_id.saturating_sub(1)),
                    Just(start.group_id),
                    Just(start.group_id.saturating_add(1)),
                ];
                let object = prop_oneof![
                    Just(0),
                    Just(1),
                    Just(start.object_id.saturating_sub(1)),
                    Just(start.object_id),
                    Just(start.object_id.saturating_add(1)),
                    Just(u64::MAX),
                ];
                let near = (group, object).prop_map(|(group_id, object_id)| Location {
                    group_id,
                    object_id,
                });
                (Just(start), prop_oneof![3 => near, 1 => any_location()])
            })
        }

        proptest! {
            #[test]
            fn a_fetch_range_holds_exactly_the_objects_it_names((start, end) in fetch()) {
                for at in grid(start, end) {
                    // Act / Assert
                    prop_assert_eq!(in_fetch_range(at, start, end), named(at, start, end), "at {:?}", at);
                }
            }
        }
    }
}
