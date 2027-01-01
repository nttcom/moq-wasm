use std::{
    path::{Path, PathBuf},
    task::Poll,
};

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use broadcast::selection::{self, Selection};
use moqt::{Session, TrackObject, object::ObjectStatus, subscribe::FilterType};
use serde_json::json;
use tokio::{
    fs::OpenOptions,
    io::{AsyncWriteExt, BufWriter},
};

use crate::{
    archive_chunks::ChunkWriter,
    archive_receiver::{ArchiveTrack, CatalogFeed, CurrentGroup, Event},
    file_writer::suffixed_path,
    recorder::{BroadcastOptions, Content, choice},
    recording_clock::RecordingClock,
    relay::fail_if_session_lost,
};

fn part_path(path: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return path.to_path_buf();
    }
    suffixed_path(path, &index.to_string())
}

#[derive(Clone, Copy)]
pub(crate) struct ArchiveSource<'a> {
    pub(crate) session: &'a Session,
    pub(crate) namespace: &'a str,
    pub(crate) catalog: &'a CatalogFeed,
}

/// Records into `keys` the manifest of every part finished, also when the
/// recording fails.
pub(crate) async fn record_broadcast(
    source: &ArchiveSource<'_>,
    path: Option<PathBuf>,
    options: &BroadcastOptions,
    chunks: Option<ChunkWriter>,
    clock: Option<RecordingClock>,
    stop: impl Future<Output = ()>,
    keys: &mut Vec<object_store::path::Path>,
) -> Result<()> {
    tokio::pin!(stop);
    let mut index = 0;
    loop {
        let part_path = path.as_deref().map(|path| part_path(path, index));
        let part_chunks = chunks
            .as_ref()
            .map(|chunks| chunks.part(index))
            .transpose()?;
        let (key, end) =
            record_part(source, part_path, options, part_chunks, clock, &mut stop).await?;
        keys.extend(key);
        match end {
            PartEnd::Done => return Ok(()),
            PartEnd::Replaced => index += 1,
            PartEnd::Failed(error) => return Err(error),
        }
    }
}

enum PartEnd {
    Done,
    Replaced,
    Failed(anyhow::Error),
}

async fn record_part(
    source: &ArchiveSource<'_>,
    mut path: Option<PathBuf>,
    options: &BroadcastOptions,
    mut chunks: Option<ChunkWriter>,
    clock: Option<RecordingClock>,
    mut stop: impl Future<Output = ()> + Unpin,
) -> Result<(Option<object_store::path::Path>, PartEnd)> {
    let mut archive: Option<Archive> = None;
    let mut catalog = source.catalog.reader()?;
    let (mut video, mut audio): (Option<ArchiveTrack>, Option<ArchiveTrack>) = (None, None);
    let mut selected = Selection::default();
    let mut recorded = Selection::default();
    let mut event_timelines: Vec<ArchiveTrack> = Vec::new();
    let (mut video_clock, mut audio_clock) = (MediaOnClock::new(clock), MediaOnClock::new(clock));
    let mut catalog_open = true;
    // An error ends the part, but what was recorded until then is still finished.
    let recorded_part = async {
        Ok::<_, anyhow::Error>(loop {
            tokio::select! {
                _ = &mut stop => break PartEnd::Done,
                item = catalog.next(), if catalog_open => match item? {
                    Some(event) => {
                        let document = match catalog_document(&event) {
                            Ok(document) => document,
                            Err(error) => {
                                options.refused_catalog.handle(error)?;
                                // As for a catalog that lists no media: the next one adds it again.
                                for track in video.take().into_iter().chain(audio.take()) {
                                    track.close().await;
                                }
                                continue;
                            }
                        };
                        let selection = document
                            .as_ref()
                            .map(|document| selection::select_tracks(document, choice(options)))
                            .transpose()?
                            .map(Option::unwrap_or_default);
                        if selection.as_ref().is_some_and(|selection| replaces(&recorded, selection)) {
                            break PartEnd::Replaced;
                        }
                        let archive = match &mut archive {
                            Some(archive) => archive,
                            None => archive.insert(
                                Archive::create(path.take(), source.namespace, chunks.take()).await?,
                            ),
                        };
                        archive.write_event("catalog", event).await?;
                        let (Some(document), Some(selection)) = (document, selection) else { continue };
                        if options.content == Content::Camera {
                            let names = selection::event_timelines(&document).map(|track| track.name.as_str());
                            subscribe_event_timelines(source.session, source.namespace, names, &mut event_timelines).await?;
                        }
                        let video_name = selection.video.as_ref().map(|v| v.name.as_str());
                        let audio_name = selection.audio.as_ref().map(|a| a.name.as_str());
                        if video.as_ref().map(|t| t.name.as_str()) != video_name {
                            if let Some(track) = video.take() {
                                track.close().await;
                            }
                            video = subscribe_media(source, video_name, FilterType::NextGroupStart).await?;
                        }
                        if audio.as_ref().map(|t| t.name.as_str()) != audio_name {
                            if let Some(track) = audio.take() {
                                track.close().await;
                            }
                            audio = subscribe_media(source, audio_name, FilterType::LargestObject).await?;
                        }
                        selected = selection;
                    }
                    None => catalog_open = false,
                },
                item = next(&mut video) => match item? {
                    Some(event) => if let (Some(track), Some(event)) = (&video, video_clock.store(event)) {
                        if matches!(event, Event::Object(_)) && recorded.video.is_none() {
                            recorded.video = selected.video.clone();
                        }
                        open_archive(&mut archive)?.write_event(&track.name, event).await?;
                    },
                    None => video = None,
                },
                item = next(&mut audio) => match item? {
                    Some(event) => if let (Some(track), Some(event)) = (&audio, audio_clock.store(event)) {
                        if matches!(event, Event::Object(_)) && recorded.audio.is_none() {
                            recorded.audio = selected.audio.clone();
                        }
                        open_archive(&mut archive)?.write_event(&track.name, event).await?;
                    },
                    None => audio = None,
                },
                (index, item) = next_of(&mut event_timelines) => match item? {
                    Some(event) => open_archive(&mut archive)?.write_event(&event_timelines[index].name, event_timeline_on_clock(clock, event)).await?,
                    None => event_timelines.remove(index).close().await,
                },
            }
            if !catalog_open && video.is_none() && audio.is_none() && event_timelines.is_empty() {
                fail_if_session_lost(source.session)?;
                break PartEnd::Done;
            }
        })
    };
    let end = recorded_part.await.unwrap_or_else(PartEnd::Failed);
    for track in video.into_iter().chain(audio).chain(event_timelines) {
        track.close().await;
    }
    drop(catalog);
    let archive = match archive {
        Some(archive) => archive,
        // Nothing was recorded that an archive would keep.
        None if matches!(end, PartEnd::Failed(_)) => return Ok((None, end)),
        None => Archive::create(path, source.namespace, chunks).await?,
    };
    match (archive.finish().await, end) {
        (Ok(key), end) => Ok((key, end)),
        // The error that ended the recording is the one to report.
        (Err(error), PartEnd::Failed(first)) => {
            tracing::warn!(track_namespace = source.namespace, %error, "failed archive not finished");
            Ok((None, PartEnd::Failed(first)))
        }
        (Err(error), _) => Err(error),
    }
}

