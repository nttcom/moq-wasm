use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    task::{Context, Poll, Waker},
};

use bytes::BytesMut;
use serde_json::Value;

use super::*;
use crate::modules::{
    test_support::quint_replay::{Trace, action, boolean, int, nondet, traces, uint, var},
    transport::{
        qmux::{
            frame::Frame,
            session_state::SessionState,
            stream_id::Role,
            tasks::{
                qmux_receive_task::test_support::ReceiverHarness,
                qmux_send_task::test_support::SenderHarness,
            },
            transport_parameters::TransportParameters,
        },
        transport_connection::TransportClose,
        transport_send_stream::TransportSendStream,
    },
};

const STREAM_ID: u64 = 2;
const STREAM_INITIAL: u64 = 1;
const CONN_INITIAL: u64 = 1;
const QUEUE_LIMIT: i64 = 2;
/// The model's byte unit; `QUEUE_LIMIT` units make `STREAM_SEND_QUEUE_LIMIT`.
const SCALE: u64 = 32 * 1024;

type SendFuture =
    Pin<Box<dyn Future<Output = (QmuxSendStream, BytesMut, Result<(), TransportSendError>)>>>;

struct ModelState {
    action: String,
    n: Option<u64>,
    code: Option<u64>,
    maximum: Option<u64>,
    k: Option<u64>,
    handle_alive: bool,
    ended: bool,
    reserve_queued: i64,
    quota_stopped: i64,
    quota_lost: bool,
    channel_open: bool,
    pending_remaining: i64,
    stream_present: bool,
    offset: i64,
    queue: i64,
    max_stream_data: i64,
    peer_limit: i64,
    fin_pending: bool,
    sent_total: i64,
    peer_max_data: i64,
    session_peer_max_data: i64,
    last_send_result: String,
    last_poll_stopped: i64,
    reset_final_size: i64,
    finishing: bool,
    fin_sent: bool,
}

impl ModelState {
    fn parse(state: &Value) -> Self {
        let s = var(state, "s");
        Self {
            action: action(state).to_owned(),
            n: nondet(state, "n").map(uint),
            code: nondet(state, "code").map(uint),
            maximum: nondet(state, "maximum").map(uint),
            k: nondet(state, "k").map(uint),
            handle_alive: boolean(&s["handleAlive"]),
            ended: boolean(&s["ended"]),
            reserve_queued: int(&s["reserveQueued"]),
            quota_stopped: int(&s["quotaStopped"]),
            quota_lost: boolean(&s["quotaLost"]),
            channel_open: boolean(&s["channelOpen"]),
            pending_remaining: int(&s["pendingRemaining"]),
            stream_present: boolean(&s["streamPresent"]),
            offset: int(&s["offset"]),
            queue: int(&s["queue"]),
            max_stream_data: int(&s["maxStreamData"]),
            peer_limit: int(&s["peerLimit"]),
            fin_pending: boolean(&s["finPending"]),
            sent_total: int(&s["sentTotal"]),
            peer_max_data: int(&s["peerMaxData"]),
            session_peer_max_data: int(&s["sessionPeerMaxData"]),
            last_send_result: s["lastSendResult"].as_str().unwrap().to_owned(),
            last_poll_stopped: int(&s["lastPollStopped"]),
            reset_final_size: int(&s["resetFinalSize"]),
            finishing: boolean(&s["finishing"]),
            fin_sent: boolean(&s["finSent"]),
        }
    }
}

struct Driver {
    session: Arc<SessionState>,
    receiver: ReceiverHarness,
    sender: SenderHarness,
    quota: Arc<SendQuota>,
    stream: Option<QmuxSendStream>,
    pending_send: Option<SendFuture>,
    handle_alive: bool,
    last_send_result: String,
    last_poll_stopped: i64,
    fin_sent: bool,
}

impl Driver {
    fn new() -> Self {
        let (commands_sender, commands) = tokio::sync::mpsc::unbounded_channel();
        let session = Arc::new(SessionState::new(
            Role::Client,
            TransportParameters::default(),
            commands_sender,
        ));
        let mut receiver = ReceiverHarness::new(session.clone());
        let mut sender = SenderHarness::new(session.clone(), commands);
        receiver.deliver_frame(Frame::TransportParameters(TransportParameters {
            initial_max_data: CONN_INITIAL * SCALE,
            initial_max_stream_data_uni: STREAM_INITIAL * SCALE,
            ..TransportParameters::default()
        }));
        assert!(!session.is_closed(), "setup parameters are accepted");
        sender.handle_queued();
        let quota = session.register_send_stream(STREAM_ID);
        sender.handle_queued();
        sender.refresh();
        let stream = QmuxSendStream::new(STREAM_ID, session.clone(), quota.clone());
        Self {
            session,
            receiver,
            sender,
            quota,
            stream: Some(stream),
            pending_send: None,
            handle_alive: true,
            last_send_result: "none".to_owned(),
            last_poll_stopped: -2,
            fin_sent: false,
        }
    }

