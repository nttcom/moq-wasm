use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use broadcast::{join_namespace, parse_namespace_path};
use bytes::Bytes;
use moqt::{
    RequestErrorCode, Session, SessionEvent, TrackName, TrackNamespace,
    fetch::{
        FetchDataSender, FetchHandler, FetchParams, JoinedSubscription, resolve_fetch_range,
        resolve_joining_fetch,
    },
    object::{ContentExists, GroupOrder, Location, Object},
    subscribe::FilterType,
};
use msf::CATALOG_TRACK_NAME;
use tokio::{
    sync::{Semaphore, mpsc},
    task::{AbortHandle, JoinError, JoinHandle, JoinSet},
};

use crate::{
    archive_reader::{
        OpenError, StoredEntry, StoredRecording, StoredTrack, decode_object, in_fetch_range,
    },
    relay::{RelayConnection, ServiceToken},
    vod::{BuiltTrack, build_tracks},
};

pub(crate) const RENEW_AFTER: Duration = Duration::from_secs(60);
const MAX_FETCHES: usize = 4;

pub(crate) struct ReplayTask {
    handle: JoinHandle<()>,
    session: Arc<Session>,
    lease_sender: mpsc::WeakSender<()>,
    started_at_ms: u64,
}

pub(crate) struct ReplayLease {
    _lease_sender: mpsc::Sender<()>,
}

impl ReplayLease {
    pub(crate) fn new(lease_sender: mpsc::Sender<()>) -> Self {
        Self {
            _lease_sender: lease_sender,
        }
    }
}

impl ReplayTask {
    pub(crate) async fn run(
        recording: StoredRecording,
        relay: &str,
        verify_certificate: bool,
        token: &ServiceToken,
    ) -> Result<(Self, ReplayLease), OpenError> {
        let started_at_ms = recording.started_at_ms;
        let tracks = ReplayTracks::open(recording).await?;
        let connection = RelayConnection::connect_service(relay, verify_certificate, token).await?;
        for namespace in tracks.namespaces() {
            if let Err(error) = connection
                .session
                .publisher()
                .publish_namespace(parse_namespace_path(namespace))
                .await
            {
                connection.close().await;
                return Err(anyhow::Error::from(error).into());
            }
        }
        let session = connection.session.clone();
        let (lease_sender, lease_receiver) = mpsc::channel(1);
        let handle = tokio::spawn(async move {
            if let Err(error) = serve(&connection.session, Arc::new(tracks), lease_receiver).await {
                tracing::warn!(%error, "recording replay stopped");
            }
            connection.close().await;
        });
        let task = Self {
            handle,
            session,
            lease_sender: lease_sender.downgrade(),
            started_at_ms,
        };
        Ok((task, ReplayLease::new(lease_sender)))
    }

    pub(crate) fn lease(&self) -> Option<ReplayLease> {
        self.lease_sender.upgrade().map(ReplayLease::new)
    }

    pub(crate) fn started_at_ms(&self) -> u64 {
        self.started_at_ms
    }

    pub(crate) fn is_active(&self) -> bool {
        !self.handle.is_finished()
    }
}

impl Drop for ReplayTask {
    fn drop(&mut self) {
        self.session
            .close_with_error(moqt::TerminationErrorCode::NoError, "replay ended");
        self.handle.abort();
    }
}

struct ReplayTracks {
    recording: StoredRecording,
    built: Vec<Arc<BuiltTrack>>,
}

impl ReplayTracks {
    async fn open(recording: StoredRecording) -> Result<Self, OpenError> {
        let built = build_tracks(&recording)
            .await?
            .into_iter()
            .map(Arc::new)
            .collect();
        Ok(Self { recording, built })
    }

    fn namespaces(&self) -> impl Iterator<Item = &str> {
        self.built
            .iter()
            .filter(|track| track.name == CATALOG_TRACK_NAME)
            .map(|track| track.namespace.as_str())
    }