fn open_archive(archive: &mut Option<Archive>) -> Result<&mut Archive> {
    archive
        .as_mut()
        .context("media arrived before the archive's catalog")
}

struct MediaOnClock {
    clock: Option<RecordingClock>,
    dropped_group: Option<u64>,
}

impl MediaOnClock {
    fn new(clock: Option<RecordingClock>) -> Self {
        Self {
            clock,
            dropped_group: None,
        }
    }

    fn store(&mut self, event: Event) -> Option<Event> {
        match (self.clock, event) {
            (Some(clock), Event::Object(object)) => {
                let group_id = object.location.group_id;
                if self.dropped_group == Some(group_id) {
                    return None;
                }
                let stored = clock.media_object(object);
                if stored.is_none() {
                    self.dropped_group = Some(group_id);
                }
                stored.map(Event::Object)
            }
            (_, event) => Some(event),
        }
    }
}

fn event_timeline_on_clock(clock: Option<RecordingClock>, event: Event) -> Event {
    match (clock, event) {
        (Some(clock), Event::Object(mut object)) if object.status == ObjectStatus::Normal => {
            object.payload = clock.event_timeline(&object.payload);
            Event::Object(object)
        }
        (_, event) => event,
    }
}

fn replaces(recorded: &Selection, selection: &Selection) -> bool {
    fn swapped<T: PartialEq>(recorded: &Option<T>, next: &Option<T>) -> bool {
        matches!((recorded, next), (Some(recorded), Some(next)) if recorded != next)
    }
    swapped(&recorded.video, &selection.video) || swapped(&recorded.audio, &selection.audio)
}

fn catalog_document(event: &Event) -> Result<Option<msf::Catalog>> {
    let Event::Object(object) = event else {
        return Ok(None);
    };
    if object.status != ObjectStatus::Normal || object.payload.is_empty() {
        return Ok(None);
    }
    msf::Catalog::parse(&object.payload)
        .map(Some)
        .context("cannot read the catalog")
}

pub(crate) async fn record_event_track(
    session: &Session,
    namespace: &str,
    name: &str,
    path: Option<PathBuf>,
    chunks: ChunkWriter,
    clock: RecordingClock,
    stop: impl Future<Output = ()>,
) -> Result<Option<object_store::path::Path>> {
    tokio::pin!(stop);
    let mut archive = Archive::create(path, namespace, Some(chunks)).await?;
    let recorded = async {
        let mut track = ArchiveTrack::subscribe(
            session,
            namespace,
            name,
            FilterType::LargestObject,
            CurrentGroup::Required,
        )
        .await?;
        loop {
            tokio::select! {
                _ = &mut stop => break,
                event = track.next() => match event? {
                    Some(event) => archive.write_event(name, event_timeline_on_clock(Some(clock), event)).await?,
                    None => {
                        fail_if_session_lost(session)?;
                        break;
                    }
                }
            }
        }
        anyhow::Ok(())
    }
    .await;
    let finished = archive.finish().await;
    if let (Err(_), Err(error)) = (&recorded, &finished) {
        tracing::warn!(track_namespace = namespace, %error, "failed archive not finished");
    }
    recorded.and(finished)
}

async fn next(track: &mut Option<ArchiveTrack>) -> Result<Option<Event>> {
    match track {
        Some(track) => track.next().await,
        None => std::future::pending().await,
    }
}