    fn prepare_send(&mut self, n: usize) {
        let mut stream = self
            .stream
            .take()
            .expect("sendCall while the handle is alive");
        let buffer = BytesMut::from(&vec![0u8; n][..]);
        let future: SendFuture = Box::pin(async move {
            let result = stream.send(&buffer).await;
            (stream, buffer, result)
        });
        self.pending_send = Some(future);
    }

    fn poll_pending_send(&mut self) -> Poll<Result<(), TransportSendError>> {
        let waker = Waker::noop().clone();
        let mut cx = Context::from_waker(&waker);
        let polled = {
            let future = self
                .pending_send
                .as_mut()
                .expect("a pending send continuation");
            future.as_mut().poll(&mut cx)
        };
        match polled {
            Poll::Pending => Poll::Pending,
            Poll::Ready((stream, _buffer, result)) => {
                self.pending_send = None;
                self.stream = Some(stream);
                Poll::Ready(result)
            }
        }
    }

    fn send_result_name(result: Result<(), TransportSendError>) -> String {
        match result {
            Ok(()) => "ok",
            Err(TransportSendError::ClosedStream) => "closed",
            Err(TransportSendError::Stopped { .. }) => "stopped",
            Err(TransportSendError::ConnectionLost { .. }) => "lost",
            Err(other) => panic!("unexpected send error {other}"),
        }
        .to_owned()
    }

    fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "sendCall" => {
                let n = usize::try_from(after.n.expect("sendCall picks n")).unwrap();
                self.prepare_send(n * usize::try_from(SCALE).unwrap());
                self.last_send_result = match self.poll_pending_send() {
                    Poll::Pending => "pending".to_owned(),
                    Poll::Ready(result) => Self::send_result_name(result),
                };
            }
            "wakeSend" => {
                let result = match self.poll_pending_send() {
                    Poll::Pending => "pending".to_owned(),
                    Poll::Ready(result) => Self::send_result_name(result),
                };
                self.last_send_result = result;
            }
            "close" => {
                let stream = self
                    .stream
                    .as_mut()
                    .expect("close while the handle is alive");
                let result = stream.close();
                self.last_send_result = Self::send_result_name(result);
            }
            "reset" => {
                let error_code = after.code.expect("reset picks a code");
                let stream = self
                    .stream
                    .as_mut()
                    .expect("reset while the handle is alive");
                let result = futures::executor::block_on(stream.reset(error_code));
                self.last_send_result = Self::send_result_name(result);
            }
            "senderDrop" => {
                drop(self.stream.take().expect("drop while the handle is alive"));
                self.handle_alive = false;
            }
            "pollStopped" => {
                let stream = self
                    .stream
                    .as_mut()
                    .expect("pollStopped while the handle is alive");
                let waker = Waker::noop().clone();
                let mut cx = Context::from_waker(&waker);
                self.last_poll_stopped = match stream.poll_stopped(&mut cx) {
                    Poll::Pending => -2,
                    Poll::Ready(None) => -1,
                    Poll::Ready(Some(code)) => i64::try_from(code).unwrap(),
                };
            }
            "receiveStop" => {
                let error_code = after.code.expect("receiveStop picks a code");
                self.receiver.deliver_frame(Frame::StopSending {
                    stream_id: STREAM_ID,
                    error_code,
                });
            }
            "grantStreamCredit" => {
                let maximum = after.maximum.expect("grantStreamCredit picks a maximum") * SCALE;
                self.receiver.deliver_frame(Frame::MaxStreamData {
                    stream_id: STREAM_ID,
                    maximum,
                });
            }
            "grantConnCredit" => {
                let maximum = after.maximum.expect("grantConnCredit picks a maximum") * SCALE;
                self.receiver.deliver_frame(Frame::MaxData { maximum });
            }
            "wake" => self.sender.refresh(),
            "transmit" => {
                let k = usize::try_from(after.k.expect("transmit picks k")).unwrap();
                self.sender
                    .transmit(STREAM_ID, k * usize::try_from(SCALE).unwrap());
            }
            "transmitFin" => {
                let frames = self.sender.transmit_fin(STREAM_ID);
                assert!(
                    frames
                        .iter()
                        .any(|frame| matches!(frame, Frame::Stream { fin: true, .. }))
                );
            }
            "written" => {
                self.sender.written();
                self.fin_sent = true;
            }
            "connectionLost" => {
                self.session.set_closed(TransportClose {
                    code: None,
                    reason: "connection lost".to_owned(),
                });
                let snapshot = self.sender.stop(STREAM_ID);
                assert_eq!(snapshot.sent_total, self.sender.sent_total());
            }
            "stutter" => {}
            other => panic!("unknown action {other}"),
        }
        if self.sender.is_alive() {
            self.sender.handle_queued();
        }
    }

    fn check(&self, model: &ModelState) {
        assert_eq!(model.handle_alive, self.handle_alive, "handleAlive");
        let handle_present = self.stream.is_some() || self.pending_send.is_some();
        assert_eq!(model.handle_alive, handle_present, "send stream handle");
        assert_eq!(model.channel_open, self.sender.is_alive(), "channelOpen");
        if model.handle_alive {
            if let Some(stream) = &self.stream {
                assert_eq!(model.ended, stream.ended, "ended");
            } else {
                assert!(!model.ended, "a pending send is not ended");
            }
        } else {
            assert!(model.ended, "a dropped handle is ended");
        }
        assert_eq!(
            model.pending_remaining > 0,
            self.pending_send.is_some(),
            "pending send"
        );

        let quota_state = self.quota.state.lock().expect("send quota lock");
        let reserve_queued = quota_state.queued as u64;
        let quota_stopped = quota_state
            .stopped
            .map_or(-1, |code| i64::try_from(code).unwrap());
        let quota_lost = quota_state.connection_lost;
        drop(quota_state);
        assert_eq!(
            u64::try_from(model.reserve_queued).unwrap() * SCALE,
            reserve_queued,
            "reserveQueued"
        );
        assert_eq!(model.quota_stopped, quota_stopped, "quotaStopped");
        assert_eq!(model.quota_lost, quota_lost, "quotaLost");
        assert_eq!(
            self.quota.peer_limit(),
            u64::try_from(model.peer_limit).unwrap() * SCALE,
            "peerLimit"
        );

        let view = self.sender.stream_view(STREAM_ID);
        assert_eq!(model.stream_present, view.is_some(), "streamPresent");
        if let Some(view) = &view {
            assert_eq!(
                view.offset,
                u64::try_from(model.offset).unwrap() * SCALE,
                "offset"
            );
            assert_eq!(
                view.queue_bytes as u64,
                u64::try_from(model.queue).unwrap() * SCALE,
                "queue"
            );
            assert_eq!(
                view.max_stream_data,
                u64::try_from(model.max_stream_data).unwrap() * SCALE,
                "maxStreamData"
            );
            assert_eq!(model.fin_pending, view.fin_pending, "finPending");
        } else {
            assert_eq!(model.queue, 0, "an absent stream holds no queue");
            assert!(!model.fin_pending, "an absent stream has no pending FIN");
            if let Some(max_stream_data) = self.sender.stopped_stream_max_stream_data() {
                assert_eq!(
                    max_stream_data,
                    u64::try_from(model.max_stream_data).unwrap() * SCALE,
                    "maxStreamData at stop"
                );
            }
        }
        let sent_total = self.sender.sent_total();
        assert_eq!(
            sent_total,
            u64::try_from(model.offset).unwrap() * SCALE,
            "offset and sentTotal"
        );
        assert_eq!(
            sent_total,
            u64::try_from(model.sent_total).unwrap() * SCALE,
            "sentTotal"
        );
        assert_eq!(
            self.sender.peer_max_data(),
            u64::try_from(model.peer_max_data).unwrap() * SCALE,
            "peerMaxData"
        );
        assert_eq!(
            self.session.peer_max_data.load(Ordering::Acquire),
            u64::try_from(model.session_peer_max_data).unwrap() * SCALE,
            "sessionPeerMaxData"
        );
        assert_eq!(
            model.last_send_result, self.last_send_result,
            "lastSendResult"
        );
        assert_eq!(
            model.last_poll_stopped, self.last_poll_stopped,
            "lastPollStopped"
        );
        let reset_final_size = match self.sender.reset_final_size() {
            None => {
                assert_eq!(model.reset_final_size, -1, "no RESET_STREAM final size");
                -1
            }
            Some(size) => {
                assert_eq!(size % SCALE, 0, "RESET_STREAM final size in model units");
                i64::try_from(size / SCALE).unwrap()
            }
        };
        assert_eq!(model.reset_final_size, reset_final_size, "resetFinalSize");
        assert_eq!(model.finishing, self.sender.is_finishing(), "finishing");
        assert_eq!(model.fin_sent, self.fin_sent, "finSent");
        assert!(model.reserve_queued >= 0 && model.reserve_queued <= QUEUE_LIMIT);
    }
}

fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(ModelState::parse).collect();
    let mut driver = Driver::new();
    driver.check(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        eprintln!(
            "{} step {}: {}",
            trace.path.display(),
            index + 1,
            pair[1].action
        );
        driver.step(&pair[1]);
        driver.check(&pair[1]);
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace);
    }
}
