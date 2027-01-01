use std::{
    ops::ControlFlow,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use broadcast::selection::{
    AudioChoice, Selection, SourceChoice, TrackChoice, VideoChoice, keeps, select_audio,
    select_tracks, select_video,
};
use bytes::Bytes;
use mediapack::Timestamp;
use moqt::{
    Session, TrackObject,
    fetch::{Fetch, FetchDataReceiver},
    object::ObjectStatus,
};
use msf::Catalog;
use object_store::path::Path;
use tokio::sync::watch;

use crate::{
    archive_receiver::{CatalogFeed, CatalogStream, CurrentGroup, Event},
    recording::{Layout, RecordedFile, Recording, Uploader},
    relay::{self, Track},
    track_list::track_table,
    upload_task::UploadQueue,
};

#[derive(Clone)]
pub(crate) struct BroadcastOptions {
    pub(crate) content: Content,
    pub(crate) video_track: Option<String>,
    pub(crate) max_video_height: u32,
    pub(crate) audio_track: Option<String>,
    pub(crate) layout: Layout,
    pub(crate) from_cache: bool,
    pub(crate) segment_length: Option<Duration>,
    pub(crate) upload: Option<UploadTarget>,
    pub(crate) refused_catalog: RefusedCatalog,
}

/// What a catalog `msf::Catalog::parse` refuses does to a recording.
#[derive(Clone)]
pub(crate) enum RefusedCatalog {
    /// The recording fails with the reason.
    Fail,
    /// The reason is reported here, and no media is recorded until a catalog
    /// that can be read arrives.
    Pause(Arc<dyn Fn(String) + Send + Sync>),
}

impl RefusedCatalog {
    /// `Err` with `error` when the recording is to fail on it.
    pub(crate) fn handle(&self, error: anyhow::Error) -> Result<()> {
        match self {
            Self::Fail => Err(error),
            Self::Pause(report) => {
                report(format!("{error:#}"));
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Content {
    Camera,
    ScreenShare,
}

#[derive(Clone)]
pub(crate) struct UploadTarget {
    pub(crate) queue: UploadQueue,
    pub(crate) prefix: Path,
}

pub(crate) async fn list_tracks(session: &Session, namespace: &str) -> Result<()> {
    let feed = CatalogFeed::subscribe(session, namespace, CurrentGroup::Optional).await?;
    let mut catalog = feed.reader()?;
    let payload = next_catalog_payload(&mut catalog)
        .await?
        .context("catalog track ended")?;
    println!("{}", track_table(&read_catalog(&payload)?));
    Ok(())
}

/// Adds to `files` every file closed, also when the recording fails after it
/// created them.
pub(crate) async fn record_broadcast(
    session: &Session,
    namespace: &str,
    path: PathBuf,
    options: &BroadcastOptions,
    catalog: &CatalogFeed,
    mut stop: watch::Receiver<bool>,
    files: &mut Vec<RecordedFile>,
) -> Result<()> {
    let mut catalog = catalog.reader()?;
    let selection = tokio::select! {
        biased;
        _ = stop_requested(&mut stop) => return Ok(()),
        selection = next_selection(&mut catalog, namespace, options) => selection?,
    };
    let Some(selection) = selection else {
        relay::fail_if_session_lost(session)?;
        tracing::info!(recording_content = ?options.content, "catalog ended before it listed a track to record");
        return Ok(());
    };
    tracing::info!(
        video_track_name = selection.video.as_ref().map(|video| video.name.as_str()),
        video_codec = ?selection.video.as_ref().map(|video| video.codec),
        audio_track_name = selection.audio.as_ref().map(|audio| audio.name.as_str()),
        "catalog resolved"
    );
    if selection.audio.is_none() && options.content == Content::Camera {
        tracing::info!(
            audio_track_name = options.audio_track.as_deref(),
            "catalog lists no LOC audio track that can be decoded yet; recording video until one is listed"
        );
    }

    let video = match &selection.video {
        Some(video) if options.from_cache => {
            Some(relay::subscribe(session, namespace, &video.name).await?)
        }
        Some(video) => Some(relay::subscribe_group_start(session, namespace, &video.name).await?),
        None => None,
    };
    let audio = match &selection.audio {
        Some(audio) => Some(relay::subscribe(session, namespace, &audio.name).await?),
        None => None,
    };
    let mut tracks = Subscriptions {
        catalog,
        video,
        audio,
    };

    let uploader = options
        .upload
        .as_ref()
        .map(|target| uploader(target, namespace, options.content, SystemTime::now()));
    let mut recording = Recording::create(
        &selection,
        options.layout,
        path,
        options.segment_length,
        uploader,
    )
    .await?;
    tracing::info!(file_paths = ?recording.paths().collect::<Vec<_>>(), "recording started");
    let cached = if options.from_cache {
        record_cached(
            session,
            tracks.video.as_ref(),
            tracks.audio.as_ref(),
            &mut recording,
            &mut stop,
        )
        .await?
    } else {
        ControlFlow::Continue(())
    };
    let live = if cached.is_continue() {
        record_live(
            session,
            namespace,
            &mut tracks,
            options,
            &mut recording,
            &mut stop,
        )
        .await
    } else {
        Ok(())
    };

    let closed = recording.finish().await?;
    for file in &closed {
        tracing::info!(
            file_path = %file.path.display(),
            capture_origin_us = file.capture_origin.map(Timestamp::micros),
            "recorded file closed"
        );
    }
    tracing::info!("recording finished");
    files.extend(closed);
    live
}

pub(crate) fn choice(options: &BroadcastOptions) -> TrackChoice<'_> {
    let (source, video_track, audio_track) = match options.content {
        Content::Camera => (
            SourceChoice::Main,
            options.video_track.as_deref(),
            options.audio_track.as_deref(),
        ),
        Content::ScreenShare => (SourceChoice::Other, None, None),
    };
    TrackChoice {
        source,
        video: video_track.map_or(
            VideoChoice::MaxHeight(options.max_video_height),
            VideoChoice::Named,
        ),
        audio: audio_track.map_or(AudioChoice::HighestBitrate, AudioChoice::Named),
    }
}

async fn record_cached(
    session: &Session,
    video: Option<&Track>,
    audio: Option<&Track>,
    recording: &mut Recording,
    stop: &mut watch::Receiver<bool>,
) -> Result<ControlFlow<()>> {
    let mut video_fetch = open_cached(session, video).await;
    let mut audio_fetch = open_cached(session, audio).await;
    while video_fetch.is_some() || audio_fetch.is_some() {
        tokio::select! {
            biased;
            _ = stop_requested(stop) => {
                tracing::info!("stopping");
                return Ok(ControlFlow::Break(()));
            }
            fetched = next_fetched(video_fetch.as_mut()) => {
                if let Some(object) = fetched_object(fetched, "video", &mut video_fetch) {
                    recording.push_video(&object).await?;
                }
            }
            fetched = next_fetched(audio_fetch.as_mut()) => {
                if let Some(object) = fetched_object(fetched, "audio", &mut audio_fetch) {
                    recording.push_audio(&object).await?;
                }
            }
        }
    }
    tracing::info!("cached part recorded; continuing live");
    Ok(ControlFlow::Continue(()))
}

struct Subscriptions {
    catalog: CatalogStream,
    video: Option<Track>,
    audio: Option<Track>,
}

/// The next catalog object a recording follows; status and empty objects are
/// skipped, as are non-object events.
async fn next_catalog_payload(catalog: &mut CatalogStream) -> Result<Option<Bytes>> {
    loop {
        match catalog.next().await? {
            Some(Event::Object(object))
                if object.status == ObjectStatus::Normal && !object.payload.is_empty() =>
            {
                return Ok(Some(object.payload));
            }
            Some(_) => {}
            None => return Ok(None),
        }
    }
}

fn read_catalog(payload: &[u8]) -> Result<Catalog> {
    Catalog::parse(payload).context("cannot read the catalog")
}

/// The tracks `options` selects from the next catalog that lists any,
/// skipping catalogs that list none; `Ok(None)` once the catalog track has
/// ended.
async fn next_selection(
    catalog: &mut CatalogStream,
    namespace: &str,
    options: &BroadcastOptions,
) -> Result<Option<Selection>> {
    while let Some(payload) = next_catalog_payload(catalog).await? {
        let catalog = match read_catalog(&payload) {
            Ok(catalog) => catalog,
            Err(error) => {
                options.refused_catalog.handle(error)?;
                continue;
            }
        };
        if let Some(selection) = select_tracks(&catalog, choice(options))? {
            return Ok(Some(selection));
        }
        tracing::info!(
            track_namespace = namespace,
            "waiting for the catalog to list a selectable track"
        );
    }
    Ok(None)
}

async fn record_live(
    session: &Session,
    namespace: &str,
    tracks: &mut Subscriptions,
    options: &BroadcastOptions,
    recording: &mut Recording,
    stop: &mut watch::Receiver<bool>,
) -> Result<()> {
    let mut catalog_open = true;
    while catalog_open || tracks.video.is_some() || tracks.audio.is_some() {
        tokio::select! {
            biased;
            _ = stop_requested(stop) => {
                tracing::info!("stopping");
                return Ok(());
            }
            payload = next_catalog_payload(&mut tracks.catalog), if catalog_open => match payload {
                Ok(Some(payload)) => match read_catalog(&payload) {
                    Ok(catalog) => follow_catalog(session, namespace, &catalog, tracks, options, recording).await?,
                    Err(error) => {
                        options.refused_catalog.handle(error)?;
                        // As for a catalog that lists no media: the next one adds it again.
                        // The publisher keeps these tracks, so they are unsubscribed first.
                        if let Some(audio) = tracks.audio.take() {
                            relay::unsubscribe(session, audio).await;
                        }
                        if let Some(video) = tracks.video.take() {
                            relay::unsubscribe(session, video).await;
                            recording.end_video().await?;
                        }
                    }
                },
                Ok(None) => catalog_open = false,
                Err(error) => tracing::warn!(%error, "catalog read error"),
            },
            object = next_object(tracks.video.as_mut()) => match object {
                Ok(Some(object)) => recording.push_video(&object).await?,
                Ok(None) => {
                    tracing::info!("video track ended; recording audio until the catalog lists one");
                    tracks.video = None;
                    recording.end_video().await?;
                }
                Err(error) => tracing::warn!(%error, "video track is malformed"),
            },
            object = next_object(tracks.audio.as_mut()) => match object {
                Ok(Some(object)) => recording.push_audio(&object).await?,
                Ok(None) => {
                    tracing::info!("audio track ended; recording video until the catalog lists one");
                    tracks.audio = None;
                }
                Err(error) => tracing::warn!(%error, "audio track is malformed"),
            },
        }
    }
    tracing::info!("catalog and media tracks ended");
    // They end by themselves once the session is lost.
    relay::fail_if_session_lost(session)
}

async fn follow_catalog(
    session: &Session,
    namespace: &str,
    catalog: &Catalog,
    tracks: &mut Subscriptions,
    options: &BroadcastOptions,
    recording: &mut Recording,
) -> Result<()> {
    // The publisher may keep an unlisted track, so it is unsubscribed.
    if let Some(video) = tracks
        .video
        .take_if(|video| !keeps(catalog, choice(options), &video.name))
    {
        tracing::info!(
            "catalog no longer lists the video track; recording audio until it lists one"
        );
        relay::unsubscribe(session, video).await;
        recording.end_video().await?;
    }
    if let Some(audio) = tracks
        .audio
        .take_if(|audio| !keeps(catalog, choice(options), &audio.name))
    {
        tracing::info!(
            "catalog no longer lists the audio track; recording video until it lists one"
        );
        relay::unsubscribe(session, audio).await;
    }
    if tracks.video.is_none() {
        match add_listed_video(session, namespace, catalog, options, recording).await {
            Ok(video) => tracks.video = video,
            Err(error) => tracing::warn!(%error, "cannot add the video track"),
        }
    }
    if tracks.audio.is_none() {
        match add_listed_audio(session, namespace, catalog, options, recording).await {
            Ok(audio) => tracks.audio = audio,
            Err(error) => tracing::warn!(%error, "cannot add the audio track"),
        }
    }
    Ok(())
}

async fn add_listed_video(
    session: &Session,
    namespace: &str,
    catalog: &Catalog,
    options: &BroadcastOptions,
    recording: &mut Recording,
) -> Result<Option<Track>> {
    let Some(video) = select_video(catalog, choice(options))? else {
        return Ok(None);
    };
    let track = relay::subscribe_group_start(session, namespace, &video.name).await?;
    recording.add_video(&video).await?;
    tracing::info!(video_track_name = %video.name, "catalog lists the video track now; recording it");
    Ok(Some(track))
}

async fn add_listed_audio(
    session: &Session,
    namespace: &str,
    catalog: &Catalog,
    options: &BroadcastOptions,
    recording: &mut Recording,
) -> Result<Option<Track>> {
    let Some(audio) = select_audio(catalog, choice(options))? else {
        return Ok(None);
    };
    let track = relay::subscribe(session, namespace, &audio.name).await?;
    recording.add_audio(&audio).await?;
    tracing::info!(audio_track_name = %audio.name, "catalog lists the audio track now; recording it");
    Ok(Some(track))
}

fn fetched_object(
    fetched: Result<Fetch>,
    track: &str,
    fetch: &mut Option<FetchDataReceiver>,
) -> Option<TrackObject> {
    match fetched {
        Ok(Fetch::Object(object)) => TrackObject::from_object(object),
        Ok(Fetch::UnknownRange { .. }) => None,
        Ok(Fetch::End) => {
            *fetch = None;
            None
        }
        Err(error) => {
            tracing::warn!(%error, track_name = track, "FETCH of the cached part ended early");
            *fetch = None;
            None
        }
    }
}

async fn open_cached(session: &Session, track: Option<&Track>) -> Option<FetchDataReceiver> {
    let track = track?;
    relay::fetch_cached(session, track)
        .await
        .inspect_err(
            |error| tracing::warn!(track_name = track.name, %error, "cannot FETCH the cached part"),
        )
        .ok()
        .flatten()
}

async fn next_fetched(receiver: Option<&mut FetchDataReceiver>) -> Result<Fetch> {
    match receiver {
        Some(receiver) => Ok(receiver.receive().await?),
        None => std::future::pending().await,
    }
}

async fn next_object(track: Option<&mut Track>) -> Result<Option<TrackObject>> {
    match track {
        Some(track) => track.reader.next_object().await,
        None => std::future::pending().await,
    }
}

async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

fn uploader(target: &UploadTarget, namespace: &str, content: Content, now: SystemTime) -> Uploader {
    let mut prefix = target.prefix.clone();
    prefix.extend(namespace.split('/'));
    if content == Content::ScreenShare {
        prefix.extend(["screenshare"]);
    }
    Uploader {
        queue: target.queue.clone(),
        prefix,
        started_at_ms: now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
    }
}

pub(crate) fn default_output_path(namespace: &str, now: SystemTime) -> PathBuf {
    let seconds = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    PathBuf::from(format!("{}-{seconds}.mp4", namespace.replace('/', "_")))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::test_support::{
        AudioParticipant, FakePublisher, audio_samples, camera_options, demux,
    };

    #[test]
    fn default_output_path_names_the_namespace_and_the_unix_time() {
        // Arrange
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        // Act
        let path = default_output_path("anon/live/test", now);

        // Assert
        assert_eq!(path, PathBuf::from("anon_live_test-1700000000.mp4"));
    }

    #[tokio::test]
    async fn an_encrypted_catalog_fails_the_recording_before_creating_a_file() {
        // Arrange
        let dir = crate::test_support::scratch_dir();
        let path = dir.join("out.mp4");
        let namespace = "anon/test";
        let publisher = crate::test_support::encrypted_catalog_publisher(namespace).await;
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, namespace, CurrentGroup::Optional)
            .await
            .unwrap();
        let options = camera_options();
        let (_stop_sender, stop) = watch::channel(false);

        // Act
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            record_broadcast(
                &connection.session,
                namespace,
                path.clone(),
                &options,
                &feed,
                stop,
                &mut Vec::new(),
            ),
        )
        .await
        .expect("the encrypted catalog did not fail the recording")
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
    async fn a_refused_catalog_fails_a_running_recording_after_its_file_is_closed() {
        // Arrange: the recording follows the audio the first catalog lists
        let dir = crate::test_support::scratch_dir();
        let path = dir.join("out.mp4");
        let namespace = "anon/test";
        let publisher = FakePublisher::spawn();
        let participant = AudioParticipant::publish(&publisher, namespace).await;
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, namespace, CurrentGroup::Optional)
            .await
            .unwrap();
        let options = camera_options();
        let (_stop_sender, stop) = watch::channel(false);
        let publish = async {
            participant.write_audio(0..2).await;
            // The first group reaches the file once the second one arrived.
            while tokio::fs::metadata(&path)
                .await
                .map_or(0, |file| file.len())
                == 0
            {
                tokio::task::yield_now().await;
            }
            participant.refuse_catalog().await;
        };

        // Act
        let mut files = Vec::new();
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                record_broadcast(
                    &connection.session,
                    namespace,
                    path.clone(),
                    &options,
                    &feed,
                    stop,
                    &mut files,
                ),
                publish
            )
        })
        .await
        .expect("the refused catalog did not end the recording");

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.starts_with("cannot read the catalog: ") && error.contains("draft-03"),
            "{error}"
        );
        assert_eq!(
            files.iter().map(|file| &file.path).collect::<Vec<_>>(),
            [&path]
        );
        let file = tokio::fs::read(&path).await.unwrap();
        assert_eq!(audio_samples(&demux(&file)).len(), 2);
        connection.close().await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn a_track_the_catalog_no_longer_lists_is_unsubscribed() {
        // Arrange
        let dir = crate::test_support::scratch_dir();
        let path = dir.join("out.mp4");
        let namespace = "anon/test";
        let publisher = FakePublisher::spawn();
        let participant = AudioParticipant::publish(&publisher, namespace).await;
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, namespace, CurrentGroup::Optional)
            .await
            .unwrap();
        let options = camera_options();
        let (stop_sender, stop) = watch::channel(false);
        let publish = async {
            participant.write_audio(0..2).await;
            participant.unlist_audio().await;
            participant.audio_released().await;
            participant.publish_catalog().await;
            participant.write_audio(2..4).await;
            stop_sender.send(true).unwrap();
        };
        let mut files = Vec::new();

        // Act
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                record_broadcast(
                    &connection.session,
                    namespace,
                    path.clone(),
                    &options,
                    &feed,
                    stop,
                    &mut files,
                ),
                publish
            )
        })
        .await
        .expect("the unlisted track was not unsubscribed");

        // Assert: listing it again does not subscribe it a second time
        result.unwrap();
        assert_eq!(publisher.max_concurrent("audio"), 1);
        connection.close().await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    /// Loses the session of a running recording of audio, after asking it to
    /// stop with `stop_first`, and returns its result, the files it reported,
    /// and the audio samples in its file.
    async fn lose_the_session_of_a_recording(stop_first: bool) -> (Result<()>, usize, usize) {
        let dir = crate::test_support::scratch_dir();
        let path = dir.join("out.mp4");
        let namespace = "anon/test";
        let publisher = FakePublisher::spawn();
        let participant = AudioParticipant::publish(&publisher, namespace).await;
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, namespace, CurrentGroup::Optional)
            .await
            .unwrap();
        let options = camera_options();
        let (stop_sender, stop) = watch::channel(false);
        let mut files = Vec::new();
        let result = {
            let recording = record_broadcast(
                &connection.session,
                namespace,
                path.clone(),
                &options,
                &feed,
                stop,
                &mut files,
            );
            tokio::pin!(recording);
            let publish = async {
                participant.write_audio(0..2).await;
                // The first group reaches the file once the second one arrived.
                while tokio::fs::metadata(&path)
                    .await
                    .map_or(0, |file| file.len())
                    == 0
                {
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! {
                result = &mut recording => panic!("the recording ended: {result:?}"),
                () = publish => {}
            }
            if stop_first {
                stop_sender.send(true).unwrap();
            }
            connection
                .session
                .close_with_error(moqt::TerminationErrorCode::InternalError, "relay lost");
            tokio::time::timeout(Duration::from_secs(5), recording)
                .await
                .expect("the recording did not end")
        };
        let samples = audio_samples(&demux(&tokio::fs::read(&path).await.unwrap())).len();
        tokio::fs::remove_dir_all(dir).await.unwrap();
        (result, files.len(), samples)
    }

    #[tokio::test]
    async fn a_session_lost_while_recording_fails_the_recording_after_its_file_is_closed() {
        // Act
        let (result, files, samples) = lose_the_session_of_a_recording(false).await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.starts_with("relay session closed"), "{error}");
        assert_eq!(files, 1);
        assert!(samples > 0);
    }

    #[tokio::test]
    async fn a_recording_asked_to_stop_is_finished_even_if_its_session_is_lost() {
        // Act
        let (result, files, _) = lose_the_session_of_a_recording(true).await;

        // Assert
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(files, 1);
    }

    /// Loses the session of a recording whose publisher has no catalog yet,
    /// after asking it to stop with `stop_first`.
    async fn lose_the_session_before_a_track_is_listed(stop_first: bool) -> Result<()> {
        let dir = crate::test_support::scratch_dir();
        let namespace = "anon/test";
        let publisher = FakePublisher::spawn();
        publisher
            .origin
            .ensure_track(
                &broadcast::parse_namespace_path(namespace),
                &moqt::TrackName::from(msf::CATALOG_TRACK_NAME),
                0,
                moqt::publish::Retention::NewestOnly,
            )
            .await
            .unwrap();
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let feed = CatalogFeed::subscribe(&connection.session, namespace, CurrentGroup::Optional)
            .await
            .unwrap();
        let options = camera_options();
        let (stop_sender, stop) = watch::channel(false);
        let mut files = Vec::new();
        if stop_first {
            stop_sender.send(true).unwrap();
        }
        connection
            .session
            .close_with_error(moqt::TerminationErrorCode::InternalError, "relay lost");
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            record_broadcast(
                &connection.session,
                namespace,
                dir.join("out.mp4"),
                &options,
                &feed,
                stop,
                &mut files,
            ),
        )
        .await
        .expect("the recording did not end");

        tokio::fs::remove_dir_all(dir).await.unwrap();
        result
    }

    #[tokio::test]
    async fn a_session_lost_before_a_track_is_listed_fails_the_recording() {
        // Act
        let result = lose_the_session_before_a_track_is_listed(false).await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.starts_with("relay session closed"), "{error}");
    }

    #[tokio::test]
    async fn a_recording_asked_to_stop_before_a_track_is_listed_ignores_the_lost_session() {
        // Act
        let result = lose_the_session_before_a_track_is_listed(true).await;

        // Assert
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn an_encrypted_catalog_fails_listing_tracks_immediately() {
        // Arrange
        let namespace = "anon/test";
        let publisher = crate::test_support::encrypted_catalog_publisher(namespace).await;
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();

        // Act
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            list_tracks(&connection.session, namespace),
        )
        .await
        .expect("the encrypted catalog did not fail listing tracks")
        .unwrap_err();

        // Assert
        assert_eq!(
            format!("{error:#}"),
            crate::archive_receiver::E2EE_RECORDING_UNSUPPORTED
        );
        connection.close().await;
    }
}