/// `None` for a track the publisher does not have, as when it changed its
/// catalog and left at once, or has not created it yet.
async fn subscribe_if_exists(
    session: &Session,
    namespace: &str,
    name: &str,
    filter_type: FilterType,
    current_group: CurrentGroup,
) -> Result<Option<ArchiveTrack>> {
    match ArchiveTrack::subscribe(session, namespace, name, filter_type, current_group).await {
        Ok(track) => Ok(Some(track)),
        Err(moqt::RequestFailure::Rejected {
            code: moqt::RequestErrorCode::TrackDoesNotExist,
            ..
        }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn subscribe_media(
    source: &ArchiveSource<'_>,
    name: Option<&str>,
    filter_type: FilterType,
) -> Result<Option<ArchiveTrack>> {
    let Some(name) = name else {
        return Ok(None);
    };
    let track = subscribe_if_exists(
        source.session,
        source.namespace,
        name,
        filter_type,
        CurrentGroup::Skipped,
    )
    .await?;
    if track.is_none() {
        tracing::warn!(
            track_namespace = source.namespace,
            track_name = name,
            "listed track does not exist; not recorded"
        );
    }
    Ok(track)
}

async fn subscribe_event_timelines<'a>(
    session: &Session,
    namespace: &str,
    names: impl Iterator<Item = &'a str>,
    timelines: &mut Vec<ArchiveTrack>,
) -> Result<()> {
    for name in names {
        if timelines.iter().any(|track| track.name == name) {
            continue;
        }
        let track = subscribe_if_exists(
            session,
            namespace,
            name,
            FilterType::LargestObject,
            CurrentGroup::Required,
        )
        .await?;
        match track {
            Some(track) => timelines.push(track),
            None => tracing::debug!(
                track_namespace = namespace,
                track_name = name,
                "timeline track does not exist yet"
            ),
        }
    }
    Ok(())
}

async fn next_of(tracks: &mut [ArchiveTrack]) -> (usize, Result<Option<Event>>) {
    std::future::poll_fn(|cx| {
        tracks
            .iter_mut()
            .enumerate()
            .find_map(|(index, track)| match track.poll_next(cx) {
                Poll::Ready(event) => Some((index, event)),
                Poll::Pending => None,
            })
            .map_or(Poll::Pending, Poll::Ready)
    })
    .await
}

struct Archive {
    file: Option<BufWriter<tokio::fs::File>>,
    chunks: Option<ChunkWriter>,
}

impl Archive {
    async fn create(
        path: Option<PathBuf>,
        namespace: &str,
        chunks: Option<ChunkWriter>,
    ) -> Result<Self> {
        let file = match path {
            Some(path) => Some(BufWriter::new(
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .await
                    .with_context(|| format!("cannot create {}", path.display()))?,
            )),
            None => None,
        };
        let mut archive = Self { file, chunks };
        archive
            .line(json!({"version": 1, "namespace": namespace}))
            .await?;
        Ok(archive)
    }

    async fn write_event(&mut self, track: &str, event: Event) -> Result<()> {
        if let Event::Object(object) = &event
            && let Err(error) = object.extension_headers.encode()
        {
            tracing::warn!(
                track_name = track,
                group_id = object.location.group_id,
                object_id = object.location.object_id,
                %error,
                "object not recorded: draft-14 cannot carry its extension headers"
            );
            return Ok(());
        }
        if let Some(chunks) = &mut self.chunks {
            chunks.push(track, &event).await?;
        }
        if self.file.is_none() {
            return Ok(());
        }
        match event {
            Event::End {
                group_id,
                subgroup_id,
            } => {
                self.line(json!({
                    "track": track,
                    "end": { "group": group_id.to_string(), "subgroup": subgroup_id.to_string() },
                }))
                .await
            }
            Event::Header(header) => {
                self.line(json!({
                    "track": track,
                    "header": {
                        "group": header.group_id.to_string(),
                        "subgroup": header.subgroup_id.to_string(),
                        "priority": header.publisher_priority,
                        "ends_group": header.ends_group,
                    },
                }))
                .await
            }
            Event::Object(object) => {
                let subgroup = match object.forwarding {
                    moqt::object::ForwardingPreference::Subgroup { subgroup_id } => {
                        Some(subgroup_id.to_string())
                    }
                    moqt::object::ForwardingPreference::Datagram => None,
                };
                let capture = TrackObject::from_object(object.clone())
                    .as_ref()
                    .and_then(crate::pipeline::capture_timestamp)
                    .map(|timestamp| timestamp.micros().to_string());
                self.line(json!({
                    "track": track,
                    "group": object.location.group_id.to_string(),
                    "subgroup": subgroup,
                    "object": object.location.object_id.to_string(),
                    "priority": object.publisher_priority,
                    "status": object.status as u8,
                    "ends_group": object.ends_group,
                    "extensions": STANDARD.encode(object.extension_headers.encode()?),
                    "payload": STANDARD.encode(&object.payload),
                    "capture_us": capture,
                }))
                .await
            }
        }
    }

    async fn line(&mut self, value: serde_json::Value) -> Result<()> {
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        file.write_all(&serde_json::to_vec(&value)?).await?;
        file.write_all(b"\n").await?;
        file.flush().await?;
        Ok(())
    }

    async fn finish(mut self) -> Result<Option<object_store::path::Path>> {
        let key = if let Some(chunks) = self.chunks.take() {
            let key = chunks.finish().await?;
            tracing::info!(object_key = %key, "archive manifest written");
            Some(key)
        } else {
            None
        };
        self.line(json!({"complete": true})).await?;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use broadcast::parse_namespace_path;
    use bytes::Bytes;
    use moqt::TrackName;
    use moqt::object::ExtensionHeaders;
    use moqt::publish::{GroupBoundary, OutgoingObject, Retention};
    use msf::{Catalog, KnownPackaging, KnownTrackRole};
    use object_store::{ObjectStore, ObjectStoreExt};
    use std::{sync::Arc, time::Duration};

    use super::*;
    use crate::recorder::RefusedCatalog;
    use crate::test_support::{
        AudioParticipant, FakePublisher, camera_options, scratch_dir, stored_object,
    };
    use mediapack::loc::VideoCodec;

    /// Records `namespace` into `path` until `stop` is sent to or dropped.
    fn spawn_recording(
        session: Arc<Session>,
        namespace: &'static str,
        path: PathBuf,
        stop: tokio::sync::oneshot::Receiver<()>,
    ) -> tokio::task::JoinHandle<Result<()>> {
        tokio::spawn(async move {
            let catalog =
                CatalogFeed::subscribe(&session, namespace, CurrentGroup::Required).await?;
            let source = ArchiveSource {
                session: &session,
                namespace,
                catalog: &catalog,
            };
            let stop = async {
                let _ = stop.await;
            };
            record_broadcast(
                &source,
                Some(path),
                &camera_options(),
                None,
                None,
                stop,
                &mut Vec::new(),
            )
            .await
        })
    }

    #[test]
    fn refuses_a_catalog_it_cannot_read() {
        // Arrange
        let catalog = |payload: &str| Event::Object(stored_object(0, 0, payload.to_string()));
        let draft_02 = serde_json::to_string(&Catalog::new(Vec::new(), 0)).unwrap();

        // Act
        let draft_02 = catalog_document(&catalog(&draft_02));
        let draft_03 = catalog_document(&catalog(r#"{"version":"draft-03"}"#));
        let malformed = catalog_document(&catalog("not json"));

        // Assert
        assert!(draft_02.unwrap().is_some());
        let refused = format!("{:#}", draft_03.unwrap_err());
        assert!(refused.contains("draft-03"), "{refused}");
        assert!(malformed.is_err());
    }

    /// A participant publishing audio, and a recorder's connection to it with
    /// the catalog subscribed.
    async fn audio_room(
        namespace: &str,
    ) -> (
        FakePublisher,
        AudioParticipant,
        crate::relay::RelayConnection,
        CatalogFeed,
    ) {
        let publisher = FakePublisher::spawn();
        let participant = AudioParticipant::publish(&publisher, namespace).await;
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, namespace, CurrentGroup::Required)
            .await
            .unwrap();
        (publisher, participant, connection, feed)
    }

    /// Waits until the file at `path` contains `text` `count` times.
    async fn written(path: &std::path::Path, text: &str, count: usize) {
        while tokio::fs::read_to_string(path)
            .await
            .map_or(0, |archive| archive.matches(text).count())
            < count
        {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn an_archive_whose_tracks_end_with_the_session_reports_the_lost_session() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let namespace = "anon/test";
        let (_publisher, participant, connection, feed) = audio_room(namespace).await;
        let source = ArchiveSource {
            session: &connection.session,
            namespace,
            catalog: &feed,
        };
        let options = camera_options();
        let mut keys = Vec::new();
        let recording = record_broadcast(
            &source,
            Some(path.clone()),
            &options,
            None,
            None,
            std::future::pending(),
            &mut keys,
        );
        tokio::pin!(recording);
        let publish = async {
            participant.write_audio(0..2).await;
            written(&path, r#""track":"audio""#, 2).await;
        };
        tokio::select! {
            result = &mut recording => panic!("the recording ended: {result:?}"),
            () = publish => {}
        }

        // Act
        connection
            .session
            .close_with_error(moqt::TerminationErrorCode::NoError, "");
        let result = tokio::time::timeout(Duration::from_secs(5), recording)
            .await
            .expect("the recording did not end");

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.starts_with("relay session closed"), "{error}");
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn an_archive_that_loses_its_session_still_writes_its_manifest() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let namespace = "anon/test";
        let (_publisher, participant, connection, feed) = audio_room(namespace).await;
        let source = ArchiveSource {
            session: &connection.session,
            namespace,
            catalog: &feed,
        };
        let options = camera_options();
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let chunks = ChunkWriter::new(Arc::clone(&store), "archive".into(), namespace.to_string());
        let mut keys = Vec::new();
        let publish = async {
            participant.write_audio(0..2).await;
            written(&path, r#""track":"audio""#, 2).await;
            connection
                .session
                .close_with_error(moqt::TerminationErrorCode::NoError, "");
        };

        // Act
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                record_broadcast(
                    &source,
                    Some(path.clone()),
                    &options,
                    Some(chunks),
                    None,
                    std::future::pending(),
                    &mut keys,
                ),
                publish
            )
        })
        .await
        .expect("the recording did not end");

        // Assert
        assert!(result.is_err());
        let [manifest] = &keys[..] else {
            panic!("{keys:?}");
        };
        store.head(manifest).await.unwrap();
        let archive = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(archive.ends_with("{\"complete\":true}\n"), "{archive}");
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn an_event_track_that_ends_with_the_session_reports_the_lost_session() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("transcript.jsonl");
        let publisher = FakePublisher::spawn();
        let namespace = "anon/room/bots/transcriber";
        publisher
            .origin
            .ensure_track(
                &parse_namespace_path(namespace),
                &TrackName::from("transcript"),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        publisher
            .origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("transcript"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"first")),
            )
            .await
            .unwrap();
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let chunks = ChunkWriter::new(
            Arc::clone(&store),
            object_store::path::Path::from("transcript"),
            namespace.to_string(),
        );
        let recording = record_event_track(
            &connection.session,
            namespace,
            "transcript",
            Some(path.clone()),
            chunks,
            RecordingClock::started_at(0),
            std::future::pending(),
        );
        tokio::pin!(recording);
        tokio::select! {
            result = &mut recording => panic!("the recording ended: {result:?}"),
            () = written(&path, "Zmlyc3Q=", 1) => {}
        }

        // Act
        connection
            .session
            .close_with_error(moqt::TerminationErrorCode::NoError, "");
        let result = tokio::time::timeout(Duration::from_secs(5), recording)
            .await
            .expect("the recording did not end");

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.starts_with("relay session closed"), "{error}");
        store
            .head(&object_store::path::Path::from("transcript/manifest.json"))
            .await
            .unwrap();
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_catalog_fails_a_running_archive_after_it_is_finished() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let namespace = "anon/test";
        let (_publisher, participant, connection, feed) = audio_room(namespace).await;
        let source = ArchiveSource {
            session: &connection.session,
            namespace,
            catalog: &feed,
        };
        let options = camera_options();
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let chunks = ChunkWriter::new(Arc::clone(&store), "archive".into(), namespace.to_string());
        let mut keys = Vec::new();
        let publish = async {
            participant.write_audio(0..2).await;
            written(&path, r#""track":"audio""#, 2).await;
            participant.refuse_catalog().await;
        };

        // Act
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                record_broadcast(
                    &source,
                    Some(path.clone()),
                    &options,
                    Some(chunks),
                    None,
                    std::future::pending(),
                    &mut keys,
                ),
                publish
            )
        })
        .await
        .expect("the refused catalog did not end the archive");

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.starts_with("cannot read the catalog: "), "{error}");
        let [manifest] = &keys[..] else {
            panic!("{keys:?}");
        };
        assert!(manifest.as_ref().ends_with("manifest.json"), "{manifest}");
        store.head(manifest).await.unwrap();
        let archive = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(archive.ends_with("{\"complete\":true}\n"), "{archive}");
        connection.close().await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn a_paused_archive_goes_on_in_the_same_part_at_a_readable_catalog() {
        // Arrange: the first catalog is already refused
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let namespace = "anon/test";
        let publisher = FakePublisher::spawn();
        let participant = AudioParticipant::publish(&publisher, namespace).await;
        participant.refuse_catalog().await;
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, namespace, CurrentGroup::Required)
            .await
            .unwrap();
        let source = ArchiveSource {
            session: &connection.session,
            namespace,
            catalog: &feed,
        };
        let (refused_sender, mut refused) = tokio::sync::mpsc::unbounded_channel();
        let options = BroadcastOptions {
            content: Content::Camera,
            video_track: None,
            max_video_height: 720,
            audio_track: None,
            layout: crate::recording::Layout::Combined,
            from_cache: false,
            segment_length: None,
            upload: None,
            refused_catalog: RefusedCatalog::Pause(Arc::new(move |error| {
                let _ = refused_sender.send(error);
            })),
        };
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let chunks = ChunkWriter::new(Arc::clone(&store), "archive".into(), namespace.to_string());
        let audio_groups = || async {
            let archive = tokio::fs::read_to_string(&path).await.unwrap_or_default();
            archive
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|line| line["track"] == "audio" && line["status"] == 0)
                .map(|line| line["group"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let (stop_sender, stop) = tokio::sync::oneshot::channel::<()>();
        let publish = async {
            refused.recv().await.unwrap();
            participant.publish_catalog().await;
            participant.write_audio(0..2).await;
            while audio_groups().await.len() < 2 {
                tokio::task::yield_now().await;
            }
            participant.refuse_catalog().await;
            participant.audio_released().await;
            participant.publish_catalog().await;
            participant.write_audio(2..4).await;
            while audio_groups().await.len() < 4 {
                tokio::task::yield_now().await;
            }
            stop_sender.send(()).unwrap();
        };
        let mut keys = Vec::new();

        // Act
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                record_broadcast(
                    &source,
                    Some(path.clone()),
                    &options,
                    Some(chunks),
                    None,
                    async {
                        let _ = stop.await;
                    },
                    &mut keys,
                ),
                publish
            )
        })
        .await
        .expect("the archive did not resume");

        // Assert
        result.unwrap();
        assert_eq!(keys.len(), 1, "{keys:?}");
        assert_eq!(audio_groups().await, ["0", "1", "2", "3"]);
        connection.close().await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn an_encrypted_catalog_fails_the_archive_before_creating_a_file() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let namespace = "anon/test";
        let publisher = crate::test_support::encrypted_catalog_publisher(namespace).await;
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, namespace, CurrentGroup::Required)
            .await
            .unwrap();
        let source = ArchiveSource {
            session: &connection.session,
            namespace,
            catalog: &feed,
        };
        let options = camera_options();

        // Act
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            record_broadcast(
                &source,
                Some(path.clone()),
                &options,
                None,
                None,
                std::future::pending(),
                &mut Vec::new(),
            ),
        )
        .await
        .expect("the encrypted catalog did not fail the archive")
        .unwrap_err();

        // Assert
        assert_eq!(
            format!("{error:#}"),
            crate::archive_receiver::E2EE_RECORDING_UNSUPPORTED
        );
        assert!(!path.exists());
        connection.close().await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn stores_object_identity_headers_and_payload_without_overwriting() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let mut headers = ExtensionHeaders::default();
        headers.push_immutable_extension(Bytes::from_static(b"header"));
        let object = moqt::object::Object {
            location: moqt::object::Location {
                group_id: u64::MAX,
                object_id: 3,
            },
            forwarding: moqt::object::ForwardingPreference::Subgroup { subgroup_id: 2 },
            publisher_priority: 0,
            status: moqt::object::ObjectStatus::Normal,
            extension_headers: headers.clone(),
            payload: Bytes::from_static(b"frame"),
            ends_group: false,
        };
        let mut archive = Archive::create(Some(path.clone()), "anon/test", None)
            .await
            .unwrap();

        // Act
        archive
            .write_event("video", Event::Object(object))
            .await
            .unwrap();
        archive.finish().await.unwrap();
        let bytes = tokio::fs::read_to_string(&path).await.unwrap();
        let lines: Vec<serde_json::Value> = bytes
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        // Assert
        assert_eq!(lines[0]["namespace"], "anon/test");
        assert_eq!(lines[1]["group"], u64::MAX.to_string());
        assert_eq!(
            STANDARD
                .decode(lines[1]["payload"].as_str().unwrap())
                .unwrap(),
            b"frame"
        );
        let encoded = STANDARD
            .decode(lines[1]["extensions"].as_str().unwrap())
            .unwrap();
        assert_eq!(ExtensionHeaders::decode(&mut &encoded[..]), Ok(headers));
        assert_eq!(lines[2]["complete"], true);
        assert!(Archive::create(Some(path), "other", None).await.is_err());
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn skips_an_object_whose_extension_headers_draft14_cannot_carry() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let mut unencodable = stored_object(0, 0, "skipped".to_string());
        unencodable
            .extension_headers
            .push_prior_group_id_gap(1 << 62);
        let next = stored_object(0, 1, "recorded".to_string());
        let mut archive = Archive::create(Some(path.clone()), "anon/test", None)
            .await
            .unwrap();

        // Act
        let skipped = archive
            .write_event("video", Event::Object(unencodable))
            .await;
        archive
            .write_event("video", Event::Object(next))
            .await
            .unwrap();
        archive.finish().await.unwrap();
        let text = tokio::fs::read_to_string(&path).await.unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        // Assert: the recording goes on without the object
        assert!(skipped.is_ok());
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1]["object"], "1");
        assert_eq!(lines[2]["complete"], true);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn stores_datagram_status_and_subgroup_header() {
        // Arrange
        use moqt::object::{ForwardingPreference, Location, Object, ObjectStatus, SubgroupStart};
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let mut archive = Archive::create(Some(path.clone()), "anon/test", None)
            .await
            .unwrap();
        let header = SubgroupStart {
            group_id: 9,
            subgroup_id: 7,
            publisher_priority: 11,
            ends_group: true,
            first_object: false,
        };
        let object = Object {
            location: Location {
                group_id: 9,
                object_id: 2,
            },
            forwarding: ForwardingPreference::Datagram,
            publisher_priority: 42,
            status: ObjectStatus::EndOfGroup,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::new(),
            ends_group: false,
        };

        // Act
        archive
            .write_event("video", Event::Header(header))
            .await
            .unwrap();
        archive
            .write_event("video", Event::Object(object))
            .await
            .unwrap();
        archive.finish().await.unwrap();
        let text = tokio::fs::read_to_string(path).await.unwrap();
        let entries: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        // Assert
        assert_eq!(entries[1]["header"]["subgroup"], "7");
        assert_eq!(entries[1]["header"]["ends_group"], true);
        assert_eq!(entries[2]["group"], "9");
        assert_eq!(entries[2]["object"], "2");
        assert_eq!(entries[2]["priority"], 42);
        assert_eq!(entries[2]["status"], 3);
        assert!(entries[2]["subgroup"].is_null());
        assert_eq!(entries[2]["payload"], "");
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn records_the_catalog_the_video_and_the_listed_chat_but_no_media_timeline_over_a_real_session()
     {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("archive.jsonl");
        let mut publisher = crate::test_support::FakePublisher::spawn();
        let namespace = "anon/test";
        let origin = publisher.origin.clone();
        origin
            .ensure_track(
                &parse_namespace_path(namespace),
                &TrackName::from("catalog"),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        origin
            .ensure_track(
                &parse_namespace_path(namespace),
                &TrackName::from("video"),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        origin
            .ensure_track(
                &parse_namespace_path(namespace),
                &TrackName::from("chat"),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        origin
            .ensure_track(
                &parse_namespace_path(namespace),
                &TrackName::from("video_timeline"),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        let mut video = msf::Track::new("video", KnownPackaging::Loc, true);
        video.role = Some(KnownTrackRole::Video.into());
        video.codec = Some("avc1.42C01E".into());
        video.bitrate = Some(1_000_000);
        video.framerate = Some(30.0);
        let mut chat = msf::Track::new("chat", KnownPackaging::EventTimeline, true);
        chat.event_type = Some("io.skyway.research.moqt.chat.v1".into());
        let mut timeline = msf::Track::new("video_timeline", KnownPackaging::MediaTimeline, true);
        timeline.depends = Some(vec!["video".into()]);
        let catalog = serde_json::to_vec(&Catalog::new(vec![video, chat, timeline], 0)).unwrap();
        origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("catalog"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from(catalog)),
            )
            .await
            .unwrap();
        origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("chat"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"hello")),
            )
            .await
            .unwrap();
        origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("video_timeline"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"[[0,[1,0],1]]")),
            )
            .await
            .unwrap();
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let (stop_sender, stop) = tokio::sync::oneshot::channel();
        let recording = spawn_recording(connection.session.clone(), namespace, path.clone(), stop);
        tokio::time::timeout(Duration::from_secs(5), async {
            while publisher.served.recv().await.as_deref() != Some("video") {}
        })
        .await
        .unwrap();

        // Act
        let frame = crate::test_support::fixture().video.remove(0);
        origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("video"),
                OutgoingObject {
                    group: GroupBoundary::Next,
                    extension_headers: frame.extension_headers.clone(),
                    payload: frame.payload.clone(),
                },
            )
            .await
            .unwrap();
        origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("chat"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"later")),
            )
            .await
            .unwrap();
        let entries = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let data = tokio::fs::read_to_string(&path).await.unwrap_or_default();
                let entries: Vec<serde_json::Value> = data
                    .lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect();
                if entries
                    .iter()
                    .any(|entry| entry["track"] == "video" && entry["payload"].is_string())
                    && entries
                        .iter()
                        .filter(|entry| entry["track"] == "chat" && entry["payload"].is_string())
                        .count()
                        == 2
                {
                    break entries;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let _ = stop_sender.send(());
        recording.await.unwrap().unwrap();

        // Assert
        assert!(entries.iter().any(|entry| entry["track"] == "catalog"));
        let chat = entries
            .iter()
            .find(|entry| entry["track"] == "chat" && entry["payload"].is_string())
            .unwrap();
        assert_eq!(
            STANDARD.decode(chat["payload"].as_str().unwrap()).unwrap(),
            b"hello"
        );
        let stored = entries
            .iter()
            .find(|entry| entry["track"] == "video" && entry["payload"].is_string())
            .unwrap();
        assert_eq!(
            STANDARD
                .decode(stored["payload"].as_str().unwrap())
                .unwrap(),
            frame.payload.to_vec()
        );
        assert_eq!(
            STANDARD
                .decode(stored["extensions"].as_str().unwrap())
                .unwrap(),
            frame.extension_headers.encode().unwrap().to_vec()
        );
        assert!(
            !entries
                .iter()
                .any(|entry| entry["track"] == "video_timeline")
        );
        let final_data = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(final_data.lines().any(|line| line == "{\"complete\":true}"));
        connection.close().await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[test]
    fn a_group_that_began_before_the_recording_is_left_out_whole() {
        // Arrange: the publisher's clock runs behind, so group 4 began before the start
        let mut clock = MediaOnClock::new(Some(RecordingClock::started_at(1_000)));
        let object = |group_id, object_id, capture_us| {
            use mediapack::loc::{LocExtension, TIMESTAMP_ID, to_extension_headers};

            let mut object = crate::test_support::stored_object(group_id, object_id, "frame");
            object.extension_headers =
                to_extension_headers(&[LocExtension::varint(TIMESTAMP_ID, capture_us)]);
            Event::Object(object)
        };

        // Act
        let stored: Vec<bool> = [
            object(4, 0, 999_000),
            object(4, 1, 1_033_000),
            object(5, 0, 1_066_000),
        ]
        .into_iter()
        .map(|event| clock.store(event).is_some())
        .collect();

        // Assert
        assert_eq!(stored, [false, false, true]);
    }

    #[test]
    fn a_swapped_track_or_codec_replaces_and_an_added_or_dropped_one_does_not() {
        // Arrange
        let video = |name: &str, codec| selection::VideoTrack {
            name: name.to_string(),
            codec,
        };
        let recorded = Selection {
            video: Some(video("video_480p", VideoCodec::H264)),
            audio: None,
        };
        let with = |video| Selection { video, audio: None };

        // Act / Assert
        assert!(replaces(
            &recorded,
            &with(Some(video("video_720p", VideoCodec::H264)))
        ));
        assert!(replaces(
            &recorded,
            &with(Some(video("video_480p", VideoCodec::Vp8)))
        ));
        assert!(!replaces(
            &recorded,
            &with(Some(video("video_480p", VideoCodec::H264)))
        ));
        assert!(!replaces(&recorded, &with(None)));
        assert!(!replaces(&with(None), &recorded));
    }

    #[test]
    fn a_later_archive_takes_its_index_before_the_extension() {
        // Act / Assert
        assert_eq!(
            part_path(Path::new("out/a.jsonl"), 0),
            Path::new("out/a.jsonl")
        );
        assert_eq!(
            part_path(Path::new("out/a.jsonl"), 2),
            Path::new("out/a-2.jsonl")
        );
        assert_eq!(part_path(Path::new("out/a"), 1), Path::new("out/a-1"));
    }

    struct RenditionSwitch {
        dir: PathBuf,
        publisher: crate::test_support::FakePublisher,
        connection: crate::relay::RelayConnection,
        stop_sender: tokio::sync::oneshot::Sender<()>,
        recording: tokio::task::JoinHandle<Result<()>>,
    }

    const SWITCH_NAMESPACE: &str = "anon/test";

    impl RenditionSwitch {
        async fn start() -> Self {
            let dir = scratch_dir();
            let publisher = crate::test_support::FakePublisher::spawn();
            for name in ["catalog", "video_480p", "video_720p"] {
                publisher
                    .origin
                    .ensure_track(
                        &parse_namespace_path(SWITCH_NAMESPACE),
                        &TrackName::from(name),
                        0,
                        Retention::NewestOnly,
                    )
                    .await
                    .unwrap();
            }
            let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
                .await
                .unwrap();
            publish_rendition_catalog(&publisher.origin, &[480]).await;
            let (stop_sender, stop) = tokio::sync::oneshot::channel();
            let recording = spawn_recording(
                connection.session.clone(),
                SWITCH_NAMESPACE,
                dir.join("archive.jsonl"),
                stop,
            );
            let mut switch = Self {
                dir,
                publisher,
                connection,
                stop_sender,
                recording,
            };
            switch.served("video_480p").await;
            switch
        }

        async fn served(&mut self, name: &str) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.publisher.served.recv().await.as_deref() != Some(name) {}
            })
            .await
            .unwrap()
        }

        async fn write_frame(&self, track: &str, file: &str) {
            let frame = crate::test_support::fixture().video.remove(0);
            self.publisher
                .origin
                .write(
                    &parse_namespace_path(SWITCH_NAMESPACE),
                    &TrackName::from(track),
                    OutgoingObject {
                        group: GroupBoundary::Next,
                        extension_headers: frame.extension_headers,
                        payload: frame.payload,
                    },
                )
                .await
                .unwrap();
            let path = self.dir.join(file);
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let data = tokio::fs::read_to_string(&path).await.unwrap_or_default();
                    if data.lines().any(|line| {
                        serde_json::from_str::<serde_json::Value>(line).is_ok_and(|entry| {
                            entry["track"] == track && entry["payload"].is_string()
                        })
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap()
        }

        async fn stop(self) -> Vec<String> {
            let _ = self.stop_sender.send(());
            self.recording.await.unwrap().unwrap();
            let mut archives = Vec::new();
            for file in ["archive.jsonl", "archive-1.jsonl"] {
                if let Ok(data) = tokio::fs::read_to_string(self.dir.join(file)).await {
                    archives.push(data);
                }
            }
            self.connection.close().await;
            tokio::fs::remove_dir_all(self.dir).await.unwrap();
            archives
        }
    }

    async fn publish_rendition_catalog(origin: &moqt::publish::OriginalPublisher, heights: &[u32]) {
        let tracks = heights
            .iter()
            .map(|height| {
                let mut track =
                    msf::Track::new(&format!("video_{height}p"), KnownPackaging::Loc, true);
                track.role = Some(KnownTrackRole::Video.into());
                track.codec = Some("avc1.42C01E".into());
                track.bitrate = Some(1_000_000);
                track.framerate = Some(30.0);
                track.height = Some(*height);
                track
            })
            .collect();
        let catalog = serde_json::to_vec(&Catalog::new(tracks, 0)).unwrap();
        origin
            .write(
                &parse_namespace_path(SWITCH_NAMESPACE),
                &TrackName::from("catalog"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from(catalog)),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_catalog_that_swaps_the_recorded_rendition_starts_the_next_archive() {
        // Arrange
        let mut switch = RenditionSwitch::start().await;
        switch.write_frame("video_480p", "archive.jsonl").await;

        // Act: a taller rendition the recorder prefers
        publish_rendition_catalog(&switch.publisher.origin, &[480, 720]).await;
        switch.served("video_720p").await;
        switch.write_frame("video_720p", "archive-1.jsonl").await;
        let archives = switch.stop().await;

        // Assert: each archive holds one rendition and is complete
        let [first, next] = archives.as_slice() else {
            panic!("expected two archives, got {}", archives.len());
        };
        assert!(first.contains("\"track\":\"video_480p\""));
        assert!(!first.contains("\"track\":\"video_720p\""));
        assert!(next.contains("\"track\":\"video_720p\""));
        assert!(!next.contains("\"track\":\"video_480p\""));
        for data in [first, next] {
            assert!(data.lines().any(|line| line == "{\"complete\":true}"));
        }
    }

    #[tokio::test]
    async fn an_archive_switch_keeps_one_live_subscription_per_track() {
        // Arrange
        let mut switch = RenditionSwitch::start().await;
        switch.write_frame("video_480p", "archive.jsonl").await;

        // Act: a taller rendition the recorder prefers
        publish_rendition_catalog(&switch.publisher.origin, &[480, 720]).await;
        switch.served("video_720p").await;
        switch.write_frame("video_720p", "archive-1.jsonl").await;
        let counts = ["catalog", "video_480p", "video_720p"]
            .map(|name| (name, switch.publisher.max_concurrent(name)));
        switch.stop().await;

        // Assert
        for (name, count) in counts {
            assert_eq!(count, 1, "live subscriptions to {name}");
        }
    }

    #[tokio::test]
    async fn a_listed_rendition_the_publisher_no_longer_has_does_not_fail_the_archive() {
        // Arrange
        let mut switch = RenditionSwitch::start().await;
        switch.write_frame("video_480p", "archive.jsonl").await;

        // Act: the next catalog names a track that cannot be subscribed, as when
        // the publisher leaves during a switch
        publish_rendition_catalog(&switch.publisher.origin, &[600]).await;
        switch.served("video_600p").await;
        let archives = switch.stop().await;

        // Assert: the part of the gone rendition holds the catalog alone
        let [first, next] = archives.as_slice() else {
            panic!("expected two archives, got {}", archives.len());
        };
        assert!(first.contains("\"track\":\"video_480p\""));
        assert!(next.contains("\"track\":\"catalog\""));
        assert!(!next.contains("\"track\":\"video_600p\""));
        for data in [first, next] {
            assert!(data.lines().any(|line| line == "{\"complete\":true}"));
        }
    }

    #[tokio::test]
    async fn a_rendition_swapped_before_any_of_it_was_stored_keeps_the_archive() {
        // Arrange
        let mut switch = RenditionSwitch::start().await;

        // Act
        publish_rendition_catalog(&switch.publisher.origin, &[480, 720]).await;
        switch.served("video_720p").await;
        switch.write_frame("video_720p", "archive.jsonl").await;
        let archives = switch.stop().await;

        // Assert
        assert_eq!(archives.len(), 1);
        assert!(archives[0].contains("\"track\":\"video_720p\""));
    }

    #[tokio::test]
    async fn records_the_current_and_later_transcript_objects() {
        // Arrange
        let dir = scratch_dir();
        let path = dir.join("transcript.jsonl");
        let mut publisher = crate::test_support::FakePublisher::spawn();
        let namespace = "anon/room/bots/transcriber";
        let origin = publisher.origin.clone();
        origin
            .ensure_track(
                &parse_namespace_path(namespace),
                &TrackName::from("transcript"),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
        origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("transcript"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"first")),
            )
            .await
            .unwrap();
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let store: std::sync::Arc<dyn object_store::ObjectStore> =
            std::sync::Arc::new(object_store::memory::InMemory::new());
        let chunks = ChunkWriter::new(
            store,
            object_store::path::Path::from("transcript"),
            namespace.to_string(),
        );
        let (stop_sender, stop) = tokio::sync::oneshot::channel();
        let session = connection.session.clone();
        let output_path = path.clone();
        let recording = tokio::spawn(async move {
            record_event_track(
                &session,
                namespace,
                "transcript",
                Some(output_path),
                chunks,
                RecordingClock::started_at(0),
                async {
                    let _ = stop.await;
                },
            )
            .await
        });
        assert_eq!(publisher.served.recv().await.as_deref(), Some("transcript"));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if tokio::fs::read_to_string(&path)
                    .await
                    .unwrap_or_default()
                    .contains("Zmlyc3Q=")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // Act
        origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("transcript"),
                OutgoingObject::plain(GroupBoundary::Within, Bytes::from_static(b"second")),
            )
            .await
            .unwrap();
        let entries = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let text = tokio::fs::read_to_string(&path).await.unwrap_or_default();
                let entries: Vec<serde_json::Value> = text
                    .lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect();
                if entries
                    .iter()
                    .filter(|entry| entry["payload"].is_string())
                    .count()
                    == 2
                {
                    break entries;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let _ = stop_sender.send(());
        recording.await.unwrap().unwrap();

        // Assert
        let payloads: Vec<Vec<u8>> = entries
            .iter()
            .filter_map(|entry| entry["payload"].as_str())
            .map(|value| STANDARD.decode(value).unwrap())
            .collect();
        assert_eq!(payloads, [b"first".to_vec(), b"second".to_vec()]);
        connection.close().await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }
}
