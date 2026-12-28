use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::future::BoxFuture;
use moqt::object::{MalformedTrackError, StreamReceiveError, SubgroupPart};
use quint_replay::{Trace, replay_every_trace};
use tokio::{
    sync::oneshot::error::TryRecvError,
    task::{self, AbortHandle},
};

use self::model::{Cleanup, Entry, Phase, State, Step, UNKNOWN, UNSENT};
use super::*;
use crate::modules::{
    control_plane::{
        relay_context::RelayContext,
        sequences::{register_published_subscription, upstream_publish_done::UpstreamPublishDone},
        session_workers::session_cleanup::cleanup_session,
    },
    data_plane::cache::unfinished_bytes::UnfinishedBytes,
    directory::track::{Producer, ProducerState, SubscriptionInitiator},
    domain::{
        delivery_stats::UNKNOWN_STREAM_COUNT, request_key::UpstreamRequestKey,
        session_peer::SessionPeer,
    },
    session::data_receiver::{
        receiver::{DataReceiver, UpstreamData},
        stream_receiver::StreamReceiver,
    },
    test_support::{
        directory_fixtures::{PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, active_upstream, track_key},
        drain_steps::DrainStep,
        mock_session::{ReceiverCreation, session_repository_with_upstream_session},
        relay_harness::fixtures::{data_object::make_header, subscription::upstream_subscription},
    },
};

mod model;

const SUBSCRIBER_SESSION: SessionId = SessionId::new(2);
const REPLACEMENT_REQUEST_ID: u64 = UPSTREAM_REQUEST_ID + 2;

#[derive(Default)]
struct Received {
    created: AtomicBool,
    streams: AtomicU64,
    ended: AtomicBool,
}

struct ScriptedReceiver {
    stream_receiver: mpsc::UnboundedReceiver<ScriptedStream>,
    received: Arc<Received>,
}

impl DataReceiver for ScriptedReceiver {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<UpstreamData>, MalformedTrackError>> {
        Box::pin(async move {
            let Some(stream) = self.stream_receiver.recv().await else {
                self.received.ended.store(true, Ordering::SeqCst);
                return Ok(None);
            };
            self.received.streams.fetch_add(1, Ordering::SeqCst);
            Ok(Some(UpstreamData::Subgroup(Box::new(stream))))
        })
    }

    fn compares_duplicate_status(&self) -> bool {
        true
    }
}

struct ScriptedStream {
    header: Option<SubgroupPart>,
    end_receiver: Option<oneshot::Receiver<()>>,
}

impl StreamReceiver for ScriptedStream {
    fn receive_object(
        &mut self,
    ) -> BoxFuture<'_, Result<Option<SubgroupPart>, StreamReceiveError>> {
        Box::pin(async move {
            if let Some(header) = self.header.take() {
                return Ok(Some(header));
            }
            if let Some(end_receiver) = self.end_receiver.take() {
                let _ = end_receiver.await;
            }
            Ok(None)
        })
    }
}

/// The test passes what the directory sends on to the task, as when the
/// task's `select!` picks another branch first.
struct Valve {
    directory_end_receiver: oneshot::Receiver<UpstreamEnd>,
    directory_stop_receiver: watch::Receiver<bool>,
    task_end_sender: Option<oneshot::Sender<UpstreamEnd>>,
    task_stop_sender: Option<watch::Sender<bool>>,
}

struct Driver {
    ctx: RelayContext,
    cache: Arc<TrackCache>,
    mailbox_receiver: mpsc::UnboundedReceiver<SessionEvent>,
    valve: Valve,
    task: AbortHandle,
    creation_sender: Option<oneshot::Sender<ReceiverCreation>>,
    receiver: Option<ScriptedReceiver>,
    stream_sender: Option<mpsc::UnboundedSender<ScriptedStream>>,
    received: Arc<Received>,
    /// One per accepted stream, taken when the stream ends.
    stream_end_senders: Vec<Option<oneshot::Sender<()>>>,
    /// The end `drain_upstream_subscription` returned.
    direct: Option<UpstreamEnd>,
    /// The `UpstreamSubscriptionDrained` in the publisher's mailbox.
    queued: Option<(u64, PublishDoneReason)>,
    cleaned: Option<Cleanup>,
    disconnected: bool,
    exit: Option<Phase>,
    count: i64,
    observed: bool,
}

