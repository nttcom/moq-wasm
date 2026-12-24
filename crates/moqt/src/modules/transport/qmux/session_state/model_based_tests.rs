use std::{collections::BTreeSet, sync::Arc};

use bytes::Bytes;
use serde_json::Value;
use tokio::sync::mpsc;

use super::SessionState;
use crate::modules::{
    test_support::quint_replay::{Trace, action, boolean, int, nondet, set, traces, uint, var},
    transport::{
        qmux::{
            frame::{ConnectionClose, Frame},
            qmux_receive_stream::ReceiveShared,
            qmux_send_stream::SendQuota,
            stream_id::{Role, StreamKind},
            tasks::{
                qmux_receive_task::test_support::ReceiverHarness,
                qmux_send_task::test_support::SenderHarness,
            },
            transport_parameters::TransportParameters,
        },
        transport_connection::{BoxedReceiveStream, TransportClose},
    },
};

const LOCAL_MAX_UNI: u64 = 2;
const MAX_PEER_INDEX: u64 = 2;
const SEND_PROBE_STREAM: u64 = 0;
const RECV_PROBE_STREAM: u64 = 6;

fn peer_stream_id(index: u64) -> u64 {
    Role::Client.peer_stream_id(StreamKind::Unidirectional, index)
}

fn kind_of(name: &str) -> StreamKind {
    match name {
        "bidi" => StreamKind::Bidirectional,
        "uni" => StreamKind::Unidirectional,
        other => panic!("unknown stream kind {other}"),
    }
}

fn set_of_ints(value: &Value) -> BTreeSet<i64> {
    set(value).iter().map(int).collect()
}

fn list_of_ints(value: &Value) -> Vec<i64> {
    value.as_array().unwrap().iter().map(int).collect()
}

struct ModelState {
    action: String,
    max_bidi: Option<u64>,
    max_uni: Option<u64>,
    kind: Option<String>,
    maximum: Option<u64>,
    index: Option<u64>,
    code: Option<u64>,
    closed_source: String,
    close_code: i64,
    close_detail: String,
    peer_params: bool,
    next_bidi: i64,
    next_uni: i64,
    peer_max_bidi: i64,
    peer_max_uni: i64,
    peer_opened: i64,
    live: BTreeSet<i64>,
    ended: BTreeSet<i64>,
    dropped: BTreeSet<i64>,
    released: BTreeSet<i64>,
    granted: i64,
    send_quota_exists: bool,
    send_quota_checked: bool,
    send_quota_lost: bool,
    recv_stream_exists: bool,
    recv_stream_checked: bool,
    recv_stream_lost: bool,
    alloc_ids: Vec<i64>,
    last_alloc_result: String,
    last_alloc_id: i64,
    max_streams_sent: Vec<i64>,
    ended_data_seen: bool,
}

impl ModelState {
    fn parse(state: &Value) -> Self {
        let s = var(state, "s");
        Self {
            action: action(state).to_owned(),
            max_bidi: nondet(state, "maxBidi").map(uint),
            max_uni: nondet(state, "maxUni").map(uint),
            kind: nondet(state, "kind").map(|value| value.as_str().unwrap().to_owned()),
            maximum: nondet(state, "maximum").map(uint),
            index: nondet(state, "index").map(uint),
            code: nondet(state, "code").map(uint),
            closed_source: s["closedSource"].as_str().unwrap().to_owned(),
            close_code: int(&s["closeCode"]),
            close_detail: s["closeDetail"].as_str().unwrap().to_owned(),
            peer_params: boolean(&s["peerParams"]),
            next_bidi: int(&s["nextBidi"]),
            next_uni: int(&s["nextUni"]),
            peer_max_bidi: int(&s["peerMaxBidi"]),
            peer_max_uni: int(&s["peerMaxUni"]),
            peer_opened: int(&s["peerOpened"]),
            live: set_of_ints(&s["live"]),
            ended: set_of_ints(&s["ended"]),
            dropped: set_of_ints(&s["dropped"]),
            released: set_of_ints(&s["released"]),
            granted: int(&s["granted"]),
            send_quota_exists: boolean(&s["sendQuotaExists"]),
            send_quota_checked: boolean(&s["sendQuotaChecked"]),
            send_quota_lost: boolean(&s["sendQuotaLost"]),
            recv_stream_exists: boolean(&s["recvStreamExists"]),
            recv_stream_checked: boolean(&s["recvStreamChecked"]),
            recv_stream_lost: boolean(&s["recvStreamLost"]),
            alloc_ids: list_of_ints(&s["allocIds"]),
            last_alloc_result: s["lastAllocResult"].as_str().unwrap().to_owned(),
            last_alloc_id: int(&s["lastAllocId"]),
            max_streams_sent: list_of_ints(&s["maxStreamsSent"]),
            ended_data_seen: boolean(&s["endedDataSeen"]),
        }
    }
}

