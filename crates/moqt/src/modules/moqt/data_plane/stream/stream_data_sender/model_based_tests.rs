//! Replays `docs/architecture/moqt/models/stream_data_sender.qnt`: transport
//! outcomes are scripted per wire stream, and actions after a successful
//! `close` or `reset` are stutters because callers stop using the sender.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use bytes::{Bytes, BytesMut};
use serde_json::Value;

use super::*;
use crate::modules::moqt::control_plane::control_messages::key_value_pair::{
    KeyValuePair, VariantType,
};
use crate::modules::{
    moqt::data_plane::stream::unacknowledged_streams::UnacknowledgedStreams,
    test_support::quint_replay::{
        Trace, action, boolean, int, map, nondet, set, traces, uint, var,
    },
};
use crate::{
    modules::transport::transport_send_stream::{TransportSendError, TransportSendStream},
    object::{
        DataStreamResetCode, ExtensionHeaders, ForwardingPreference, Location, Object,
        ObjectStatus, SubgroupStart,
    },
};

const STREAMS: [u64; 2] = [0, 1];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Send,
    Close,
    Reset,
}

#[derive(Debug)]
struct Call {
    id: u64,
    op: Op,
    bytes: usize,
    ok: bool,
}

#[derive(Debug, Default)]
struct StreamFail {
    send: bool,
    close: bool,
    reset: bool,
}

#[derive(Debug)]
struct MockSendStream {
    id: u64,
    fail: Arc<Mutex<StreamFail>>,
    calls: Arc<Mutex<Vec<Call>>>,
}