    fn find(&self, namespace: &TrackNamespace, name: &TrackName) -> Option<ReplayTrack> {
        let namespace = join_namespace(&namespace.utf8_fields()?);
        let name = name.to_str()?;
        if let Some(track) = self
            .built
            .iter()
            .find(|track| track.namespace == namespace && track.name == name)
        {
            return Some(ReplayTrack::Built(track.clone()));
        }
        self.recording
            .tracks
            .iter()
            .find(|track| track.namespace == namespace && track.name == name)
            .cloned()
            .map(ReplayTrack::Stored)
    }
}

#[derive(Clone)]
enum ReplayTrack {
    Stored(Arc<StoredTrack>),
    Built(Arc<BuiltTrack>),
}

impl ReplayTrack {
    fn last(&self) -> Location {
        match self {
            Self::Stored(track) => track.last,
            Self::Built(track) => track.object.location,
        }
    }
}

async fn serve(
    session: &Arc<Session>,
    tracks: Arc<ReplayTracks>,
    mut lease_receiver: mpsc::Receiver<()>,
) -> Result<()> {
    let mut fetches = JoinSet::new();
    let slots = Arc::new(Semaphore::new(MAX_FETCHES));
    let mut active: HashMap<u64, AbortHandle> = HashMap::new();
    let mut subscriptions: HashMap<u64, (ReplayTrack, JoinedSubscription)> = HashMap::new();
    loop {
        let event = tokio::select! {
            None = lease_receiver.recv() => break,
            _ = session.closed() => break,
            Some(result) = fetches.join_next(), if !fetches.is_empty() => {
                fetch_finished(result, &mut active);
                continue;
            },
            event = session.receive_event() => event?,
        };
        match event {
            SessionEvent::Fetch(handler) => {
                let (track, start, end) = match fetch_target(&tracks, &subscriptions, &handler) {
                    Ok(target) => target,
                    Err((code, reason)) => {
                        handler.error(code, reason).await?;
                        continue;
                    }
                };
                let request_id = handler.request_id;
                let session = session.clone();
                let tracks = tracks.clone();
                let slots = slots.clone();
                let task = fetches.spawn(async move {
                    // The semaphore is never closed.
                    let _slot = slots.acquire_owned().await.expect("FETCH slots closed");
                    (
                        request_id,
                        send_fetch(&session, &tracks, track, handler, start, end).await,
                    )
                });
                active.insert(request_id, task);
            }
            SessionEvent::FetchCancel(handler) => {
                if let Some(task) = active.remove(&handler.request_id()) {
                    task.abort();
                }
            }
            SessionEvent::Subscribe(handler) => {
                match tracks.find(&handler.track_namespace, &handler.track_name) {
                    Some(track) if handler.filter_type == FilterType::LargestObject => {
                        handler
                            .ok(
                                Duration::ZERO,
                                ContentExists::True {
                                    location: track.last(),
                                },
                            )
                            .await?;
                        let joined = JoinedSubscription {
                            filter_type: handler.filter_type,
                            forward: handler.forward,
                        };
                        subscriptions.insert(handler.request_id(), (track, joined));
                    }
                    Some(_) => {
                        handler
                            .error(
                                RequestErrorCode::NotSupported,
                                "recorded objects are available through FETCH".into(),
                            )
                            .await?
                    }
                    None => {
                        handler
                            .error(
                                RequestErrorCode::TrackDoesNotExist,
                                "no such recorded track".into(),
                            )
                            .await?
                    }
                }
            }
            SessionEvent::SubscribeUpdate(handler) => {
                if let Some((track, joined)) =
                    subscriptions.get_mut(&handler.subscription_request_id())
                {
                    joined.forward = handler.forward();
                    handler.ok(Some(track.last()));
                }
            }
            SessionEvent::Unsubscribe(handler) => {
                subscriptions.remove(&handler.subscribe_id());
            }
            SessionEvent::TrackStatus(handler) => {
                match tracks.find(handler.track_namespace(), handler.track_name()) {
                    Some(track) => {
                        handler
                            .ok(
                                Duration::ZERO,
                                ContentExists::True {
                                    location: track.last(),
                                },
                                moqt::TrackProperties::default(),
                            )
                            .await?
                    }
                    None => {
                        handler
                            .error(
                                RequestErrorCode::TrackDoesNotExist,
                                "no such recorded track".into(),
                            )
                            .await?
                    }
                }
            }
            SessionEvent::Disconnected() => break,
            _ => {}
        }
    }
    Ok(())
}