/// Runs every task up to its next stop: the paused clock advances only once
/// nothing else can run.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

impl Driver {
    async fn new() -> Self {
        let (repository, recorded) =
            session_repository_with_upstream_session(PUBLISHER_SESSION).await;
        let subscriber = repository
            .lock()
            .await
            .subscriber(PUBLISHER_SESSION)
            .unwrap();
        let ctx = RelayContext::for_test(repository);
        let cache = ctx.cache_store.get_or_create(&track_key());
        cache.steps.hold();
        let (mailbox_sender, mailbox_receiver) = mpsc::unbounded_channel();
        let (stream_sender, stream_receiver) = mpsc::unbounded_channel();
        let received = Arc::new(Received::default());
        let (directory_end_sender, directory_end_receiver) = oneshot::channel();
        let (task_end_sender, task_end_receiver) = oneshot::channel();
        let (directory_stop_sender, directory_stop_receiver) = watch::channel(false);
        let (task_stop_sender, task_stop_receiver) = watch::channel(false);
        let creation_sender = recorded.script_receiver_creation();
        let start = IngestStart {
            track_key: track_key(),
            subscriber_session_id: SUBSCRIBER_SESSION,
            publisher_session_id: PUBLISHER_SESSION,
            publisher_peer: SessionPeer::Client,
            subscriber,
            subscription: upstream_subscription(UPSTREAM_REQUEST_ID),
            cache: cache.clone(),
            publisher_mailbox_sender: mailbox_sender.clone(),
            stamp: CacheStamp::default(),
            publisher_session_span: Span::none(),
            unfinished: Arc::new(UnfinishedBytes::new(PUBLISHER_SESSION, SessionPeer::Client)),
        };
        let join_handle = tokio::spawn(IngestTask::ingest(
            start,
            task_stop_receiver,
            task_end_receiver,
        ));
        let task = join_handle.abort_handle();
        let ingest = IngestTask {
            cache: cache.clone(),
            publisher_mailbox_sender: mailbox_sender,
            end_sender: Some(directory_end_sender),
            _stop_sender: directory_stop_sender,
            _join_handle: join_handle,
        };
        let producer = Producer::new(active_upstream(SubscriptionInitiator::Publisher), ingest);
        ctx.directory
            .register_upstream_subscription(track_key(), PUBLISHER_SESSION, producer);
        settle().await;
        Self {
            ctx,
            cache,
            mailbox_receiver,
            valve: Valve {
                directory_end_receiver,
                directory_stop_receiver,
                task_end_sender: Some(task_end_sender),
                task_stop_sender: Some(task_stop_sender),
            },
            task,
            creation_sender: Some(creation_sender),
            receiver: Some(ScriptedReceiver {
                stream_receiver,
                received: received.clone(),
            }),
            stream_sender: Some(stream_sender),
            received,
            stream_end_senders: Vec::new(),
            direct: None,
            queued: None,
            cleaned: None,
            disconnected: false,
            exit: None,
            count: UNSENT,
            observed: false,
        }
    }