struct Driver {
    session: Arc<SessionState>,
    receiver: ReceiverHarness,
    sender: SenderHarness,
    handles: [Option<BoxedReceiveStream>; 3],
    handled: usize,
    send_quota: Option<Arc<SendQuota>>,
    recv_stream: Option<Arc<ReceiveShared>>,
    last_alloc_result: String,
    last_alloc_id: i64,
    alloc_ids: Vec<i64>,
    max_streams_sent: Vec<i64>,
    ended_data_seen: bool,
}

impl Driver {
    fn new() -> Self {
        let (commands_sender, commands) = mpsc::unbounded_channel();
        let local = TransportParameters {
            initial_max_streams_uni: LOCAL_MAX_UNI,
            ..TransportParameters::default()
        };
        let session = Arc::new(SessionState::new(Role::Client, local, commands_sender));
        let receiver = ReceiverHarness::new(session.clone());
        let sender = SenderHarness::new(session.clone(), commands);
        Self {
            session,
            receiver,
            sender,
            handles: [None, None, None],
            handled: 0,
            send_quota: None,
            recv_stream: None,
            last_alloc_result: "unset".to_owned(),
            last_alloc_id: -1,
            alloc_ids: Vec::new(),
            max_streams_sent: Vec::new(),
            ended_data_seen: false,
        }
    }

    fn drain_handles(&mut self) {
        while let Some(handle) = self.receiver.take_unidirectional() {
            assert!(
                self.handled < self.handles.len(),
                "unexpected peer stream handle"
            );
            self.handles[self.handled] = Some(handle);
            self.handled += 1;
        }
    }

    fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "receiveParameters" => {
                let max_bidi = after.max_bidi.expect("receiveParameters picks maxBidi");
                let max_uni = after.max_uni.expect("receiveParameters picks maxUni");
                self.receiver
                    .deliver_frame(Frame::TransportParameters(TransportParameters {
                        initial_max_streams_bidi: max_bidi,
                        initial_max_streams_uni: max_uni,
                        ..TransportParameters::default()
                    }));
            }
            "receiveMaxStreams" => {
                let kind = after.kind.as_deref().expect("receiveMaxStreams picks kind");
                let maximum = after.maximum.expect("receiveMaxStreams picks maximum");
                self.receiver.deliver_frame(Frame::MaxStreams {
                    bidirectional: kind == "bidi",
                    maximum,
                });
            }
            "tryAllocate" => {
                let kind = after.kind.as_deref().expect("tryAllocate picks kind");
                let (result, id) = match self.session.try_allocate_stream_id(kind_of(kind)) {
                    None => ("no_credit".to_owned(), -1),
                    Some(Ok(id)) => {
                        let id = i64::try_from(id).unwrap();
                        self.alloc_ids.push(id);
                        ("ok".to_owned(), id)
                    }
                    Some(Err(_)) => ("closed".to_owned(), -1),
                };
                self.last_alloc_result = result;
                self.last_alloc_id = id;
            }
            "peerStream" => {
                let index = after.index.expect("peerStream picks index");
                let stream_id = peer_stream_id(index);
                let live_before = self
                    .session
                    .receive_streams
                    .lock()
                    .expect("receive streams lock")
                    .contains_key(&stream_id);
                let ended_data = self.receiver.parameters_received()
                    && index < self.receiver.peer_opened_unidirectional()
                    && !live_before;
                self.ended_data_seen |= ended_data;
                self.receiver.deliver_frame(Frame::Stream {
                    stream_id,
                    offset: 0,
                    data: Bytes::new(),
                    fin: false,
                });
                self.drain_handles();
            }
            "peerFinish" => {
                let index = after.index.expect("peerFinish picks index");
                self.receiver.deliver_frame(Frame::Stream {
                    stream_id: peer_stream_id(index),
                    offset: 0,
                    data: Bytes::new(),
                    fin: true,
                });
            }
            "peerDrop" => {
                let index = usize::try_from(after.index.expect("peerDrop picks index")).unwrap();
                drop(
                    self.handles[index]
                        .take()
                        .expect("peerDrop drops an open handle"),
                );
            }
            "grantReleased" => {
                let frames = self.sender.grant_released_uni();
                assert_eq!(
                    frames.len(),
                    1,
                    "grantReleased queues one MAX_STREAMS: {frames:?}"
                );
                match &frames[0] {
                    Frame::MaxStreams {
                        bidirectional: false,
                        maximum,
                    } => self.max_streams_sent.push(i64::try_from(*maximum).unwrap()),
                    other => panic!("unexpected MAX_STREAMS grant {other:?}"),
                }
            }
            "localClose" => {
                self.session.close(
                    ConnectionClose::Application {
                        error_code: 0,
                        reason: "local".to_owned(),
                    },
                    "local".to_owned(),
                );
            }
            "peerClose" => {
                let code = after.code.expect("peerClose picks code");
                self.receiver
                    .deliver_frame(Frame::ConnectionClose(ConnectionClose::Application {
                        error_code: code,
                        reason: "peer".to_owned(),
                    }));
            }
            "transportLost" => {
                self.session.set_closed(TransportClose {
                    code: None,
                    reason: "transport_lost".to_owned(),
                });
            }
            "insertSendQuota" => {
                assert!(self.send_quota.is_none(), "insertSendQuota runs once");
                self.send_quota = Some(self.session.register_send_stream(SEND_PROBE_STREAM));
            }
            // `register_send_stream` runs the `is_closed` check synchronously;
            // this action catches up the model's checked ghost.
            "checkSendQuotaClosed" => {}
            "insertReceiveStream" => {
                assert!(self.recv_stream.is_none(), "insertReceiveStream runs once");
                self.recv_stream = Some(
                    self.session
                        .register_receive_stream(RECV_PROBE_STREAM, 1024),
                );
            }
            "checkReceiveStreamClosed" => {}
            "stutter" => {}
            other => panic!("unknown action {other}"),
        }
    }

    fn check(&self, model: &ModelState) {
        let closed = {
            let closed = self.session.closed();
            closed.borrow().clone()
        };
        let (closed_source, close_code, close_detail) = match &closed {
            None => ("none".to_owned(), -1, "none".to_owned()),
            Some(close) => {
                if let Some(code) = close.code {
                    ("peer".to_owned(), i64::from(code), "peer".to_owned())
                } else if close.reason.starts_with("protocol violation by the peer: ") {
                    let detail = if close
                        .reason
                        .contains("the first frame is not QX_TRANSPORT_PARAMETERS")
                    {
                        "first_frame_not_parameters"
                    } else if close
                        .reason
                        .contains("QX_TRANSPORT_PARAMETERS received twice")
                    {
                        "duplicate_parameters"
                    } else if close.reason.contains("after it ended") {
                        "stream_after_ended"
                    } else if close.reason.contains("beyond MAX_STREAMS") {
                        "stream_limit"
                    } else {
                        panic!("unexpected protocol violation: {}", close.reason)
                    };
                    ("violation".to_owned(), -1, detail.to_owned())
                } else if close.reason == "local" {
                    ("local".to_owned(), -1, "local".to_owned())
                } else if close.reason == "transport_lost" {
                    ("lost".to_owned(), -1, "transport_lost".to_owned())
                } else {
                    panic!("unexpected close: {close:?}")
                }
            }
        };
        assert_eq!(model.closed_source, closed_source, "closedSource");
        assert_eq!(model.close_code, close_code, "closeCode");
        assert_eq!(model.close_detail, close_detail, "closeDetail");

        let parameters_received = self.receiver.parameters_received();
        assert_eq!(model.peer_params, parameters_received, "peerParams");
        assert_eq!(
            model.peer_params,
            self.session.peer_parameters.borrow().is_some(),
            "peer parameters stored"
        );

        let (next_bidi, next_uni, peer_max_bidi, peer_max_uni) = {
            let opening = self.session.opening.lock().expect("opening lock");
            (
                i64::try_from(opening.next_bidi).unwrap(),
                i64::try_from(opening.next_uni).unwrap(),
                i64::try_from(opening.peer_max_bidi).unwrap(),
                i64::try_from(opening.peer_max_uni).unwrap(),
            )
        };
        assert_eq!(model.next_bidi, next_bidi, "nextBidi");
        assert_eq!(model.next_uni, next_uni, "nextUni");
        assert_eq!(model.peer_max_bidi, peer_max_bidi, "peerMaxBidi");
        assert_eq!(model.peer_max_uni, peer_max_uni, "peerMaxUni");

        let peer_opened = self.receiver.peer_opened_unidirectional();
        assert_eq!(
            model.peer_opened,
            i64::try_from(peer_opened).unwrap(),
            "peerOpened"
        );
        assert_eq!(
            usize::try_from(peer_opened).unwrap(),
            self.handled,
            "peer handles delivered"
        );
        let live: BTreeSet<i64> = {
            let streams = self
                .session
                .receive_streams
                .lock()
                .expect("receive streams lock");
            (0..=MAX_PEER_INDEX)
                .filter(|&index| streams.contains_key(&peer_stream_id(index)))
                .map(|index| i64::try_from(index).unwrap())
                .collect()
        };
        let ended: BTreeSet<i64> = (0..peer_opened)
            .map(|index| i64::try_from(index).unwrap())
            .filter(|index| !live.contains(index))
            .collect();
        let dropped: BTreeSet<i64> = (0..peer_opened)
            .map(|index| i64::try_from(index).unwrap())
            .filter(|index| self.handles[usize::try_from(*index).unwrap()].is_none())
            .collect();
        assert_eq!(model.live, live, "live");
        assert_eq!(model.ended, ended, "ended");
        assert_eq!(model.dropped, dropped, "dropped");

        let expected_released: BTreeSet<i64> =
            model.ended.intersection(&model.dropped).copied().collect();
        assert_eq!(model.released, expected_released, "released");
        assert_eq!(
            i64::try_from(
                self.session
                    .released_peer_streams(StreamKind::Unidirectional)
            )
            .unwrap(),
            i64::try_from(model.released.len()).unwrap(),
            "released peer streams"
        );
        assert_eq!(
            model.granted,
            i64::try_from(self.sender.granted_unidirectional()).unwrap(),
            "granted"
        );
        assert_eq!(
            model.max_streams_sent, self.max_streams_sent,
            "maxStreamsSent"
        );

        let send_quota_exists = self
            .session
            .send_quotas
            .lock()
            .expect("send quotas lock")
            .contains_key(&SEND_PROBE_STREAM);
        assert_eq!(
            model.send_quota_exists, send_quota_exists,
            "sendQuotaExists"
        );
        let send_quota_lost = self
            .send_quota
            .as_ref()
            .is_some_and(|quota| quota.is_connection_lost());
        assert_eq!(model.send_quota_lost, send_quota_lost, "sendQuotaLost");
        let recv_stream_exists = self
            .session
            .receive_streams
            .lock()
            .expect("receive streams lock")
            .contains_key(&RECV_PROBE_STREAM);
        assert_eq!(
            model.recv_stream_exists, recv_stream_exists,
            "recvStreamExists"
        );
        let recv_stream_lost = self
            .recv_stream
            .as_ref()
            .is_some_and(|shared| shared.is_connection_lost());
        assert_eq!(model.recv_stream_lost, recv_stream_lost, "recvStreamLost");
        // Model sanity checks: the check ghosts follow insertion.
        assert!(!model.send_quota_checked || model.send_quota_exists);
        assert!(!model.recv_stream_checked || model.recv_stream_exists);

        assert_eq!(model.alloc_ids, self.alloc_ids, "allocIds");
        assert_eq!(
            model.last_alloc_result, self.last_alloc_result,
            "lastAllocResult"
        );
        assert_eq!(model.last_alloc_id, self.last_alloc_id, "lastAllocId");
        assert_eq!(model.ended_data_seen, self.ended_data_seen, "endedDataSeen");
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
