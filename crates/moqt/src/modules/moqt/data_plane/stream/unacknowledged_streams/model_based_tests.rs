use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::Duration,
};

use quint_replay::{Step, by_index, replay_all};
use serde::Deserialize;
use tokio::sync::OwnedMutexGuard;
use tracing::Span;

use super::*;
use crate::{
    Session,
    modules::{
        moqt::{
            data_plane::stream::stream_sender::StreamSender,
            domains::{
                connection::Lineage,
                session_context::SessionContext,
                session_events::{self, SessionEventReceiver},
            },
            version::Version,
        },
        test_support::in_memory_connection,
        transport::{
            transport_connection::BoxedSendStream, transport_send_stream::TransportSendError,
        },
    },
};

const STREAMS: usize = 2;
const TIMEOUT: u64 = 2;
const TIME_UNIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum Phase {
    Open,
    Closing,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum ModelStream {
    Writing,
    Fin,
    Acked,
    Stopped,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observed {
    #[serde(deserialize_with = "by_index")]
    streams: [ModelStream; STREAMS],
    #[serde(deserialize_with = "by_index")]
    locked: [bool; STREAMS],
    held: Vec<u64>,
    awaiting: Vec<u64>,
    phase: Phase,
    elapsed: u64,
    timed_out: bool,
}

#[derive(Debug)]
pub(super) struct FakeState {
    pub(super) state: ModelStream,
    waker: Option<Waker>,
}

#[derive(Debug)]
pub(super) struct FakeSendStream {
    state: Arc<Mutex<FakeState>>,
}

impl FakeSendStream {
    pub(super) fn new() -> (Self, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState {
            state: ModelStream::Writing,
            waker: None,
        }));
        (
            Self {
                state: state.clone(),
            },
            state,
        )
    }
}