    async fn step(&mut self, step: &Step) {
        match step.action.as_str() {
            "publishDone" => self.publish_done(step.stream_count()),
            "start" => {
                let receiver = self.receiver.take().unwrap();
                self.create(Box::new(move || {
                    receiver.received.created.store(true, Ordering::SeqCst);
                    Ok(Box::new(receiver))
                }));
            }
            "failStart" => {
                let buffered = self.buffered_end();
                // In the poll that fails the creation: the end arrives after
                // the task's `select!` took the failure and before it checks
                // for an end.
                self.create(Box::new(move || {
                    if let Some((end, task_end_sender)) = buffered {
                        task_end_sender
                            .send(end)
                            .expect("the task reads the end until it fails");
                    }
                    Err(anyhow::anyhow!("the publisher refused the data receiver"))
                }));
            }
            "takeEarlyEnd" | "observe" => {
                let (end, task_end_sender) = self.buffered_end().expect("an end is buffered");
                task_end_sender
                    .send(end)
                    .expect("the task reads the end until it ends");
                // An end counting no stream ends the startup, so `takeEarlyEnd`
                // leaves it unobserved.
                self.observed = step.action == "observe" || self.count != 0;
            }
            "accept" => self.accept(),
            "joinReader" => {
                let end_sender = self
                    .stream_end_senders
                    .iter_mut()
                    .find_map(Option::take)
                    .expect("an accepted stream is unread");
                let _ = end_sender.send(());
                settle().await;
                let [reader] = self.held(|step| matches!(step, DrainStep::JoinReader))[..] else {
                    panic!("the reader of the ended stream does not end");
                };
                self.cache.steps.release(reader);
            }
            "receiverEnded" => {
                self.stream_sender.take();
            }
            "expire" => {
                tokio::time::advance(PUBLISH_DONE_GRACE_PERIOD).await;
                settle().await;
                if self.finishing().is_some() {
                    self.release_finish_read();
                }
            }
            "finishRead" => {
                if let Some((end, task_end_sender)) = self.buffered_end() {
                    task_end_sender
                        .send(end)
                        .expect("the task checks for an end");
                }
                self.release_finish_read();
            }
            "replace" => {
                let producer = Producer::new(
                    ProducerState {
                        subscription: upstream_subscription(REPLACEMENT_REQUEST_ID),
                        ..active_upstream(SubscriptionInitiator::Publisher)
                    },
                    IngestTask::idle(),
                );
                register_published_subscription(
                    &self.ctx.directory,
                    &self.ctx.forwarder,
                    track_key(),
                    PUBLISHER_SESSION,
                    producer,
                )
                .await;
            }
            "disconnect" => {
                cleanup_session(PUBLISHER_SESSION, &self.ctx).await;
                self.disconnected = true;
            }
            "stop" => self.stop(),
            "cleanup" => self.cleanup().await,
            other => panic!("no replay of {other}"),
        }
        settle().await;
        self.collect(&step.action);
    }

    fn buffered_end(&mut self) -> Option<(UpstreamEnd, oneshot::Sender<UpstreamEnd>)> {
        let end = self.valve.directory_end_receiver.try_recv().ok()?;
        Some((end, self.valve.task_end_sender.take().unwrap()))
    }

    fn publish_done(&mut self, count: i64) {
        // The directory's send fails once the task closed its receiver.
        if self
            .valve
            .task_end_sender
            .as_ref()
            .is_some_and(oneshot::Sender::is_closed)
        {
            self.valve.directory_end_receiver.close();
        }
        let end = UpstreamEnd {
            reason: PublishDoneReason::publisher_session_closed(),
            stream_count: if count == UNKNOWN {
                UNKNOWN_STREAM_COUNT
            } else {
                u64::try_from(count).unwrap()
            },
        };
        if let Err(end) = self.ctx.directory.drain_upstream_subscription(
            UpstreamRequestKey::new(PUBLISHER_SESSION, UPSTREAM_REQUEST_ID),
            end,
        ) {
            self.direct = Some(end);
        }
        self.count = count;
    }

    fn create(&mut self, creation: ReceiverCreation) {
        let sent = self.creation_sender.take().unwrap().send(creation);
        assert!(sent.is_ok(), "the task creates its data receiver");
    }

    fn accept(&mut self) {
        let (end_sender, end_receiver) = oneshot::channel();
        let stream = ScriptedStream {
            header: Some(make_header(self.stream_end_senders.len() as u64)),
            end_receiver: Some(end_receiver),
        };
        self.stream_end_senders.push(Some(end_sender));
        let sent = self.stream_sender.as_ref().unwrap().send(stream);
        assert!(sent.is_ok(), "the data receiver is open");
    }

    fn held(&self, at: fn(&DrainStep) -> bool) -> Vec<task::Id> {
        let held = self.cache.steps.held().into_iter();
        held.filter(|(_, step)| at(step))
            .map(|(task, _)| task)
            .collect()
    }