/// A Joining Fetch resolves against the Largest Location its SUBSCRIBE was
/// answered with (draft-14 §9.16.2), and is refused where the relay refuses
/// it (draft-18 §10.12.2).
fn fetch_target(
    tracks: &ReplayTracks,
    subscriptions: &HashMap<u64, (ReplayTrack, JoinedSubscription)>,
    handler: &FetchHandler,
) -> Result<(ReplayTrack, Location, Location), (RequestErrorCode, String)> {
    if let Some((request_id, joining_start)) = handler.joining() {
        let (track, joined) = subscriptions.get(&request_id).ok_or((
            RequestErrorCode::InvalidJoiningRequestId,
            "no subscription has the joining request id".to_string(),
        ))?;
        let (start, end) = handler
            .check_joining(*joined)
            .and_then(|()| resolve_joining_fetch(joining_start, Some(track.last())))
            .map_err(|error| {
                (
                    error
                        .request_error_code()
                        .unwrap_or(RequestErrorCode::InvalidRange),
                    error.to_string(),
                )
            })?;
        return Ok((track.clone(), start, end));
    }
    let FetchParams::Standalone {
        track_namespace,
        track_name,
        start_location,
        end_location,
    } = &handler.fetch.fetch_params
    else {
        unreachable!("only a Standalone Fetch joins no subscription");
    };
    let track = tracks.find(track_namespace, track_name).ok_or((
        RequestErrorCode::TrackDoesNotExist,
        "no such recorded track".to_string(),
    ))?;
    let end =
        resolve_fetch_range(*start_location, *end_location, Some(track.last())).map_err(|_| {
            (
                RequestErrorCode::InvalidRange,
                "invalid recording range".to_string(),
            )
        })?;
    Ok((track, *start_location, end))
}

fn fetch_finished(
    result: Result<(u64, Result<()>), JoinError>,
    active: &mut HashMap<u64, AbortHandle>,
) {
    match result {
        Ok((request_id, result)) => {
            active.remove(&request_id);
            if let Err(error) = result {
                tracing::warn!(request_id, %error, "recording FETCH failed");
            }
        }
        Err(error) => {
            active.retain(|_, task| task.id() != error.id());
            if error.is_panic() {
                tracing::error!(%error, "recording FETCH panicked");
            }
        }
    }
}

async fn send_fetch(
    session: &Session,
    tracks: &ReplayTracks,
    track: ReplayTrack,
    handler: FetchHandler,
    start: Location,
    end: Location,
) -> Result<()> {
    let objects = match FetchObjects::prepare(&tracks.recording, &track, start, end).await {
        Ok(Some(objects)) => objects,
        Ok(None) => {
            handler
                .error(
                    RequestErrorCode::NoObjects,
                    "no recorded objects in this range".into(),
                )
                .await?;
            return Ok(());
        }
        Err(error) => {
            handler
                .error(
                    RequestErrorCode::MalformedTrack,
                    "recording data failed integrity validation".into(),
                )
                .await?;
            return Err(error);
        }
    };
    handler.ok(end == track.last().end_after(), end).await?;
    let sender = session
        .publisher()
        .create_fetch_stream(handler.request_id)
        .await?;
    match objects
        .send(&tracks.recording, &sender, handler.group_order)
        .await
    {
        Ok(()) => sender.close().await,
        Err(error) => {
            let _ = sender
                .reset(moqt::object::DataStreamResetCode::InternalError)
                .await;
            Err(error)
        }
    }
}

enum FetchObjects {
    Stored(Arc<StoredTrack>, Vec<StoredEntry>, (usize, Bytes)),
    Built(Object),
}