#[async_trait::async_trait]
impl crate::modules::transport::transport_send_stream::TransportSendStream for FakeSendStream {
    async fn send(&mut self, _buffer: &bytes::BytesMut) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        let mut state = self.state.lock().unwrap();
        if state.state == ModelStream::Writing {
            state.state = ModelStream::Fin;
        }
        Ok(())
    }

    async fn reset(&mut self, _error_code: u64) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn set_priority(&mut self, _priority: i32) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn poll_stopped(&mut self, cx: &mut Context<'_>) -> Poll<Option<u64>> {
        let mut state = self.state.lock().unwrap();
        match state.state {
            ModelStream::Acked => Poll::Ready(None),
            ModelStream::Stopped => Poll::Ready(Some(1)),
            ModelStream::Writing | ModelStream::Fin => {
                state.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    fn is_stopped(&mut self) -> bool {
        matches!(
            self.state.lock().unwrap().state,
            ModelStream::Acked | ModelStream::Stopped
        )
    }
}

type Close = Pin<Box<dyn Future<Output = ()>>>;

struct Driver {
    session: Arc<Session>,
    _server: Session,
    _connection_events: SessionEventReceiver,
    unacknowledged: UnacknowledgedStreams,
    senders: Vec<StreamSender>,
    shared: Vec<SharedSendStream>,
    fake_states: Vec<Arc<Mutex<FakeState>>>,
    locks: Vec<Option<OwnedMutexGuard<BoxedSendStream>>>,
    close: Option<Close>,
    close_start: Option<tokio::time::Instant>,
    phase: Phase,
    timed_out: bool,
}

impl quint_replay::Driver for Driver {
    type State = Observed;

    async fn new(_index: usize, _steps: &[Step<Observed>]) -> Self {
        let (to_router, connection_events) = session_events::channel();
        let (connection, control_receiver, server) = in_memory_connection(
            Version::Draft14,
            |source| source,
            Lineage::first(true),
            to_router,
        )
        .await;
        let (event_sender, event_receiver) = session_events::channel();
        let session = Arc::new(Session::new(
            control_receiver,
            SessionContext::new(connection, event_sender, true),
            event_receiver,
            None,
            None,
            Span::current(),
        ));
        let unacknowledged = session
            .context()
            .connection()
            .unacknowledged_streams
            .clone();
        unacknowledged.steps.hold();
        let mut senders = Vec::new();
        let mut shared = Vec::new();
        let mut fake_states = Vec::new();
        for _ in 0..STREAMS {
            let (fake, state) = FakeSendStream::new();
            let sender = StreamSender::held_until_acknowledged(Box::new(fake), &unacknowledged);
            shared.push(sender.shared());
            senders.push(sender);
            fake_states.push(state);
        }
        Self {
            session,
            _server: server,
            _connection_events: connection_events,
            unacknowledged,
            senders,
            shared,
            fake_states,
            locks: (0..STREAMS).map(|_| None).collect(),
            close: None,
            close_start: None,
            phase: Phase::Open,
            timed_out: false,
        }
    }

    async fn step(&mut self, _before: &Observed, step: &Step<Observed>) {
        let after = &step.state;
        match step.action.as_str() {
            "finish" => {
                let stream: usize = step.pick("x");
                self.senders[stream].close().await.unwrap();
            }
            "ack" => {
                let stream: usize = step.pick("x");
                self.set_stream(stream, ModelStream::Acked);
            }
            "stop" => {
                let stream: usize = step.pick("x");
                self.set_stream(stream, ModelStream::Stopped);
            }
            "lockStream" => {
                let stream: usize = step.pick("x");
                assert!(self.locks[stream].is_none());
                let shared = self.shared[stream].clone();
                self.locks[stream] = Some(shared.stream.lock_owned().await);
            }
            "unlockStream" => {
                let stream: usize = step.pick("x");
                drop(self.locks[stream].take().expect("the stream mutex is held"));
            }
            "close" => {
                assert_eq!(self.phase, Phase::Open);
                let session = self.session.clone();
                self.close = Some(Box::pin(async move { session.close().await }));
                self.close_start = Some(tokio::time::Instant::now());
                self.phase = Phase::Closing;
                self.timed_out = false;
            }
            "resolve" => {
                assert_eq!(self.phase, Phase::Closing);
                assert!(
                    self.unacknowledged.steps.held_at_wait(),
                    "the close has seen the stream end before resolve"
                );
                self.unacknowledged.steps.release();
            }
            "tick" => {
                assert_eq!(self.phase, Phase::Closing);
                tokio::time::advance(TIME_UNIT).await;
            }
            other => panic!("unknown action {other}"),
        }
        if self.close.is_some() && self.poll_close() && step.action == "tick" {
            self.timed_out = true;
        }
        let past_wait = match after.phase {
            Phase::Closing => after.awaiting.first().is_some_and(|&stream| {
                matches!(
                    after.streams[stream as usize],
                    ModelStream::Acked | ModelStream::Stopped
                ) && !after.locked[stream as usize]
            }),
            Phase::Open | Phase::Closed => false,
        };
        assert_eq!(
            self.unacknowledged.steps.held_at_wait(),
            past_wait,
            "the close is past the awaited stream after step {}",
            step.action
        );
    }

    async fn check(&mut self, model: &Observed) {
        assert_eq!(self.observed(), *model);
        assert!(
            model.elapsed <= TIMEOUT,
            "the time unit matches the close timeout"
        );
    }
}

impl Driver {
    fn poll_close(&mut self) -> bool {
        let Some(future) = self.close.as_mut() else {
            return true;
        };
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(()) => {
                self.close = None;
                self.phase = Phase::Closed;
                true
            }
            Poll::Pending => false,
        }
    }

    fn set_stream(&self, stream: usize, state: ModelStream) {
        let mut fake = self.fake_states[stream].lock().unwrap();
        fake.state = state;
        if let Some(waker) = fake.waker.take() {
            waker.wake();
        }
    }

    fn stream_index(&self, stream: &SharedSendStream) -> u64 {
        self.shared
            .iter()
            .position(|shared| Arc::ptr_eq(&shared.stream, &stream.stream))
            .map(|index| index as u64)
            .expect("the stream belongs to the model")
    }

    fn observed(&self) -> Observed {
        let streams: [ModelStream; STREAMS] =
            std::array::from_fn(|stream| self.fake_states[stream].lock().unwrap().state);
        let locked: [bool; STREAMS] = std::array::from_fn(|stream| self.locks[stream].is_some());
        let held = self
            .unacknowledged
            .streams
            .lock()
            .unwrap()
            .iter()
            .map(|stream| self.stream_index(stream))
            .collect();
        let awaiting = self
            .unacknowledged
            .steps
            .awaiting()
            .iter()
            .map(|stream| self.stream_index(stream))
            .collect();
        let elapsed = self.close_start.map_or(0, |start| {
            ((tokio::time::Instant::now() - start).as_nanos() / TIME_UNIT.as_nanos()) as u64
        });
        Observed {
            streams,
            locked,
            held,
            awaiting,
            phase: self.phase,
            elapsed,
            timed_out: self.timed_out,
        }
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