    fn finishing(&self) -> Option<task::Id> {
        let finishing = self.held(|step| matches!(step, DrainStep::FinishRead));
        assert!(finishing.len() <= 1, "one task reads the track");
        finishing.first().copied()
    }

    fn release_finish_read(&self) {
        let task = self.finishing().expect("read_track waits to finish");
        self.cache.steps.release(task);
    }

    fn stop(&mut self) {
        assert!(
            self.valve.directory_stop_receiver.has_changed().is_err(),
            "the directory dropped the IngestTask"
        );
        self.valve.task_stop_sender.take();
        if matches!(
            self.valve.directory_end_receiver.try_recv(),
            Err(TryRecvError::Closed)
        ) {
            self.valve.task_end_sender.take();
        }
    }

    async fn cleanup(&mut self) {
        let (request_id, reason) = match self.direct.take() {
            Some(end) => (UPSTREAM_REQUEST_ID, end.reason),
            None => self.queued.take().expect("an end to clean up"),
        };
        if self.disconnected {
            self.cleaned = Some(Cleanup::Discarded);
            return;
        }
        UpstreamPublishDone
            .finish(
                &self.ctx,
                UpstreamRequestKey::new(PUBLISHER_SESSION, request_id),
                reason,
            )
            .await;
        self.cleaned = Some(Cleanup::Handled);
    }

    fn collect(&mut self, action: &str) {
        while let Ok(event) = self.mailbox_receiver.try_recv() {
            let SessionEvent::UpstreamSubscriptionDrained { request_id, reason } = event else {
                panic!("the ingest sent an event other than UpstreamSubscriptionDrained");
            };
            assert!(
                self.queued.is_none() && self.cleaned.is_none(),
                "the ingest drained twice"
            );
            self.queued = Some((request_id, reason));
        }
        if self.exit.is_none() && self.task.is_finished() {
            self.exit = Some(match action {
                "failStart" => Phase::Failed,
                "takeEarlyEnd" => Phase::StartupEnd,
                "finishRead" => Phase::ReadEnd,
                "expire" => Phase::Timeout,
                "stop" => Phase::Stopped,
                other => panic!("the ingest ended in {other}"),
            });
        }
    }

    fn observe(&self) -> State {
        let entry = match self.ctx.directory.upstream_tracks.get(&track_key()) {
            Some(track) => match track.producers.get(&PUBLISHER_SESSION) {
                Some(producer)
                    if producer.state.subscription.request_id() == UPSTREAM_REQUEST_ID =>
                {
                    Entry::Original
                }
                Some(_) => Entry::Replacement,
                None => Entry::Absent,
            },
            None => Entry::Absent,
        };
        let phase = match self.exit {
            Some(exit) => exit,
            None if self.received.created.load(Ordering::SeqCst) => Phase::Reading,
            None => Phase::Starting,
        };
        let cleanup = match (self.cleaned, &self.direct, &self.queued) {
            (Some(cleaned), ..) => cleaned,
            (None, Some(_), _) => Cleanup::Direct,
            (None, None, Some(_)) => Cleanup::Queued,
            (None, None, None) => Cleanup::Waiting,
        };
        State {
            entry,
            phase,
            cleanup,
            count: self.count,
            observed: self.observed,
            eof: self.received.ended.load(Ordering::SeqCst),
            accepted: self.received.streams.load(Ordering::SeqCst),
            joined: self
                .stream_end_senders
                .iter()
                .filter(|end_sender| end_sender.is_none())
                .count() as u64,
            finishing: self.finishing().is_some(),
        }
    }
}

async fn replay(trace: &Trace, replayed: &mut BTreeMap<String, usize>) {
    let steps: Vec<Step> = trace.states.iter().map(Step::new).collect();
    let mut driver = Driver::new().await;
    assert_eq!(driver.observe(), steps[0].state);
    for (index, step) in steps.iter().enumerate().skip(1) {
        eprintln!("{} step {index}: {}", trace.path.display(), step.action);
        driver.step(step).await;
        assert_eq!(driver.observe(), step.state);
        *replayed.entry(step.action.clone()).or_default() += 1;
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_every_trace(replay);
}