impl FetchObjects {
    async fn prepare(
        recording: &StoredRecording,
        track: &ReplayTrack,
        start: Location,
        end: Location,
    ) -> Result<Option<Self>> {
        match track {
            ReplayTrack::Built(track) => Ok(in_fetch_range(track.object.location, start, end)
                .then(|| Self::Built(track.object.clone()))),
            ReplayTrack::Stored(track) => {
                let entries = recording.entries(track, start, end).await?;
                let Some(first_entry) = entries.first() else {
                    return Ok(None);
                };
                let first = first_entry.chunk;
                let mut chunks: HashSet<usize> = entries.iter().map(|entry| entry.chunk).collect();
                chunks.remove(&first);
                // Check the data before FETCH_OK: a failure after it resets the stream, which can discard the FETCH header too.
                for chunk in chunks {
                    recording.data(&track.chunks[chunk]).await?;
                }
                let data = recording.data(&track.chunks[first]).await?;
                Ok(Some(Self::Stored(track.clone(), entries, (first, data))))
            }
        }
    }

    async fn send(
        self,
        recording: &StoredRecording,
        sender: &FetchDataSender,
        group_order: GroupOrder,
    ) -> Result<()> {
        let (track, mut entries, (kept_chunk, mut data)) = match self {
            Self::Built(object) => return sender.send_object(&object).await,
            Self::Stored(track, entries, kept) => (track, entries, kept),
        };
        if group_order == GroupOrder::Descending {
            entries.sort_by(|a, b| {
                b.location
                    .group_id
                    .cmp(&a.location.group_id)
                    .then(a.location.object_id.cmp(&b.location.object_id))
            });
        }
        let mut cached_chunk = Some(kept_chunk);
        for entry in entries {
            if cached_chunk != Some(entry.chunk) {
                data = recording.data(&track.chunks[entry.chunk]).await?;
                cached_chunk = Some(entry.chunk);
            }
            sender
                .send_object(&decode_object(&entry.value, &data)?)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        store::RecordingStore,
        test_support::{
            FailingStore, connected_sessions, connected_sessions_for, recorded_camera,
            stored_object, stored_recording, stored_room_in,
        },
    };
    use broadcast::following::CatalogStream;
    use moqt::{
        fetch::{Fetch, FetchOption},
        object::{ExtensionHeaders, ForwardingPreference, Object, ObjectStatus},
        subscribe::SubscribeOption,
    };
    use object_store::{ObjectStoreExt, PutPayload, path::Path};

    #[tokio::test]
    async fn a_panicked_fetch_leaves_the_active_set() {
        // Arrange
        let mut fetches = JoinSet::new();
        let mut active = HashMap::new();
        let panicked = fetches.spawn(async { panic!("FETCH task panicked") });
        let running = fetches.spawn(std::future::pending());
        active.insert(1, panicked);
        active.insert(2, running);

        // Act
        let result = fetches.join_next().await.unwrap();
        fetch_finished(result, &mut active);

        // Assert: only the panicked FETCH leaves the active set
        assert_eq!(active.keys().copied().collect::<Vec<_>>(), [2]);
    }

    #[tokio::test]
    async fn a_failed_fetch_leaves_the_active_set() {
        // Arrange
        let mut fetches = JoinSet::new();
        let mut active = HashMap::new();
        active.insert(
            1,
            fetches.spawn(async { (1, Err(anyhow::anyhow!("object store unavailable"))) }),
        );

        // Act
        let result = fetches.join_next().await.unwrap();
        fetch_finished(result, &mut active);

        // Assert
        assert!(active.is_empty());
    }

    #[tokio::test]
    async fn leases_keep_replay_alive_until_the_last_one_is_dropped_and_fetch_preserves_objects() {
        // Arrange
        let make = |group_id, object_id, payload, status| Object {
            location: Location {
                group_id,
                object_id,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 2 },
            publisher_priority: 17,
            status,
            extension_headers: ExtensionHeaders::from_immutable_extensions(vec![
                Bytes::from_static(&[0x02, 0x05, 0x0D, 0x02, b'a', b'b']),
            ]),
            payload,
            ends_group: false,
        };
        let objects = vec![
            make(
                3,
                1,
                Bytes::from(vec![8; 4 * 1024 * 1024]),
                ObjectStatus::Normal,
            ),
            make(1, 0, Bytes::from_static(b"first"), ObjectStatus::Normal),
            make(3, 2, Bytes::new(), ObjectStatus::EndOfTrack),
        ];
        let (store, recording) = stored_recording(vec![("video", objects.clone())]).await;
        let namespace = parse_namespace_path(&recording.tracks[0].namespace);
        let corrupt_key =
            object_store::path::Path::from(recording.tracks[0].chunks[0]["data"].as_str().unwrap());
        let pair = tokio::time::timeout(Duration::from_secs(5), connected_sessions())
            .await
            .expect("connect sessions");
        let server = pair.server.clone();
        let (lease_sender, lease_receiver) = mpsc::channel(1);
        let other_lease_sender = lease_sender.clone();
        let serving = tokio::spawn(async move {
            serve(
                &server,
                Arc::new(ReplayTracks::open(recording).await.unwrap()),
                lease_receiver,
            )
            .await
        });
        let start = Location {
            group_id: 0,
            object_id: 0,
        };
        let end = Location {
            group_id: 4,
            object_id: 0,
        };
        let mut subscriber = pair.client.session.subscriber();

        // Act
        let handle = tokio::time::timeout(
            Duration::from_secs(5),
            subscriber.fetch(
                namespace.clone(),
                "video".into(),
                start,
                end,
                FetchOption::default(),
            ),
        )
        .await
        .expect("first FETCH response")
        .unwrap();
        let mut fetched = tokio::time::timeout(
            Duration::from_secs(5),
            subscriber.accept_fetch_receiver(&handle),
        )
        .await
        .expect("first FETCH stream")
        .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut objects = Vec::new();
            while let Fetch::Object(object) = fetched.receive().await.unwrap() {
                objects.push(object);
            }
            objects
        })
        .await
        .unwrap();