#[async_trait::async_trait]
impl TransportSendStream for MockSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        let fail = self.fail.lock().unwrap().send;
        self.calls.lock().unwrap().push(Call {
            id: self.id,
            op: Op::Send,
            bytes: buffer.len(),
            ok: !fail,
        });
        if fail {
            Err(TransportSendError::ClosedStream)
        } else {
            Ok(())
        }
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        let fail = self.fail.lock().unwrap().close;
        self.calls.lock().unwrap().push(Call {
            id: self.id,
            op: Op::Close,
            bytes: 0,
            ok: !fail,
        });
        if fail {
            Err(TransportSendError::ClosedStream)
        } else {
            Ok(())
        }
    }

    async fn reset(&mut self, _error_code: u64) -> Result<(), TransportSendError> {
        let fail = self.fail.lock().unwrap().reset;
        self.calls.lock().unwrap().push(Call {
            id: self.id,
            op: Op::Reset,
            bytes: 0,
            ok: !fail,
        });
        if fail {
            Err(TransportSendError::ClosedStream)
        } else {
            Ok(())
        }
    }

    fn set_priority(&mut self, _priority: i32) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn poll_stopped(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<u64>> {
        std::task::Poll::Pending
    }

    fn is_stopped(&mut self) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelState {
    action: String,
    id: Option<u64>,
    bad: Option<bool>,
    mask: Option<u64>,
    len: Option<u64>,
    n: Option<u64>,
    streams: BTreeSet<u64>,
    dead: BTreeSet<u64>,
    ever_dead: BTreeSet<u64>,
    prev_id: BTreeMap<u64, i64>,
    payload_remaining: i64,
    phase: String,
    sent_ids: BTreeMap<u64, Vec<u64>>,
    expected_payload: BTreeMap<u64, i64>,
    sent_payload: BTreeMap<u64, i64>,
    sent_at_drop: BTreeMap<u64, i64>,
}

fn u64_set(value: &Value) -> BTreeSet<u64> {
    set(value).iter().map(uint).collect()
}

fn i64_map(value: &Value) -> BTreeMap<u64, i64> {
    map(value)
        .map(|(key, value)| (uint(key), int(value)))
        .collect()
}

fn ids_map(value: &Value) -> BTreeMap<u64, Vec<u64>> {
    map(value)
        .map(|(key, value)| {
            (
                uint(key),
                value
                    .as_array()
                    .expect("the sent ids list")
                    .iter()
                    .map(uint)
                    .collect(),
            )
        })
        .collect()
}

fn model_state(state: &Value) -> ModelState {
    ModelState {
        action: action(state).to_owned(),
        id: nondet(state, "id").map(uint),
        bad: nondet(state, "bad").map(boolean),
        mask: nondet(state, "mask").map(uint),
        len: nondet(state, "len").map(uint),
        n: nondet(state, "n").map(uint),
        streams: u64_set(var(state, "streams")),
        dead: u64_set(var(state, "dead")),
        ever_dead: u64_set(var(state, "everDead")),
        prev_id: i64_map(var(state, "prevId")),
        payload_remaining: int(var(state, "payloadRemaining")),
        phase: var(state, "phase").as_str().expect("phase").to_owned(),
        sent_ids: ids_map(var(state, "sentIds")),
        expected_payload: i64_map(var(state, "expectedPayload")),
        sent_payload: i64_map(var(state, "sentPayload")),
        sent_at_drop: i64_map(var(state, "sentAtDrop")),
    }
}

fn failed(mask: u64, stream: u64) -> bool {
    match stream {
        0 => mask & 1 != 0,
        1 => mask & 2 != 0,
        _ => false,
    }
}

fn object(id: u64, bad: bool) -> Object {
    Object {
        location: Location {
            group_id: 0,
            object_id: id,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: 7,
        status: ObjectStatus::Normal,
        // An even key takes an integer, so a byte string under it does not encode.
        extension_headers: ExtensionHeaders::new(if bad {
            vec![KeyValuePair {
                key: 0x10,
                value: VariantType::Odd(Bytes::new()),
            }]
        } else {
            Vec::new()
        }),
        payload: Bytes::new(),
        ends_group: false,
    }
}

struct Driver {
    sender: StreamDataSender<HeaderSent>,
    fails: [Arc<Mutex<StreamFail>>; 2],
    calls: Arc<Mutex<Vec<Call>>>,
    streams: BTreeSet<u64>,
    dead: BTreeSet<u64>,
    ever_dead: BTreeSet<u64>,
    prev_id: BTreeMap<u64, i64>,
    sent_ids: BTreeMap<u64, Vec<u64>>,
    expected_payload: BTreeMap<u64, i64>,
    sent_payload: BTreeMap<u64, i64>,
    sent_at_drop: BTreeMap<u64, i64>,
}

impl Driver {
    async fn new() -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut fails = Vec::new();
        let streams = STREAMS
            .iter()
            .map(|&id| {
                let fail = Arc::new(Mutex::new(StreamFail::default()));
                fails.push(fail.clone());
                WireStream::new(
                    Version::Draft18,
                    1,
                    Box::new(MockSendStream {
                        id,
                        fail,
                        calls: calls.clone(),
                    }),
                    &UnacknowledgedStreams::default(),
                )
            })
            .collect();
        let sender = StreamDataSender::on_streams(streams)
            .start(SubgroupStart {
                group_id: 0,
                subgroup_id: 0,
                publisher_priority: 7,
                ends_group: false,
            })
            .await
            .expect("the subgroup header is sent on both streams");
        calls.lock().unwrap().clear();
        Self {
            sender,
            fails: fails.try_into().expect("two stream failures"),
            calls,
            streams: STREAMS.into_iter().collect(),
            dead: BTreeSet::new(),
            ever_dead: BTreeSet::new(),
            prev_id: STREAMS.into_iter().map(|id| (id, -1)).collect(),
            sent_ids: STREAMS.into_iter().map(|id| (id, Vec::new())).collect(),
            expected_payload: STREAMS.into_iter().map(|id| (id, 0)).collect(),
            sent_payload: STREAMS.into_iter().map(|id| (id, 0)).collect(),
            sent_at_drop: STREAMS.into_iter().map(|id| (id, 0)).collect(),
        }
    }

    fn configure(&self, mask: u64) {
        for id in STREAMS {
            let fail = self.dead.contains(&id) || failed(mask, id);
            let mut state = self.fails[usize::try_from(id).unwrap()].lock().unwrap();
            state.send = fail;
            state.close = fail;
            state.reset = fail;
        }
        self.calls.lock().unwrap().clear();
    }

    async fn step(&mut self, before: &ModelState, after: &ModelState) {
        // The Rust type has no closed state: callers stop using a sender once
        // it is closed or reset, so every model action on it is a stutter.
        if before.phase == "closedFin" || before.phase == "closedReset" {
            assert!(self.calls.lock().unwrap().is_empty());
            return;
        }
        match after.action.as_str() {
            "sendObject" => {
                let id = after.id.expect("sendObject picks id");
                let bad = after.bad.expect("sendObject picks bad");
                self.configure(after.mask.expect("sendObject picks mask"));
                let result = self.sender.send_object(&object(id, bad)).await;
                self.observe_object_action(result.is_ok(), id, None);
            }
            "beginObject" => {
                let id = after.id.expect("beginObject picks id");
                let bad = after.bad.expect("beginObject picks bad");
                let len = after.len.expect("beginObject picks len");
                self.configure(after.mask.expect("beginObject picks mask"));
                let result = self
                    .sender
                    .begin_object(&object(id, bad), usize::try_from(len).unwrap())
                    .await;
                self.observe_object_action(result.is_ok(), id, Some(len));
            }
            "sendPayload" => {
                let n = after.n.expect("sendPayload picks n");
                self.configure(after.mask.expect("sendPayload picks mask"));
                let data = Bytes::from(vec![0u8; usize::try_from(n).unwrap()]);
                let result = self.sender.send_payload(&data).await;
                self.observe_payload_action(result.is_ok());
            }
            "close" => {
                self.configure(after.mask.expect("close picks mask"));
                let result = self.sender.close().await;
                self.observe_stream_action(result.is_ok());
            }
            "reset" => {
                self.configure(after.mask.expect("reset picks mask"));
                let result = self.sender.reset(DataStreamResetCode::InternalError).await;
                self.observe_stream_action(result.is_ok());
            }
            "stutter" => {}
            other => panic!("unknown action {other}"),
        }
    }

    fn observe_object_action(&mut self, ok: bool, object_id: u64, payload_len: Option<u64>) {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        for call in &calls {
            assert_eq!(call.op, Op::Send);
            assert!(self.streams.contains(&call.id));
            self.prev_id.insert(call.id, object_id as i64);
            if !call.ok {
                self.dead.insert(call.id);
                self.ever_dead.insert(call.id);
            } else {
                self.sent_ids.get_mut(&call.id).unwrap().push(object_id);
                if let Some(len) = payload_len {
                    self.expected_payload.insert(call.id, len as i64);
                    self.sent_payload.insert(call.id, 0);
                }
            }
        }
        self.settle_streams(ok, &calls);
    }

    fn observe_payload_action(&mut self, ok: bool) {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        for call in &calls {
            assert_eq!(call.op, Op::Send);
            assert!(self.streams.contains(&call.id));
            if !call.ok {
                self.dead.insert(call.id);
                self.ever_dead.insert(call.id);
            } else {
                let sent = self.sent_payload.get_mut(&call.id).unwrap();
                *sent += i64::try_from(call.bytes).unwrap();
            }
        }
        self.settle_streams(ok, &calls);
    }

    fn observe_stream_action(&mut self, ok: bool) {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        for call in &calls {
            assert!(matches!(call.op, Op::Close | Op::Reset));
            assert!(self.streams.contains(&call.id));
            if !call.ok {
                self.dead.insert(call.id);
                self.ever_dead.insert(call.id);
            }
        }
        self.settle_streams(ok, &calls);
    }

    fn settle_streams(&mut self, ok: bool, calls: &[Call]) {
        let next = if ok {
            calls
                .iter()
                .filter(|call| call.ok)
                .map(|call| call.id)
                .collect::<BTreeSet<_>>()
        } else {
            self.streams.clone()
        };
        let dropped: Vec<u64> = self.streams.difference(&next).copied().collect();
        for id in dropped {
            self.sent_at_drop.insert(id, self.sent_payload[&id]);
        }
        assert!(next.is_subset(&self.streams), "a stream came back");
        self.streams = next;
    }

    fn check(&self, model: &ModelState) {
        assert_eq!(
            self.sender.streams.len(),
            model.streams.len(),
            "the number of wire streams"
        );
        assert_eq!(self.streams, model.streams, "the surviving streams");
        assert_eq!(
            i64::try_from(self.sender.payload_remaining).unwrap(),
            model.payload_remaining,
            "the remaining payload"
        );
        assert_eq!(self.dead, model.dead, "the dead streams");
        assert_eq!(self.ever_dead, model.ever_dead, "the ever-dead streams");
        assert_eq!(self.prev_id, model.prev_id, "the previous object ids");
        assert_eq!(self.sent_ids, model.sent_ids, "the accepted object ids");
        assert_eq!(
            self.expected_payload, model.expected_payload,
            "the announced payload lengths"
        );
        assert_eq!(
            self.sent_payload, model.sent_payload,
            "the payload bytes sent"
        );
        assert_eq!(
            self.sent_at_drop, model.sent_at_drop,
            "the payload bytes frozen at drop"
        );
    }
}

async fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new().await;
    driver.check(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        eprintln!(
            "{} step {}: {} {:?}",
            trace.path.display(),
            index + 1,
            pair[1].action,
            (
                pair[1].id,
                pair[1].bad,
                pair[1].mask,
                pair[1].len,
                pair[1].n
            )
        );
        driver.step(&pair[0], &pair[1]).await;
        driver.check(&pair[1]);
    }
}

#[tokio::test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace).await;
    }
}
