use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use broadcast::{join_namespace, parse_namespace_path};
use moqt::{RequestErrorCode, Session, SessionEvent, namespace::NamespaceInterest};
use object_store::{ObjectStore, ObjectStoreExt, PutPayload, path::Path};
use tokio::{
    sync::watch,
    task::{JoinError, JoinSet},
    time::Instant,
};

use crate::{
    archive::{ArchiveSource, record_broadcast as record_archive, record_event_track},
    archive_chunks::ChunkWriter,
    archive_reader::current_drafts,
    archive_receiver::{CatalogFeed, CurrentGroup},
    bot_dispatcher_client::{BotDispatcherClient, BotState},
    composite::MemberFiles,
    manifest::{MANIFEST_NAME, manifest},
    recorder::{
        BroadcastOptions, Content, RefusedCatalog, UploadTarget, default_output_path,
        record_broadcast,
    },
    recording::RecordedFile,
    recording_clock::RecordingClock,
    relay::{RelayConnection, ServiceToken},
    room_state::{MemberStatus, RecordingFormat, RoomRecord, RoomState},
    state_sync_task::now_ms,
    transcript::TRANSCRIPT_TRACK_NAME,
    upload_task::{UploadTask, counted_store_call},
};

pub(crate) const TRANSCRIBER_MEMBER: &str = "bots/transcriber";

pub(crate) const POLICY_MEMBER: &str = "bots/policy";

pub(crate) struct RoomConfig {
    pub(crate) relay: String,
    pub(crate) verify_certificate: bool,
    pub(crate) namespace_prefix: String,
    pub(crate) token: ServiceToken,
    pub(crate) output_dir: PathBuf,
    pub(crate) store: Arc<dyn ObjectStore>,
    pub(crate) prefix: Path,
    pub(crate) options: BroadcastOptions,
    pub(crate) format: RecordingFormat,
    pub(crate) limits: RecordingLimits,
    pub(crate) presence: String,
}

struct ArchiveTarget {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
    clock: RecordingClock,
}