        // Assert
        assert_eq!(
            received,
            [objects[1].clone(), objects[0].clone(), objects[2].clone()]
        );
        store
            .object_store()
            .put(&corrupt_key, PutPayload::from("damaged"))
            .await
            .unwrap();
        let rejected = tokio::time::timeout(
            Duration::from_secs(5),
            subscriber.fetch(
                namespace.clone(),
                "video".into(),
                start,
                end,
                FetchOption::default(),
            ),
        )
        .await
        .expect("second FETCH response");
        assert!(rejected.is_err());
        drop(lease_sender);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !serving.is_finished(),
            "one remaining lease must keep replay alive"
        );
        drop(other_lease_sender);
        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .expect("server close")
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), pair.client.close())
            .await
            .expect("client close");
    }

    /// Fetches `start..end` of a video track recorded from `objects` in `chunk + 1` chunks, and
    /// returns the payloads with the number of times the data of chunk `chunk` was read.
    async fn fetch_counting_chunk_reads(
        objects: Vec<Object>,
        start: Location,
        end: Location,
        chunk: usize,
    ) -> (Vec<Bytes>, usize) {
        let counting = Arc::new(FailingStore::new(Path::from("unused"), 0));
        let store = RecordingStore::from_object_store(counting.clone());
        let recording = stored_room_in(
            &store,
            vec![("anon/room/alice", vec![vec![("video", objects)]])],
        )
        .await;
        assert_eq!(recording.tracks[0].chunks.len(), chunk + 1);
        let data_key = Path::from(recording.tracks[0].chunks[chunk]["data"].as_str().unwrap());
        let namespace = parse_namespace_path(&recording.tracks[0].namespace);
        let pair = connected_sessions().await;
        let server = pair.server.clone();
        let (_lease_sender, lease_receiver) = mpsc::channel(1);
        let tracks = Arc::new(ReplayTracks::open(recording).await.unwrap());
        counting.reset_gets();
        tokio::spawn(async move { serve(&server, tracks, lease_receiver).await });
        let mut subscriber = pair.client.session.subscriber();
        let handle = tokio::time::timeout(
            Duration::from_secs(5),
            subscriber.fetch(
                namespace,
                "video".into(),
                start,
                end,
                FetchOption::default(),
            ),
        )
        .await
        .expect("FETCH response")
        .unwrap();
        let mut fetched = tokio::time::timeout(
            Duration::from_secs(5),
            subscriber.accept_fetch_receiver(&handle),
        )
        .await
        .expect("FETCH stream")
        .unwrap();
        let mut payloads = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Fetch::Object(object) = fetched.receive().await.unwrap() {
                payloads.push(object.payload);
            }
        })
        .await
        .expect("FETCH completion");
        let reads = counting.gets_of(&data_key);
        pair.client.close().await;
        (payloads, reads)
    }

    #[tokio::test]
    async fn a_fetch_within_one_chunk_reads_the_chunk_data_once() {
        // Arrange
        let objects = vec![stored_object(0, 0, "first"), stored_object(0, 1, "second")];
        let start = Location {
            group_id: 0,
            object_id: 0,
        };
        let end = Location {
            group_id: 1,
            object_id: 0,
        };

        // Act
        let (payloads, reads) = fetch_counting_chunk_reads(objects, start, end, 0).await;

        // Assert
        assert_eq!(
            payloads,
            [Bytes::from_static(b"first"), Bytes::from_static(b"second")]
        );
        assert_eq!(reads, 1);
    }

    #[tokio::test]
    async fn a_fetch_starting_in_a_higher_chunk_reads_that_chunk_data_once() {
        // Arrange: chunk 0 is group 6, then a late group-5 object starts chunk 1 before another group-6 object
        let objects = vec![
            stored_object(6, 0, vec![b'a'; 3 * 1024 * 1024]),
            stored_object(5, 60, vec![b'b'; 3 * 1024 * 1024]),
            stored_object(6, 1, "last"),
        ];
        let start = Location {
            group_id: 5,
            object_id: 60,
        };
        let end = Location {
            group_id: 6,
            object_id: 1,
        };

        // Act
        let (payloads, reads) = fetch_counting_chunk_reads(objects, start, end, 1).await;

        // Assert: the first entry's chunk stays loaded from before FETCH_OK through sending
        assert_eq!(
            payloads.iter().map(Bytes::len).collect::<Vec<_>>(),
            [3 * 1024 * 1024, 3 * 1024 * 1024]
        );
        assert_eq!(reads, 1);
    }

    #[tokio::test]
    async fn a_joining_fetch_returns_the_groups_before_the_last_object_as_a_live_publisher_would() {
        // Arrange
        let objects = vec![
            stored_object(1, 0, "g1"),
            stored_object(5, 0, "g5"),
            stored_object(7, 0, "g7a"),
            stored_object(7, 1, "g7b"),
        ];
        let (_store, recording) = stored_recording(vec![("video", objects.clone())]).await;
        let namespace = parse_namespace_path(&recording.tracks[0].namespace);
        let pair = connected_sessions().await;
        let server = pair.server.clone();
        let (_lease_sender, lease_receiver) = mpsc::channel(1);
        let tracks = Arc::new(ReplayTracks::open(recording).await.unwrap());
        tokio::spawn(async move { serve(&server, tracks, lease_receiver).await });
        let mut subscriber = pair.client.session.subscriber();
        let subscription = subscriber
            .subscribe(
                namespace,
                "video".into(),
                SubscribeOption {
                    filter_type: FilterType::LargestObject,
                    ..SubscribeOption::default()
                },
            )
            .await
            .unwrap();
        let fetch = async |subscriber: &mut moqt::Subscriber, handle| {
            let mut receiver = subscriber.accept_fetch_receiver(&handle).await.unwrap();
            let mut payloads = Vec::new();
            while let Fetch::Object(object) = receiver.receive().await.unwrap() {
                payloads.push(object.payload);
            }
            payloads
        };

        // Act
        let mut joined = Vec::new();
        for joining_start in [0, 2] {
            let handle = subscriber
                .fetch_relative_joining(&subscription, joining_start, FetchOption::default())
                .await
                .unwrap();
            joined.push(
                tokio::time::timeout(Duration::from_secs(5), fetch(&mut subscriber, handle))
                    .await
                    .unwrap(),
            );
        }

        // Assert: offset 0 takes the last group; offset 2 starts at group 5, two ids before it, though group 6 was never published
        assert_eq!(joined, [vec!["g7a", "g7b"], vec!["g5", "g7a", "g7b"]]);
        pair.client.close().await;
    }

    #[tokio::test]
    async fn a_joining_fetch_is_refused_while_its_subscription_does_not_forward() {
        // Arrange: draft-18 §10.12.2 refuses to join a subscription with Forward State 0
        let (_store, recording) =
            stored_recording(vec![("video", vec![stored_object(1, 0, "g1")])]).await;
        let namespace = parse_namespace_path(&recording.tracks[0].namespace);
        let pair = connected_sessions_for(&[moqt::Version::Draft18]).await;
        let server = pair.server.clone();
        let (_lease_sender, lease_receiver) = mpsc::channel(1);
        let tracks = Arc::new(ReplayTracks::open(recording).await.unwrap());
        tokio::spawn(async move { serve(&server, tracks, lease_receiver).await });
        let mut subscriber = pair.client.session.subscriber();
        let subscription = subscriber
            .subscribe(
                namespace,
                "video".into(),
                SubscribeOption {
                    filter_type: FilterType::LargestObject,
                    forward: false,
                    ..SubscribeOption::default()
                },
            )
            .await
            .unwrap();

        // Act: join, turn Forward on, join again
        let mut answers = Vec::new();
        for forward in [false, true] {
            if forward {
                subscriber
                    .update_forward(&subscription, true)
                    .await
                    .unwrap();
            }
            let answer = tokio::time::timeout(
                Duration::from_secs(5),
                subscriber.fetch_relative_joining(&subscription, 0, FetchOption::default()),
            )
            .await
            .expect("no answer to the Joining FETCH");
            answers.push(answer);
        }

        // Assert
        let [refused, accepted] = <[_; 2]>::try_from(answers).ok().unwrap();
        assert!(accepted.is_ok(), "{:?}", accepted.err());
        assert!(
            matches!(
                refused,
                Err(moqt::RequestFailure::Rejected {
                    code: RequestErrorCode::InvalidRange,
                    ..
                })
            ),
            "{:?}",
            refused.err()
        );
        pair.client.close().await;
    }

    #[tokio::test]
    async fn an_update_turning_forward_on_is_told_the_largest_object() {
        // Arrange
        let (_store, recording) = stored_recording(vec![(
            "video",
            vec![stored_object(1, 0, "g1"), stored_object(5, 2, "g5")],
        )])
        .await;
        let namespace = parse_namespace_path(&recording.tracks[0].namespace);
        let pair = connected_sessions_for(&[moqt::Version::Draft18]).await;
        let server = pair.server.clone();
        let (_lease_sender, lease_receiver) = mpsc::channel(1);
        let tracks = Arc::new(ReplayTracks::open(recording).await.unwrap());
        tokio::spawn(async move { serve(&server, tracks, lease_receiver).await });
        let mut subscriber = pair.client.session.subscriber();
        let subscription = subscriber
            .subscribe(
                namespace,
                "video".into(),
                SubscribeOption {
                    filter_type: FilterType::LargestObject,
                    forward: false,
                    ..SubscribeOption::default()
                },
            )
            .await
            .unwrap();

        // Act
        let answer = subscriber
            .send_forward_update(&subscription, true)
            .await
            .unwrap();
        let largest = tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("no answer to the update")
            .unwrap();

        // Assert
        assert_eq!(
            largest,
            Some(Location {
                group_id: 5,
                object_id: 2,
            })
        );
        pair.client.close().await;
    }

    #[tokio::test]
    async fn a_fetch_beyond_the_limit_waits_for_a_slot() {
        // Arrange: each FETCH sends an object larger than the client's stream
        // window, so it runs until its stream is read
        let object = stored_object(0, 0, Bytes::from(vec![8; 4 * 1024 * 1024]));
        let (_store, recording) = stored_recording(vec![("video", vec![object.clone()])]).await;
        let namespace = parse_namespace_path(&recording.tracks[0].namespace);
        let tracks = Arc::new(ReplayTracks::open(recording).await.unwrap());
        let pair = connected_sessions().await;
        let server = pair.server.clone();
        let (_lease_sender, lease_receiver) = mpsc::channel(1);
        tokio::spawn(async move { serve(&server, tracks, lease_receiver).await });
        let start = Location {
            group_id: 0,
            object_id: 0,
        };
        let end = Location {
            group_id: 1,
            object_id: 0,
        };
        let fetch = |mut subscriber: moqt::Subscriber| {
            let namespace = namespace.clone();
            async move {
                let handle = subscriber
                    .fetch(
                        namespace,
                        "video".into(),
                        start,
                        end,
                        FetchOption::default(),
                    )
                    .await?;
                let mut received = subscriber.accept_fetch_receiver(&handle).await?;
                let mut objects = Vec::new();
                while let Fetch::Object(object) = received.receive().await? {
                    objects.push(object);
                }
                anyhow::Ok(objects)
            }
        };
        let mut running = Vec::new();
        for _ in 0..MAX_FETCHES {
            let mut subscriber = pair.client.session.subscriber();
            let handle = tokio::time::timeout(
                Duration::from_secs(5),
                subscriber.fetch(
                    namespace.clone(),
                    "video".into(),
                    start,
                    end,
                    FetchOption::default(),
                ),
            )
            .await
            .expect("FETCH_OK within the limit")
            .unwrap();
            running.push((subscriber, handle));
        }

        // Act
        let waiting = tokio::spawn(fetch(pair.client.session.subscriber()));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let waited = !waiting.is_finished();
        for (mut subscriber, handle) in running {
            let mut received = subscriber.accept_fetch_receiver(&handle).await.unwrap();
            while let Fetch::Object(_) = received.receive().await.unwrap() {}
        }
        let objects = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the waiting FETCH is answered once a slot frees")
            .unwrap()
            .unwrap();

        // Assert
        assert!(
            waited,
            "the FETCH beyond the limit waits while every slot is taken"
        );
        assert_eq!(objects, [object]);
        pair.client.close().await;
    }

    #[tokio::test]
    async fn a_subscriber_joining_the_replay_reads_the_vod_catalog_and_the_full_timeline() {
        // Arrange
        let recording = recorded_camera().await;
        let namespace_path = recording.tracks[0].namespace.clone();
        let tracks = Arc::new(ReplayTracks::open(recording).await.unwrap());
        let pair = connected_sessions().await;
        let server = pair.server.clone();
        let (_lease_sender, lease_receiver) = mpsc::channel(1);
        tokio::spawn(async move { serve(&server, tracks, lease_receiver).await });

        // Act
        let session = moqt::client::Session::new(
            Arc::into_inner(pair.client.session).expect("the test holds the only reference"),
        );
        let namespace: Vec<String> = parse_namespace_path(&namespace_path)
            .utf8_fields()
            .expect("the recorded namespace is UTF-8")
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut catalogs = CatalogStream::open(&session, &namespace, None)
            .await
            .unwrap();
        let catalog = tokio::time::timeout(Duration::from_secs(5), catalogs.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let (_, mut timeline) = session
            .subscriber()
            .subscribe_current_group(
                parse_namespace_path(&namespace_path),
                "video_timeline".into(),
                SubscribeOption::default(),
            )
            .await
            .unwrap();
        let timeline = tokio::time::timeout(Duration::from_secs(5), timeline.next_object())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(catalog.is_complete, Some(true));
        let names: Vec<&str> = catalog
            .tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect();
        assert_eq!(names, ["video", "video_timeline"]);
        let records: Vec<msf::MediaTimelineRecord> =
            serde_json::from_slice(&timeline.payload).unwrap();
        let groups: Vec<u64> = records.iter().map(|record| record.location().0).collect();
        assert_eq!(groups, [10, 11, 12]);
        session.close().await;
    }
}