struct MemberRecording {
    files: MemberFiles,
    /// The error that ended the recording early; an archive with one gets no
    /// room manifest.
    failure: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoomRecording {
    Recorded,
    StoppedBeforeJoining,
}

pub(crate) async fn record(
    config: RoomConfig,
    mut stop: watch::Receiver<bool>,
    record_state: &Arc<Mutex<RoomRecord>>,
    dispatcher: &BotDispatcherClient,
) -> Result<RoomRecording> {
    let connection = tokio::select! {
        biased;
        _ = stop.wait_for(|stop| *stop) => return Ok(RoomRecording::StoppedBeforeJoining),
        connection = RelayConnection::connect_service(
            &config.relay,
            config.verify_certificate,
            &config.token,
        ) => connection?,
    };
    // Awaited to its end: an abandoned request could still reach bot-dispatcher
    // after the final `finished` and mark the ended bot as running again.
    let asked_to_stop = dispatcher.report(BotState::Running, None).await;
    if asked_to_stop || *stop.borrow() {
        connection.close().await;
        return Ok(RoomRecording::StoppedBeforeJoining);
    }
    tokio::fs::create_dir_all(&config.output_dir)
        .await
        .with_context(|| format!("cannot create {}", config.output_dir.display()))?;
    let recording_id = lock(record_state).id.clone();
    let upload_task = UploadTask::run(Arc::clone(&config.store), Some(&recording_id));
    let options = Arc::new(BroadcastOptions {
        upload: Some(UploadTarget {
            queue: upload_task.queue(),
            prefix: config.prefix.clone(),
        }),
        ..config.options.clone()
    });
    let clock = RecordingClock::starting_now();
    let archive_target = (config.format == RecordingFormat::Moq).then(|| {
        Arc::new(ArchiveTarget {
            store: Arc::clone(&config.store),
            prefix: config.prefix.clone().join("archive"),
            clock,
        })
    });
    let result = follow_members(
        &connection.session,
        &config,
        &options,
        archive_target,
        stop,
        record_state,
    )
    .await;
    connection.close().await;
    tracing::info!(track_namespace_prefix = %config.namespace_prefix, "waiting for the uploads to finish");
    let failed_uploads = upload_task.finish().await;
    let failed_paths: Vec<PathBuf> = failed_uploads
        .into_iter()
        .map(|upload| upload.path)
        .collect();
    let (members, failures) = result?;
    if config.format == RecordingFormat::Mp4 {
        report_failed_uploads(record_state, &members, &failed_paths);
    }
    if config.format == RecordingFormat::Moq && !failures.is_empty() {
        anyhow::bail!("archive recording failed: {}", failures.join("; "));
    }
    let key = config.prefix.clone().join(MANIFEST_NAME);
    let manifest = match config.format {
        RecordingFormat::Mp4 => serde_json::to_value(manifest(&members, &failed_paths))?,
        RecordingFormat::Moq => serde_json::json!({
            "version": 2,
            "format": "moq",
            "started_at_ms": clock.started_at_ms().to_string(),
            "drafts": current_drafts(),
            "members": members.iter().map(|member| serde_json::json!({
                "namespace": member.namespace,
                "camera": member.files.iter().filter_map(|file| file.key.as_ref().map(|key| key.as_ref())).collect::<Vec<_>>(),
                "screen_share": member.screen_share.iter().filter_map(|file| file.key.as_ref().map(|key| key.as_ref())).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }),
    }.to_string();
    counted_store_call(config.store.put(&key, PutPayload::from(manifest)))
        .await
        .with_context(|| format!("cannot upload {key}"))?;
    Ok(RoomRecording::Recorded)
}

async fn follow_members(
    session: &Arc<Session>,
    config: &RoomConfig,
    options: &Arc<BroadcastOptions>,
    archive_target: Option<Arc<ArchiveTarget>>,
    mut stop: watch::Receiver<bool>,
    record_state: &Arc<Mutex<RoomRecord>>,
) -> Result<(Vec<MemberFiles>, Vec<String>)> {
    let namespace_prefix = config.namespace_prefix.as_str();
    let output_dir = config.output_dir.as_path();
    session
        .subscriber()
        .subscribe_namespace(
            parse_namespace_path(namespace_prefix),
            NamespaceInterest::Namespaces,
        )
        .await?;
    session
        .publisher()
        .publish_namespace(parse_namespace_path(&config.presence))
        .await?;
    joined(record_state);
    tracing::info!(
        track_namespace_prefix = namespace_prefix,
        "room recording started"
    );
    let (member_stop_sender, member_stop) = watch::channel(false);
    let mut members: JoinSet<MemberRecording> = JoinSet::new();
    let mut recorded_files = Vec::new();
    let mut failures = Vec::new();
    let mut recorded: HashSet<String> = HashSet::new();
    let mut event_sources: HashSet<String> = HashSet::new();
    let mut auto_stop = AutoStop::new(Instant::now(), config.limits);
    let mut failure = None;
    let recording_id = lock(record_state).id.clone();
    let record = |namespace: String| {
        record_member(
            Arc::clone(session),
            namespace,
            output_dir,
            Arc::clone(options),
            archive_target.clone(),
            member_stop.clone(),
            Arc::clone(record_state),
        )
    };
    loop {
        let (deadline, reason) = auto_stop.next();
        let event = tokio::select! {
            _ = stop.wait_for(|stop| *stop) => break,
            _ = tokio::time::sleep_until(deadline) => {
                tracing::info!(track_namespace_prefix = namespace_prefix, stop_reason = reason, "stopping the room recording");
                stopping(record_state);
                break;
            }
            close = session.closed() => {
                tracing::warn!(error = %close, "room session closed");
                if archive_target.is_some() {
                    failure = Some(anyhow::anyhow!("relay session closed: {close}"));
                }
                break;
            }
            Some(finished) = members.join_next(), if !members.is_empty() => {
                match member_finished(finished, archive_target.is_some(), &recording_id) {
                    Ok(Some(member)) => {
                        recorded.remove(&member.files.namespace);
                        event_sources.remove(&member.files.namespace);
                        failures.extend(failure_message(&member));
                        recorded_files.push(member.files);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
                auto_stop.members_changed(recorded.len(), Instant::now());
                continue;
            }
            event = session.receive_event() => event,
        };
        // No `?` below: returning here would drop `members`, which aborts the
        // recordings before they finish their files.
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        match event {
            SessionEvent::PublishNamespace(handler) => {
                if let Err(error) = handler.ok().await {
                    failure = Some(error.into());
                    break;
                }
                let Some(fields) = handler.track_namespace.utf8_fields() else {
                    tracing::debug!(track_namespace = %handler.track_namespace, "non-UTF-8 namespace skipped");
                    continue;
                };
                let namespace = join_namespace(&fields);
                if is_under(namespace_prefix, &namespace, "recordings") {
                    continue;
                }
                if namespace == format!("{namespace_prefix}/{TRANSCRIBER_MEMBER}")
                    && let Some(target) = &archive_target
                {
                    if event_sources.insert(namespace.clone()) {
                        members.spawn(record_transcript(
                            Arc::clone(session),
                            namespace,
                            output_dir,
                            Arc::clone(target),
                            member_stop.clone(),
                            Arc::clone(record_state),
                        ));
                    }
                    continue;
                }
                if namespace == format!("{namespace_prefix}/{POLICY_MEMBER}")
                    && archive_target.is_some()
                {
                    if event_sources.insert(namespace.clone()) {
                        tracing::info!(track_namespace = %namespace, "recording the policy bot");
                        members.spawn(record(namespace));
                    }
                    continue;
                }
                if is_under(namespace_prefix, &namespace, "bots") {
                    continue;
                }
                if !recorded.insert(namespace.clone()) {
                    continue;
                }
                tracing::info!(track_namespace = %namespace, "recording a participant");
                members.spawn(record(namespace));
                auto_stop.members_changed(recorded.len(), Instant::now());
            }
            SessionEvent::Publish(handler) => {
                let refused = handler
                    .error(
                        RequestErrorCode::Uninterested,
                        "the recorder subscribes to the tracks it records".to_string(),
                    )
                    .await;
                if let Err(error) = refused {
                    failure = Some(error.into());
                    break;
                }
            }
            SessionEvent::PublishNamespaceDone(handler) => {
                tracing::info!(track_namespace = %handler.track_namespace, "participant left");
            }
            SessionEvent::Disconnected() => {
                if archive_target.is_some() {
                    failure = Some(anyhow::anyhow!("relay session disconnected"));
                }
                break;
            }
            event => tracing::debug!(?event, "room session event ignored"),
        }
    }
    let _ = member_stop_sender.send(true);
    while let Some(result) = members.join_next().await {
        match member_finished(result, archive_target.is_some(), &recording_id) {
            Ok(Some(member)) => {
                failures.extend(failure_message(&member));
                recorded_files.push(member.files);
            }
            Ok(None) => {}
            Err(error) => failure = Some(error),
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok((by_member(recorded_files), failures))
}

fn failure_message(member: &MemberRecording) -> Option<String> {
    let failure = member.failure.as_ref()?;
    Some(format!("{}: {failure}", member.files.namespace))
}

fn member_finished(
    result: Result<MemberRecording, JoinError>,
    archive: bool,
    recording_id: &str,
) -> Result<Option<MemberRecording>> {
    match result {
        Ok(member) => Ok(Some(member)),
        Err(error) if archive => Err(error.into()),
        Err(error) => {
            tracing::error!(recording_id, %error, "participant recording task failed");
            Ok(None)
        }
    }
}

fn report_failed_uploads(
    record_state: &Mutex<RoomRecord>,
    members: &[MemberFiles],
    failed_paths: &[PathBuf],
) {
    let mut record_state = lock(record_state);
    for member in members {
        let count = member
            .files
            .iter()
            .chain(&member.screen_share)
            .filter(|file| failed_paths.contains(&file.path))
            .count();
        if count == 0 {
            continue;
        }
        let message = if count == 1 {
            "1 file could not be uploaded".to_string()
        } else {
            format!("{count} files could not be uploaded")
        };
        if let Some(status) = record_state
            .members
            .iter_mut()
            .rev()
            .find(|status| status.namespace == member.namespace)
        {
            status.error = Some(match status.error.take() {
                Some(error) => format!("{error}; {message}"),
                None => message,
            });
        }
    }
}

pub(crate) fn is_under(prefix: &str, namespace: &str, element: &str) -> bool {
    namespace
        .strip_prefix(prefix)
        .and_then(|suffix| suffix.strip_prefix('/'))
        .and_then(|suffix| suffix.strip_prefix(element))
        .and_then(|suffix| suffix.strip_prefix('/'))
        .is_some_and(|suffix| !suffix.is_empty())
}

fn by_member(recorded: Vec<MemberFiles>) -> Vec<MemberFiles> {
    let mut members: Vec<MemberFiles> = Vec::new();
    for recording in recorded {
        match members
            .iter_mut()
            .find(|member| member.namespace == recording.namespace)
        {
            Some(member) => {
                member.files.extend(recording.files);
                member.screen_share.extend(recording.screen_share);
            }
            None => members.push(recording),
        }
    }
    for member in &mut members {
        member.files.sort_by_key(|file| file.capture_origin);
        member.screen_share.sort_by_key(|file| file.capture_origin);
    }
    members.sort_by_key(|member| {
        member
            .files
            .iter()
            .filter_map(|file| file.capture_origin)
            .min()
    });
    members
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RecordingLimits {
    pub(crate) max_duration: Duration,
    pub(crate) empty_room_timeout: Duration,
}

struct AutoStop {
    max_end: Instant,
    empty_room_timeout: Duration,
    empty_end: Option<Instant>,
}

impl AutoStop {
    fn new(now: Instant, limits: RecordingLimits) -> Self {
        Self {
            max_end: now + limits.max_duration,
            empty_room_timeout: limits.empty_room_timeout,
            empty_end: Some(now + limits.empty_room_timeout),
        }
    }

    fn members_changed(&mut self, recorded: usize, now: Instant) {
        self.empty_end = match (recorded, self.empty_end) {
            (0, Some(end)) => Some(end),
            (0, None) => Some(now + self.empty_room_timeout),
            _ => None,
        };
    }

    fn next(&self) -> (Instant, &'static str) {
        match self.empty_end {
            Some(end) if end < self.max_end => (end, "the room has been empty"),
            _ => (self.max_end, "the recording reached its maximum length"),
        }
    }
}

fn joined(record_state: &Mutex<RoomRecord>) {
    let mut record_state = lock(record_state);
    if record_state.state == RoomState::Starting {
        record_state.state = RoomState::Recording;
    }
}

pub(crate) fn stopping(record_state: &Mutex<RoomRecord>) {
    let mut record_state = lock(record_state);
    if matches!(
        record_state.state,
        RoomState::Starting | RoomState::Recording
    ) {
        record_state.state = RoomState::Stopping;
    }
}

fn add_member(record_state: &Mutex<RoomRecord>, namespace: &str, started_at_ms: u64) -> usize {
    let mut record_state = lock(record_state);
    record_state.members.push(MemberStatus {
        namespace: namespace.to_string(),
        started_at_ms,
        finished: false,
        error: None,
    });
    record_state.members.len() - 1
}

fn archived_files(
    path: &std::path::Path,
    keys: impl IntoIterator<Item = object_store::path::Path>,
) -> Vec<RecordedFile> {
    keys.into_iter()
        .map(|key| RecordedFile {
            path: path.to_path_buf(),
            key: Some(key),
            capture_origin: None,
        })
        .collect()
}

fn record_member(
    session: Arc<Session>,
    namespace: String,
    output_dir: &std::path::Path,
    options: Arc<BroadcastOptions>,
    archive_target: Option<Arc<ArchiveTarget>>,
    stop: watch::Receiver<bool>,
    record_state: Arc<Mutex<RoomRecord>>,
) -> impl Future<Output = MemberRecording> + use<> {
    let now = SystemTime::now();
    let started_at_ms = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let index = add_member(&record_state, &namespace, started_at_ms);
    let path = output_dir.join(default_output_path(&namespace, now));
    let share_path = output_dir.join(default_output_path(
        &format!("{namespace}/screenshare"),
        now,
    ));
    let options = BroadcastOptions {
        refused_catalog: pause_member(Arc::clone(&record_state), index, namespace.clone()),
        ..BroadcastOptions::clone(&options)
    };
    let share_options = BroadcastOptions {
        content: Content::ScreenShare,
        ..options.clone()
    };
    async move {
        let is_archive = archive_target.is_some();
        // An MP4 recording outlives a failed FETCH; an archive must not have the gap.
        let current_group = if is_archive {
            CurrentGroup::Required
        } else {
            CurrentGroup::Optional
        };
        let catalog = match CatalogFeed::subscribe(&session, &namespace, current_group).await {
            Ok(catalog) => catalog,
            Err(error) => {
                let message = format!("{error:#}");
                tracing::warn!(track_namespace = %namespace, error = %message, "participant recording failed");
                let mut record_state = lock(&record_state);
                let member = &mut record_state.members[index];
                member.finished = true;
                member.error = Some(message.clone());
                return MemberRecording {
                    files: MemberFiles {
                        namespace,
                        files: Vec::new(),
                        screen_share: Vec::new(),
                    },
                    failure: Some(message),
                };
            }
        };
        let (mut files, mut screen_share) = (Vec::new(), Vec::new());
        let (camera_result, share_result) = if let Some(target) = archive_target {
            let mut prefix = target.prefix.clone();
            prefix.extend(namespace.split('/'));
            prefix = prefix.join(format!("{started_at_ms}-{index}"));
            let camera_chunks = ChunkWriter::new(
                Arc::clone(&target.store),
                prefix.clone().join("camera"),
                namespace.clone(),
            );
            let share_chunks = ChunkWriter::new(
                Arc::clone(&target.store),
                prefix.join("screenshare"),
                namespace.clone(),
            );
            let source = ArchiveSource {
                session: &session,
                namespace: &namespace,
                catalog: &catalog,
            };
            tokio::join!(
                archive_member(
                    &source,
                    path,
                    &options,
                    camera_chunks,
                    target.clock,
                    stop.clone(),
                    &mut files,
                ),
                archive_member(
                    &source,
                    share_path,
                    &share_options,
                    share_chunks,
                    target.clock,
                    stop,
                    &mut screen_share,
                ),
            )
        } else {
            tokio::join!(
                record_broadcast(
                    &session,
                    &namespace,
                    path,
                    &options,
                    &catalog,
                    stop.clone(),
                    &mut files,
                ),
                record_broadcast(
                    &session,
                    &namespace,
                    share_path,
                    &share_options,
                    &catalog,
                    stop,
                    &mut screen_share,
                ),
            )
        };
        let camera_failure = camera_result.err().map(|error| {
            tracing::warn!(track_namespace = %namespace, error = format!("{error:#}"), "participant recording failed");
            format!("{error:#}")
        });
        let share_failure = share_result.err().map(|error| {
            tracing::warn!(track_namespace = %namespace, error = format!("{error:#}"), "screen share recording failed");
            format!("screen share: {error:#}")
        });
        // An MP4 recording of the camera stands without its screen share.
        let failure = camera_failure.or(share_failure.filter(|_| is_archive));
        let mut record_state = lock(&record_state);
        let member = &mut record_state.members[index];
        member.finished = true;
        if let Some(failure) = &failure {
            member.error = Some(failure.clone());
        }
        MemberRecording {
            files: MemberFiles {
                namespace,
                files,
                screen_share,
            },
            failure,
        }
    }
}

/// Keeps a participant's recording waiting through a refused catalog, with the
/// reason as their error.
fn pause_member(
    record_state: Arc<Mutex<RoomRecord>>,
    index: usize,
    namespace: String,
) -> RefusedCatalog {
    RefusedCatalog::Pause(Arc::new(move |error: String| {
        let mut record_state = lock(&record_state);
        let member = &mut record_state.members[index];
        // The camera and the screen share both report the same catalog.
        if member.error.as_ref() != Some(&error) {
            tracing::warn!(track_namespace = %namespace, %error, "participant recording paused");
            member.error = Some(error);
        }
    }))
}

async fn archive_member(
    source: &ArchiveSource<'_>,
    path: PathBuf,
    options: &BroadcastOptions,
    chunks: ChunkWriter,
    clock: RecordingClock,
    mut stop: watch::Receiver<bool>,
    files: &mut Vec<RecordedFile>,
) -> Result<()> {
    let mut keys = Vec::new();
    let result = record_archive(
        source,
        None,
        options,
        Some(chunks),
        Some(clock),
        async move {
            let _ = stop.wait_for(|stop| *stop).await;
        },
        &mut keys,
    )
    .await;
    files.extend(archived_files(&path, keys));
    result
}

fn record_transcript(
    session: Arc<Session>,
    namespace: String,
    output_dir: &std::path::Path,
    target: Arc<ArchiveTarget>,
    mut stop: watch::Receiver<bool>,
    record_state: Arc<Mutex<RoomRecord>>,
) -> impl Future<Output = MemberRecording> + use<> {
    let now = now_ms();
    let index = add_member(&record_state, &namespace, now);
    let path = output_dir.join(format!("transcript-{now}-{index}.jsonl"));
    let mut prefix = target.prefix.clone();
    prefix.extend(namespace.split('/'));
    let chunks = ChunkWriter::new(
        Arc::clone(&target.store),
        prefix.join(format!("{now}-{index}")),
        namespace.clone(),
    );
    async move {
        let result = record_event_track(
            &session,
            &namespace,
            TRANSCRIPT_TRACK_NAME,
            None,
            chunks,
            target.clock,
            async move {
                let _ = stop.wait_for(|stop| *stop).await;
            },
        )
        .await;
        let (files, failure) = match result {
            Ok(key) => (archived_files(&path, key), None),
            Err(error) => (Vec::new(), Some(format!("transcript: {error:#}"))),
        };
        let mut member = lock(&record_state);
        member.members[index].finished = true;
        member.members[index].error = failure.clone();
        MemberRecording {
            files: MemberFiles {
                namespace,
                files,
                screen_share: Vec::new(),
            },
            failure,
        }
    }
}

pub(crate) fn lock(record_state: &Mutex<RoomRecord>) -> std::sync::MutexGuard<'_, RoomRecord> {
    record_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use futures_util::TryStreamExt;
    use mediapack::Timestamp;
    use telemetry_otlp::{Dependency, Outcome, testing::take_dependency_calls};

    use super::*;
    use crate::test_support::camera_options;

    const ORIGIN: Timestamp = Timestamp::from_micros(1_700_000_000_000_000);

    #[test]
    fn excludes_replayed_recordings_and_bots_but_not_a_participant_named_so() {
        // Arrange
        let prefix = "app/room";

        // Act / Assert
        assert!(is_under(
            prefix,
            "app/room/recordings/id/alice",
            "recordings"
        ));
        assert!(is_under(prefix, "app/room/bots/recorder", "bots"));
        assert!(!is_under(prefix, "app/room/recordings", "recordings"));
        assert!(!is_under(prefix, "app/room/bots", "bots"));
        assert!(!is_under(
            prefix,
            "app/room/recordings-old/id",
            "recordings"
        ));
        assert!(!is_under(prefix, "app/room2/recordings/id", "recordings"));
        assert!(!is_under(prefix, "app/room/alice", "recordings"));
    }

    fn record_state(state: RoomState) -> Mutex<RoomRecord> {
        Mutex::new(crate::test_support::room_record(state))
    }

    #[test]
    fn failed_uploads_are_reported_on_the_members_newest_entry() {
        // Arrange: alice joined twice, and bob already has an error
        let record_state = Mutex::new(crate::test_support::room_record(RoomState::Finished));
        lock(&record_state).members = vec![
            MemberStatus {
                namespace: "anon/room/alice".to_string(),
                started_at_ms: 1,
                finished: true,
                error: None,
            },
            MemberStatus {
                namespace: "anon/room/alice".to_string(),
                started_at_ms: 2,
                finished: true,
                error: None,
            },
            MemberStatus {
                namespace: "anon/room/bob".to_string(),
                started_at_ms: 3,
                finished: true,
                error: Some("participant failed".to_string()),
            },
        ];
        let members = [
            member(
                "anon/room/alice",
                &[("/tmp/a-1.mp4", 0)],
                &[("/tmp/a-share.mp4", 1)],
            ),
            member("anon/room/bob", &[("/tmp/b-1.mp4", 2)], &[]),
        ];
        let failed = [
            PathBuf::from("/tmp/a-1.mp4"),
            PathBuf::from("/tmp/a-share.mp4"),
            PathBuf::from("/tmp/b-1.mp4"),
        ];

        // Act
        report_failed_uploads(&record_state, &members, &failed);

        // Assert: only alice's newest entry gets the count; bob's is added to his error
        let members = lock(&record_state).members.clone();
        assert_eq!(members[0].error, None);
        assert_eq!(
            members[1].error.as_deref(),
            Some("2 files could not be uploaded")
        );
        assert_eq!(
            members[2].error.as_deref(),
            Some("participant failed; 1 file could not be uploaded")
        );
    }

    #[test]
    fn joining_the_room_turns_a_starting_recording_into_recording() {
        // Arrange
        let record_state = record_state(RoomState::Starting);

        // Act
        joined(&record_state);

        // Assert
        assert_eq!(lock(&record_state).state, RoomState::Recording);
    }

    #[test]
    fn a_stop_during_the_join_survives_the_join() {
        // Arrange
        let record_state = record_state(RoomState::Starting);

        // Act
        stopping(&record_state);
        joined(&record_state);

        // Assert
        assert_eq!(lock(&record_state).state, RoomState::Stopping);
    }

    fn recorded(path: &std::path::Path, origin_ms: u64) -> RecordedFile {
        RecordedFile {
            path: path.to_path_buf(),
            key: None,
            capture_origin: Some(ORIGIN.saturating_add(Timestamp::from_millis(origin_ms))),
        }
    }

    fn member(namespace: &str, files: &[(&str, u64)], screen_share: &[(&str, u64)]) -> MemberFiles {
        let recorded_files = |files: &[(&str, u64)]| {
            files
                .iter()
                .map(|(path, origin_ms)| recorded(std::path::Path::new(path), *origin_ms))
                .collect()
        };
        MemberFiles {
            namespace: namespace.to_string(),
            files: recorded_files(files),
            screen_share: recorded_files(screen_share),
        }
    }

    async fn panicked_member() -> Result<MemberRecording, JoinError> {
        tokio::spawn(async { panic!("participant task panicked") }).await
    }

    async fn assert_one_live_subscription_per_track(archive: bool) {
        use broadcast::parse_namespace_path;
        use bytes::Bytes;
        use moqt::{
            TrackName,
            publish::{GroupBoundary, OutgoingObject, Retention},
        };

        // Arrange
        let namespace = "anon/room/alice";
        let mut publisher = crate::test_support::FakePublisher::spawn();
        for name in ["catalog", "video", "screen"] {
            publisher
                .origin
                .ensure_track(
                    &parse_namespace_path(namespace),
                    &TrackName::from(name),
                    0,
                    Retention::NewestOnly,
                )
                .await
                .unwrap();
        }
        let video = |name: &str, render_group| {
            let mut track = msf::Track::new(name, msf::KnownPackaging::Loc, true);
            track.role = Some(msf::KnownTrackRole::Video.into());
            track.render_group = Some(render_group);
            track.codec = Some("avc1.42C01E".into());
            track.bitrate = Some(1_000_000);
            track.framerate = Some(30.0);
            track
        };
        let catalog = serde_json::to_vec(&msf::Catalog::new(
            vec![video("video", 1), video("screen", 2)],
            0,
        ))
        .unwrap();
        publisher
            .origin
            .write(
                &parse_namespace_path(namespace),
                &TrackName::from("catalog"),
                OutgoingObject::plain(GroupBoundary::Next, Bytes::from(catalog)),
            )
            .await
            .unwrap();
        let connection = crate::relay::RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let target = archive.then(|| {
            let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
            Arc::new(ArchiveTarget {
                store,
                prefix: Path::from("archive"),
                clock: RecordingClock::started_at(0),
            })
        });
        let dir = crate::test_support::scratch_dir();
        let (stop_sender, stop) = watch::channel(false);
        let record_state = Arc::new(record_state(RoomState::Recording));
        let recording = tokio::spawn(record_member(
            Arc::clone(&connection.session),
            namespace.to_string(),
            &dir,
            Arc::new(camera_options()),
            target,
            stop,
            record_state,
        ));

        // Act: wait until both the camera and the screen share are subscribed
        let mut recorded = HashSet::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !(recorded.contains("video") && recorded.contains("screen")) {
                if let Some(name) = publisher.served.recv().await {
                    recorded.insert(name);
                }
            }
        })
        .await
        .unwrap();
        let counts =
            ["catalog", "video", "screen"].map(|name| (name, publisher.max_concurrent(name)));
        let _ = stop_sender.send(true);
        recording.await.unwrap();

        // Assert
        connection.close().await;
        for (name, count) in counts {
            assert_eq!(count, 1, "live subscriptions to {name}");
        }
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn a_members_camera_and_screen_share_keep_one_live_subscription_per_track() {
        assert_one_live_subscription_per_track(true).await;
    }

    #[tokio::test]
    async fn an_mp4_members_camera_and_screen_share_keep_one_live_subscription_per_track() {
        assert_one_live_subscription_per_track(false).await;
    }

    const ALICE: &str = "anon/room/alice";
    const BOB: &str = "anon/room/bob";

    fn room_config(
        publisher: &crate::test_support::FakePublisher,
        dir: &std::path::Path,
        store: &Arc<dyn ObjectStore>,
        format: RecordingFormat,
    ) -> RoomConfig {
        RoomConfig {
            relay: publisher.url.clone(),
            verify_certificate: false,
            namespace_prefix: "anon/room".to_string(),
            token: ServiceToken {
                token: None,
                renewal: None,
            },
            output_dir: dir.to_path_buf(),
            store: Arc::clone(store),
            prefix: Path::from("recording"),
            options: camera_options(),
            format,
            limits: LIMITS,
            presence: "anon/room/bots/recorder".to_string(),
        }
    }

    fn member_status(record_state: &Mutex<RoomRecord>, namespace: &str) -> Option<MemberStatus> {
        let record_state = lock(record_state);
        let members = &record_state.members;
        members
            .iter()
            .find(|member| member.namespace == namespace)
            .cloned()
    }

    async fn paused_member(record_state: &Mutex<RoomRecord>, namespace: &str) -> MemberStatus {
        loop {
            if let Some(member) = member_status(record_state, namespace)
                && member.error.is_some()
            {
                return member;
            }
            tokio::task::yield_now().await;
        }
    }

    /// The length of the file in `dir` starting with `prefix`, once it is over `length`.
    async fn grown_past(dir: &std::path::Path, prefix: &str, length: u64) -> u64 {
        loop {
            let grown = std::fs::read_dir(dir).ok().and_then(|files| {
                files
                    .map(Result::unwrap)
                    .filter(|file| file.file_name().to_string_lossy().starts_with(prefix))
                    .map(|file| file.metadata().unwrap().len())
                    .find(|found| *found > length)
            });
            if let Some(grown) = grown {
                return grown;
            }
            tokio::task::yield_now().await;
        }
    }

    async fn stored(store: &Arc<dyn ObjectStore>, key: &str) -> bytes::Bytes {
        let object = store.get(&Path::from(key)).await.unwrap();
        object.bytes().await.unwrap()
    }

    /// The library refuses a reserved namespace on its own, so the answer says
    /// `recorder` has read what `relay` sent before this request, while
    /// `follow_members` is not yet reading events.
    async fn read_by_recorder(relay: &Session) {
        let track = relay
            .subscriber()
            .subscribe(
                parse_namespace_path(".session/barrier"),
                "barrier".into(),
                Default::default(),
            )
            .await;
        assert!(track.is_err());
    }

    #[tokio::test]
    async fn a_failed_room_announcement_answer_still_finishes_the_participant_recordings() {
        // Arrange: on draft-18, answering a withdrawn request fails while the session stays up
        let sessions = crate::test_support::connected_sessions_for(&[moqt::Version::Draft18]).await;
        let publisher = crate::test_support::FakePublisher::spawn_room(&[]);
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let dir = crate::test_support::scratch_dir();
        let config = room_config(&publisher, &dir, &store, RecordingFormat::Mp4);
        let options = Arc::new(camera_options());
        let record_state = Arc::new(record_state(RoomState::Starting));
        let (_stop_sender, stop) = watch::channel(false);
        let relay = Arc::clone(&sessions.server);
        let recording = follow_members(
            &sessions.client.session,
            &config,
            &options,
            None,
            stop,
            &record_state,
        );
        let room = async {
            let SessionEvent::SubscribeNameSpace(room) = relay.receive_event().await.unwrap()
            else {
                panic!("expected SUBSCRIBE_NAMESPACE");
            };
            room.ok().await.unwrap();
            let SessionEvent::PublishNamespace(presence) = relay.receive_event().await.unwrap()
            else {
                panic!("expected the recorder's presence");
            };
            // Before the recorder's presence is answered: a participant joins,
            // and a namespace outside the room, which needs an answer, comes and goes.
            let outside = parse_namespace_path("anon/elsewhere");
            let _alice = relay
                .publisher()
                .begin_publish_namespace(parse_namespace_path(ALICE))
                .await
                .unwrap();
            read_by_recorder(&relay).await;
            let _outside = relay
                .publisher()
                .begin_publish_namespace(outside.clone())
                .await
                .unwrap();
            read_by_recorder(&relay).await;
            relay
                .publisher()
                .publish_namespace_done(outside)
                .await
                .unwrap();
            read_by_recorder(&relay).await;
            presence.ok().await.unwrap();
            loop {
                if let SessionEvent::Subscribe(catalog) = relay.receive_event().await.unwrap() {
                    catalog
                        .error(RequestErrorCode::TrackDoesNotExist, "no such track".into())
                        .await
                        .unwrap();
                }
            }
        };

        // Act
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                result = recording => result,
                () = room => unreachable!(),
            }
        })
        .await
        .unwrap();

        // Assert
        assert!(result.is_err());
        assert!(member_status(&record_state, ALICE).unwrap().finished);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_catalog_pauses_only_that_participant_until_a_readable_one() {
        // Arrange: alice's first catalog is already refused
        let publisher = crate::test_support::FakePublisher::spawn_room(&[ALICE, BOB]);
        let alice = crate::test_support::AudioParticipant::publish(&publisher, ALICE).await;
        alice.refuse_catalog().await;
        let bob = crate::test_support::AudioParticipant::publish(&publisher, BOB).await;
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let dir = crate::test_support::scratch_dir();
        let config = room_config(&publisher, &dir, &store, RecordingFormat::Mp4);
        let record_state = Arc::new(record_state(RoomState::Starting));
        let dispatcher = crate::test_support::unreachable_dispatcher();
        let (stop_sender, stop) = watch::channel(false);
        let publish = async {
            bob.write_audio(0..2).await;
            grown_past(&dir, "anon_room_bob-", 0).await;
            let paused = paused_member(&record_state, ALICE).await;
            alice.publish_catalog().await;
            alice.write_audio(0..2).await;
            let first = grown_past(&dir, "anon_room_alice-", 0).await;
            alice.refuse_catalog().await;
            alice.audio_released().await;
            alice.publish_catalog().await;
            alice.write_audio(2..3).await;
            let second = grown_past(&dir, "anon_room_alice-", first).await;
            alice.write_audio(3..4).await;
            grown_past(&dir, "anon_room_alice-", second).await;
            stop_sender.send(true).unwrap();
            paused
        };

        // Act
        let (result, paused) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(record(config, stop, &record_state, &dispatcher), publish)
        })
        .await
        .expect("the room recording did not end");

        // Assert: a paused participant keeps the room from counting as empty
        assert!(!paused.finished);
        assert_eq!(result.unwrap(), RoomRecording::Recorded);
        let error = member_status(&record_state, ALICE).unwrap().error.unwrap();
        assert!(error.starts_with("cannot read the catalog: "), "{error}");
        assert_eq!(member_status(&record_state, BOB).unwrap().error, None);
        let manifest = stored(&store, &format!("recording/{MANIFEST_NAME}")).await;
        let manifest: crate::manifest::Manifest = serde_json::from_slice(&manifest).unwrap();
        for (namespace, samples) in [(ALICE, 4), (BOB, 2)] {
            let member = manifest
                .members
                .iter()
                .find(|member| member.namespace == namespace)
                .unwrap();
            assert_eq!(member.files.len(), 1, "{namespace}");
            let file = stored(&store, &member.files[0].key).await;
            let events = crate::test_support::demux(&file);
            assert_eq!(
                crate::test_support::audio_samples(&events).len(),
                samples,
                "{namespace}"
            );
        }
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_catalog_does_not_fail_a_moq_room() {
        // Arrange
        let publisher = crate::test_support::FakePublisher::spawn_room(&[ALICE, BOB]);
        let alice = crate::test_support::AudioParticipant::publish(&publisher, ALICE).await;
        let bob = crate::test_support::AudioParticipant::publish(&publisher, BOB).await;
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let dir = crate::test_support::scratch_dir();
        let config = room_config(&publisher, &dir, &store, RecordingFormat::Moq);
        let record_state = Arc::new(record_state(RoomState::Starting));
        let dispatcher = crate::test_support::unreachable_dispatcher();
        let (stop_sender, stop) = watch::channel(false);
        let publish = async {
            alice.write_audio(0..2).await;
            bob.write_audio(0..2).await;
            alice.refuse_catalog().await;
            let paused = paused_member(&record_state, ALICE).await;
            // Alice leaves without ever publishing a readable catalog again.
            alice.end_catalog().await;
            while !member_status(&record_state, ALICE).unwrap().finished {
                tokio::task::yield_now().await;
            }
            stop_sender.send(true).unwrap();
            paused
        };

        take_dependency_calls();

        // Act
        let (result, paused) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(record(config, stop, &record_state, &dispatcher), publish)
        })
        .await
        .expect("the room recording did not end");

        // Assert: every object the room wrote is counted
        let written: Vec<_> = store.list(None).try_collect().await.unwrap();
        assert_eq!(
            take_dependency_calls(),
            vec![(Dependency::ObjectStore, Outcome::Ok); written.len()]
        );
        assert!(!paused.finished);
        assert_eq!(result.unwrap(), RoomRecording::Recorded);
        let error = member_status(&record_state, ALICE).unwrap().error.unwrap();
        assert!(error.starts_with("cannot read the catalog: "), "{error}");
        assert_eq!(member_status(&record_state, BOB).unwrap().error, None);
        let manifest = stored(&store, &format!("recording/{MANIFEST_NAME}")).await;
        let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
        assert_eq!(
            manifest["drafts"],
            serde_json::json!({ "msf": "draft-02", "loc": "draft-04" })
        );
        let members = manifest["members"].as_array().unwrap();
        assert_eq!(members.len(), 2, "{manifest}");
        for member in members {
            let [camera] = member["camera"].as_array().unwrap().as_slice() else {
                panic!("{manifest}");
            };
            stored(&store, camera.as_str().unwrap()).await;
        }
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    async fn assert_encrypted_catalog_fails_member(archive: bool) {
        // Arrange
        let namespace = "anon/room/alice";
        let publisher = crate::test_support::encrypted_catalog_publisher(namespace).await;
        let connection = RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let target = archive.then(|| {
            Arc::new(ArchiveTarget {
                store: Arc::new(object_store::memory::InMemory::new()),
                prefix: Path::from("archive"),
                clock: RecordingClock::started_at(0),
            })
        });
        let dir = crate::test_support::scratch_dir();
        let record_state = Arc::new(record_state(RoomState::Recording));
        let (_stop_sender, stop) = watch::channel(false);
        let recording = record_member(
            Arc::clone(&connection.session),
            namespace.to_string(),
            &dir,
            Arc::new(camera_options()),
            target,
            stop,
            Arc::clone(&record_state),
        );

        // Act
        let member = tokio::time::timeout(Duration::from_secs(5), recording)
            .await
            .expect("the encrypted catalog did not fail the member");

        // Assert
        assert!(member.files.files.is_empty());
        assert!(member.files.screen_share.is_empty());
        let members = lock(&record_state).members.clone();
        assert_eq!(
            members[0].error.as_deref(),
            Some(crate::archive_receiver::E2EE_RECORDING_UNSUPPORTED)
        );
        assert!(members[0].finished);
        connection.close().await;
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn an_encrypted_catalog_surfaces_the_error_in_the_room_record() {
        assert_encrypted_catalog_fails_member(false).await;
    }

    #[tokio::test]
    async fn an_encrypted_catalog_surfaces_the_error_in_the_room_archive() {
        assert_encrypted_catalog_fails_member(true).await;
    }

    #[tokio::test]
    async fn a_participant_is_listed_as_soon_as_its_recording_is_created() {
        // Arrange
        let sessions = crate::test_support::connected_sessions().await;
        let record_state = Arc::new(record_state(RoomState::Recording));
        let (_stop_sender, stop) = watch::channel(false);
        let before = now_ms();

        // Act
        let recording = record_member(
            Arc::clone(&sessions.client.session),
            "anon/room/alice".to_string(),
            std::path::Path::new("unused"),
            Arc::new(camera_options()),
            None,
            stop,
            Arc::clone(&record_state),
        );

        // Assert
        let listed = lock(&record_state).members.clone();
        assert!((before..=now_ms()).contains(&listed[0].started_at_ms));
        assert_eq!(
            listed,
            [MemberStatus {
                namespace: "anon/room/alice".to_string(),
                started_at_ms: listed[0].started_at_ms,
                finished: false,
                error: None,
            }]
        );
        drop(recording);
        sessions.client.close().await;
    }

    #[tokio::test]
    async fn a_finished_transcript_names_its_archive_and_finishes_only_its_own_member() {
        // Arrange: another member is listed first
        let namespace = "anon/room/bots/transcriber";
        let mut publisher = crate::test_support::FakePublisher::spawn();
        publisher
            .origin
            .ensure_track(
                &parse_namespace_path(namespace),
                &moqt::TrackName::from(TRANSCRIPT_TRACK_NAME),
                0,
                moqt::publish::Retention::NewestOnly,
            )
            .await
            .unwrap();
        let connection = RelayConnection::connect(&publisher.url, false, None)
            .await
            .unwrap();
        let record_state = Arc::new(record_state(RoomState::Recording));
        lock(&record_state).members.push(MemberStatus {
            namespace: "anon/room/alice".to_string(),
            started_at_ms: 1,
            finished: false,
            error: None,
        });
        let (stop_sender, stop) = watch::channel(false);
        let recording = tokio::spawn(record_transcript(
            Arc::clone(&connection.session),
            namespace.to_string(),
            std::path::Path::new("out"),
            Arc::new(ArchiveTarget {
                store: Arc::new(object_store::memory::InMemory::new()),
                prefix: Path::from("archive"),
                clock: RecordingClock::started_at(0),
            }),
            stop,
            Arc::clone(&record_state),
        ));
        publisher.served.recv().await.unwrap();

        // Act
        stop_sender.send(true).unwrap();
        let recorded = recording.await.unwrap();

        // Assert
        let members = lock(&record_state).members.clone();
        let started_at_ms = members[1].started_at_ms;
        assert_eq!(
            recorded.files.files,
            [RecordedFile {
                path: PathBuf::from(format!("out/transcript-{started_at_ms}-1.jsonl")),
                key: Some(Path::from(format!(
                    "archive/{namespace}/{started_at_ms}-1/manifest.json"
                ))),
                capture_origin: None,
            }]
        );
        assert_eq!(members[1].namespace, namespace);
        assert_eq!(
            members.iter().map(|m| m.finished).collect::<Vec<_>>(),
            [false, true]
        );
        connection.close().await;
    }

    #[tokio::test]
    async fn a_panicked_participant_is_left_out_of_an_mp4_recording() {
        // Arrange
        let result = panicked_member().await;
        let (errors, _guard) = crate::test_support::ErrorLogs::capture();

        // Act
        let files = member_finished(result, false, "1");

        // Assert: the log says which recording lost the participant
        assert!(files.unwrap().is_none());
        assert_eq!(
            errors.take(),
            [(
                "participant recording task failed".to_string(),
                Some("1".to_string())
            )]
        );
    }

    #[tokio::test]
    async fn a_panicked_participant_fails_a_moq_recording() {
        // Arrange
        let result = panicked_member().await;

        // Act
        let files = member_finished(result, true, "1");

        // Assert
        assert!(files.is_err());
    }

    #[test]
    fn groups_a_rejoined_participant_and_orders_by_first_recording() {
        // Arrange: b recorded first; a left and joined again, sharing the screen both times
        let recorded_files = vec![
            member("a", &[("a-2.mp4", 5_000)], &[("a-share-2.mp4", 6_000)]),
            member("b", &[("b.mp4", 0)], &[]),
            member("a", &[("a-1.mp4", 1_000)], &[("a-share-1.mp4", 2_000)]),
        ];

        // Act
        let members = by_member(recorded_files);

        // Assert
        assert_eq!(
            members,
            [
                member("b", &[("b.mp4", 0)], &[]),
                member(
                    "a",
                    &[("a-1.mp4", 1_000), ("a-2.mp4", 5_000)],
                    &[("a-share-1.mp4", 2_000), ("a-share-2.mp4", 6_000)]
                ),
            ]
        );
    }

    const LIMITS: RecordingLimits = RecordingLimits {
        max_duration: Duration::from_secs(7200),
        empty_room_timeout: Duration::from_secs(300),
    };

    #[test]
    fn an_empty_room_stops_five_minutes_after_the_start() {
        // Arrange
        let start = Instant::now();

        // Act
        let auto_stop = AutoStop::new(start, LIMITS);

        // Assert
        assert_eq!(auto_stop.next().0, start + Duration::from_secs(300));
    }

    #[test]
    fn the_empty_room_timer_runs_only_while_nobody_is_recorded() {
        // Arrange
        let start = Instant::now();
        let mut auto_stop = AutoStop::new(start, LIMITS);
        let joined = start + Duration::from_secs(60);
        let left = start + Duration::from_secs(600);

        // Act
        auto_stop.members_changed(1, joined);
        let while_recorded = auto_stop.next().0;
        auto_stop.members_changed(0, left);
        auto_stop.members_changed(0, left + Duration::from_secs(10));

        // Assert: a second empty report keeps the first deadline
        assert_eq!(while_recorded, start + Duration::from_secs(7200));
        assert_eq!(auto_stop.next().0, left + Duration::from_secs(300));
    }

    #[test]
    fn the_maximum_length_wins_over_a_later_empty_room_deadline() {
        // Arrange
        let start = Instant::now();
        let mut auto_stop = AutoStop::new(start, LIMITS);

        auto_stop.members_changed(1, start + Duration::from_secs(10));

        // Act: the last participant leaves 100 s before the maximum length
        auto_stop.members_changed(0, start + Duration::from_secs(7100));

        // Assert
        assert_eq!(
            auto_stop.next(),
            (
                start + Duration::from_secs(7200),
                "the recording reached its maximum length"
            )
        );
    }
}
