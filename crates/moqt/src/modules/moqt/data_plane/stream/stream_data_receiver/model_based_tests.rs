//! Replays `docs/architecture/moqt/models/stream_data_receiver.qnt`.
//!
//! A whole-object `receive` future is polled once per model action and
//! dropped when it waits (the receiver is cancel-safe). A ledger conflict is
//! produced by a fresh ledger primed with a conflicting copy, as the model
//! abstracts the ledger to its pass/fail result.

use std::{
    collections::{BTreeSet, VecDeque},
    future::Future,
    pin::{Pin, pin},
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, Waker},
};

use bytes::Bytes;
use serde_json::Value;
use tokio::io::ReadBuf;

use super::*;
use crate::{
    modules::{
        moqt::{
            data_plane::{
                object::{
                    canonical_object::ForwardingPreference,
                    subgroup::{
                        SubgroupHeader, SubgroupHeaderType, SubgroupId, SubgroupObject,
                        SubgroupObjectField, SubgroupObjectHead,
                    },
                },
                object_ledger::CopySource,
                stream::open_subgroups::OpenSubgroups,
            },
            version::{IncomingStream, Version},
        },
        test_support::quint_replay::{Trace, action, boolean, int, nondet, set, traces, uint, var},
        transport::{
            read_error::ReadError, transport_connection::BoxedReceiveStream,
            transport_receive_stream::TransportReceiveStream,
        },
    },
    object::{ExtensionHeaders, Location, ObjectStatus},
};

#[derive(Debug)]
enum ReadEvent {
    Bytes(Vec<u8>),
    End,
    Error(ReadError),
}

#[derive(Debug, Default)]
struct ReadState {
    events: VecDeque<ReadEvent>,
    eof: bool,
}

#[derive(Debug)]
struct MockReceiveStream {
    state: Arc<Mutex<ReadState>>,
}

impl TransportReceiveStream for MockReceiveStream {
    fn poll_read<'a, 'b>(
        &mut self,
        _cx: &mut Context<'a>,
        buf: &mut ReadBuf<'b>,
    ) -> Poll<Result<(), ReadError>> {
        let mut state = self.state.lock().unwrap();
        let Some(event) = state.events.pop_front() else {
            if state.eof {
                return Poll::Ready(Ok(()));
            }
            return Poll::Pending;
        };
        match event {
            ReadEvent::Bytes(bytes) => {
                let n = bytes.len().min(buf.remaining());
                buf.put_slice(&bytes[..n]);
                if n < bytes.len() {
                    state
                        .events
                        .push_front(ReadEvent::Bytes(bytes[n..].to_vec()));
                }
                Poll::Ready(Ok(()))
            }
            ReadEvent::End => {
                state.eof = true;
                Poll::Ready(Ok(()))
            }
            ReadEvent::Error(error) => Poll::Ready(Err(error)),
        }
    }

    fn stop(&mut self, _error_code: u64) {}
}

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    let mut cx = Context::from_waker(Waker::noop());
    Future::poll(future, &mut cx)
}

fn wait<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    for _ in 0..1000 {
        if let Poll::Ready(output) = poll_once(future.as_mut()) {
            return output;
        }
    }
    panic!("the future stayed pending");
}

fn model_list(value: &Value) -> Vec<u64> {
    value
        .as_array()
        .expect("the model list")
        .iter()
        .map(uint)
        .collect()
}

#[derive(Debug)]
struct ModelState {
    action: String,
    header_fixed: Option<bool>,
    use_parts: Option<bool>,
    ledger_present: Option<bool>,
    id: Option<u64>,
    len: Option<u64>,
    start_frame: Option<bool>,
    imm_bad: Option<bool>,
    conflict: Option<bool>,
    k: Option<u64>,
    kind: Option<String>,
    phase: String,
    fixed: bool,
    parts: bool,
    has_ledger: bool,
    prev_seen: i64,
    open: bool,
    arriving: bool,
    pending_kind: String,
    pending_id: i64,
    pending_len: u64,
    cur_id: i64,
    payload_got: u64,
    headers_returned: u64,
    decoded_ids: Vec<u64>,
    streamed_ids: Vec<u64>,
    starts_delivered: Vec<u64>,
    objects_delivered: Vec<u64>,
    chunks_decoded_total: u64,
    payload_parts_delivered: u64,
    imm_bad_ids: BTreeSet<u64>,
    conflict_ids: BTreeSet<u64>,
}

fn model_state(state: &Value) -> ModelState {
    ModelState {
        action: action(state).to_owned(),
        header_fixed: nondet(state, "headerFixed").map(boolean),
        use_parts: nondet(state, "useParts").map(boolean),
        ledger_present: nondet(state, "ledgerPresent").map(boolean),
        id: nondet(state, "id").map(uint),
        len: nondet(state, "len").map(uint),
        start_frame: nondet(state, "startFrame").map(boolean),
        imm_bad: nondet(state, "immBad").map(boolean),
        conflict: nondet(state, "conflict").map(boolean),
        k: nondet(state, "k").map(uint),
        kind: nondet(state, "kind").map(|value| value.as_str().unwrap().to_owned()),
        phase: var(state, "phase").as_str().expect("phase").to_owned(),
        fixed: boolean(var(state, "fixed")),
        parts: boolean(var(state, "parts")),
        has_ledger: boolean(var(state, "hasLedger")),
        prev_seen: int(var(state, "prevSeen")),
        open: boolean(var(state, "open")),
        arriving: boolean(var(state, "arriving")),
        pending_kind: var(state, "pendingKind")
            .as_str()
            .expect("pendingKind")
            .to_owned(),
        pending_id: int(var(state, "pendingId")),
        pending_len: uint(var(state, "pendingLen")),
        cur_id: int(var(state, "curId")),
        payload_got: uint(var(state, "payloadGot")),
        headers_returned: uint(var(state, "headersReturned")),
        decoded_ids: model_list(var(state, "decodedIds")),
        streamed_ids: model_list(var(state, "streamedIds")),
        starts_delivered: model_list(var(state, "startsDelivered")),
        objects_delivered: model_list(var(state, "objectsDelivered")),
        chunks_decoded_total: uint(var(state, "chunksDecodedTotal")),
        payload_parts_delivered: uint(var(state, "payloadPartsDelivered")),
        imm_bad_ids: set(var(state, "immBadIds")).iter().map(uint).collect(),
        conflict_ids: set(var(state, "conflictIds")).iter().map(uint).collect(),
    }
}

enum Receiver {
    Whole(StreamDataReceiver),
    Parts(SubgroupPartReceiver),
}

impl Receiver {
    fn inner(&self) -> &StreamDataReceiver {
        match self {
            Self::Whole(receiver) => receiver,
            Self::Parts(receiver) => &receiver.receiver,
        }
    }

    fn inner_mut(&mut self) -> &mut StreamDataReceiver {
        match self {
            Self::Whole(receiver) => receiver,
            Self::Parts(receiver) => &mut receiver.receiver,
        }
    }
}

enum Polled {
    Pending,
    Whole(Result<Option<Subgroup>, StreamReceiveError>),
    Parts(Result<Option<SubgroupPart>, StreamReceiveError>),
}

#[derive(Debug, Clone, Copy)]
struct PendingMeta {
    kind: &'static str,
    id: u64,
    len: u64,
    conflict: bool,
}

const TRACK_ALIAS: u64 = 1;
const GROUP_ID: u64 = 0;
const PRIORITY: u8 = 7;

struct Driver {
    state: Arc<Mutex<ReadState>>,
    receiver: Option<Receiver>,
    open_subgroups: OpenSubgroups,
    fixed: bool,
    parts: bool,
    has_ledger: bool,
    message_type: Option<SubgroupHeaderType>,
    subgroup_id: Option<u64>,
    decoder_prev: Option<u64>,
    cur_id: Option<u64>,
    pending: Option<PendingMeta>,
    headers_returned: u64,
    decoded_ids: Vec<u64>,
    streamed_ids: Vec<u64>,
    starts_delivered: Vec<u64>,
    objects_delivered: Vec<u64>,
    chunks_decoded_total: u64,
    payload_parts_delivered: u64,
    imm_bad_ids: BTreeSet<u64>,
    conflict_ids: BTreeSet<u64>,
}

impl Driver {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ReadState::default())),
            receiver: None,
            open_subgroups: OpenSubgroups::new(),
            fixed: false,
            parts: false,
            has_ledger: false,
            message_type: None,
            subgroup_id: None,
            decoder_prev: None,
            cur_id: None,
            pending: None,
            headers_returned: 0,
            decoded_ids: Vec::new(),
            streamed_ids: Vec::new(),
            starts_delivered: Vec::new(),
            objects_delivered: Vec::new(),
            chunks_decoded_total: 0,
            payload_parts_delivered: 0,
            imm_bad_ids: BTreeSet::new(),
            conflict_ids: BTreeSet::new(),
        }
    }

    fn push_bytes(&self, bytes: Vec<u8>) {
        assert!(!bytes.is_empty());
        self.state
            .lock()
            .unwrap()
            .events
            .push_back(ReadEvent::Bytes(bytes));
    }

    fn push_event(&self, event: ReadEvent) {
        self.state.lock().unwrap().events.push_back(event);
    }

    fn poll_receive(&mut self) -> Polled {
        let Some(receiver) = self.receiver.as_mut() else {
            panic!("a receive without a receiver");
        };
        match receiver {
            Receiver::Whole(receiver) => {
                let mut future = pin!(receiver.receive());
                match poll_once(future.as_mut()) {
                    Poll::Ready(result) => Polled::Whole(result),
                    Poll::Pending => Polled::Pending,
                }
            }
            Receiver::Parts(receiver) => {
                let mut future = pin!(receiver.receive());
                match poll_once(future.as_mut()) {
                    Poll::Ready(result) => Polled::Parts(result),
                    Poll::Pending => Polled::Pending,
                }
            }
        }
    }

    fn expect_header(&mut self) {
        if self.parts {
            match self.poll_receive() {
                Polled::Parts(Ok(Some(SubgroupPart::Header(_)))) => {}
                Polled::Parts(other) => panic!("expected a part header, got {other:?}"),
                Polled::Whole(_) | Polled::Pending => panic!("the parts receiver stayed pending"),
            }
        } else {
            match self.poll_receive() {
                Polled::Whole(Ok(Some(Subgroup::Header(_)))) => {}
                Polled::Whole(other) => panic!("expected a whole header, got {other:?}"),
                Polled::Parts(_) | Polled::Pending => panic!("the whole receiver stayed pending"),
            }
        }
    }

    fn expect_pending(&mut self) {
        assert!(matches!(self.poll_receive(), Polled::Pending));
    }

    fn expect_error(&mut self) -> StreamReceiveError {
        match self.poll_receive() {
            Polled::Whole(Err(error)) | Polled::Parts(Err(error)) => error,
            Polled::Whole(Ok(_)) | Polled::Parts(Ok(_)) | Polled::Pending => {
                panic!("expected a receive error")
            }
        }
    }

    fn start(&mut self, fixed: bool, parts: bool, has_ledger: bool) {
        let header = SubgroupHeader::new(
            TRACK_ALIAS,
            GROUP_ID,
            if fixed {
                SubgroupId::None
            } else {
                SubgroupId::FirstObjectIdDelta
            },
            PRIORITY,
            true,
            false,
        );
        let message_type = header.message_type;
        let bytes = header.encode().unwrap().to_vec();
        self.push_bytes(bytes);
        let stream: BoxedReceiveStream = Box::new(MockReceiveStream {
            state: self.state.clone(),
        });
        let incoming = wait(Version::Draft14.accept_uni_stream(stream, Weak::new()))
            .unwrap()
            .expect("a subgroup stream header");
        let IncomingStream::Subgroup(_, mut receiver) = incoming else {
            panic!("expected a subgroup stream");
        };
        assert!(
            self.state.lock().unwrap().events.is_empty(),
            "the stream header was read"
        );
        if has_ledger {
            receiver.check_with(Arc::new(ObjectLedger::new()));
        }
        receiver.count_in(&self.open_subgroups);
        self.receiver = Some(if parts {
            Receiver::Parts(receiver.into_parts())
        } else {
            Receiver::Whole(receiver)
        });
        self.fixed = fixed;
        self.parts = parts;
        self.has_ledger = has_ledger;
        self.message_type = Some(message_type);
        self.subgroup_id = fixed.then_some(0);
        self.decoder_prev = None;
        self.cur_id = None;
        self.pending = None;
        self.headers_returned = 0;
        self.decoded_ids.clear();
        self.streamed_ids.clear();
        self.starts_delivered.clear();
        self.objects_delivered.clear();
        self.chunks_decoded_total = 0;
        self.payload_parts_delivered = 0;
        self.imm_bad_ids.clear();
        self.conflict_ids.clear();
    }

    fn prime_ledger(&mut self, conflict: bool, object_id: u64) {
        let inner = self.receiver.as_mut().unwrap().inner_mut();
        if !self.has_ledger {
            inner.ledger = None;
            return;
        }
        let ledger = Arc::new(ObjectLedger::new());
        if conflict {
            let object = Object {
                location: Location {
                    group_id: GROUP_ID,
                    object_id,
                },
                forwarding: ForwardingPreference::Subgroup {
                    subgroup_id: self.subgroup_id.unwrap_or(0),
                },
                publisher_priority: PRIORITY,
                status: ObjectStatus::Normal,
                extension_headers: ExtensionHeaders::default(),
                payload: Bytes::from_static(b"different"),
                ends_group: false,
            };
            ledger
                .check(&object, CopySource::Subscription(Version::Draft14))
                .unwrap();
        }
        inner.ledger = Some(ledger);
    }

    fn extension_headers(imm_bad: bool) -> ExtensionHeaders {
        if !imm_bad {
            return ExtensionHeaders::default();
        }
        let mut headers = ExtensionHeaders::default();
        headers.push_immutable_extension(Bytes::from_static(&[0x0b, 0x00]));
        headers
    }

    fn delta(&self, id: u64) -> u64 {
        match self.decoder_prev {
            None => id,
            Some(prev) => id
                .checked_sub(prev + 1)
                .expect("object ids increase in the model"),
        }
    }

    fn push_object_bytes(&self, id: u64, len: u64, start_frame: bool, imm_bad: bool) {
        let message_type = self.message_type.expect("the stream header");
        let delta = self.delta(id);
        let headers = Self::extension_headers(imm_bad);
        let bytes = if start_frame {
            SubgroupObjectHead::payload(delta, headers, usize::try_from(len).unwrap())
                .encode(message_type)
                .unwrap()
                .to_vec()
        } else {
            let object = if len == 0 {
                SubgroupObject::Status(ObjectStatus::Normal as u64)
            } else {
                SubgroupObject::Payload(Bytes::from(vec![0u8; usize::try_from(len).unwrap()]))
            };
            SubgroupObjectField {
                object_id_delta: delta,
                extension_headers: headers,
                subgroup_object: object,
            }
            .encode(message_type)
            .to_vec()
        };
        self.push_bytes(bytes);
    }

    fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "start" => self.start(
                after.header_fixed.expect("start picks headerFixed"),
                after.use_parts.expect("start picks useParts"),
                after.ledger_present.expect("start picks ledgerPresent"),
            ),
            "receiveHeader" => {
                self.expect_header();
                assert_eq!(after.phase, "between");
                self.headers_returned += 1;
            }
            "firstFrame" => self.first_frame(after),
            "deliverPeek" => self.deliver_peek(after),
            "receiveFrame" => self.receive_frame(after),
            "payloadChunk" => self.payload_chunk(after),
            "terminate" => self.terminate(after),
            "dropReceiver" => {
                self.receiver.take();
                self.pending = None;
                self.cur_id = None;
            }
            "stutter" => {}
            other => panic!("unknown action {other}"),
        }
    }

    fn first_frame(&mut self, after: &ModelState) {
        let id = after.id.expect("firstFrame picks id");
        let len = after.len.expect("firstFrame picks len");
        let start_frame = after.start_frame.expect("firstFrame picks startFrame");
        let imm_bad = after.imm_bad.expect("firstFrame picks immBad");
        let conflict = after.conflict.expect("firstFrame picks conflict");
        self.push_object_bytes(id, len, start_frame, imm_bad);
        self.expect_header();
        assert_eq!(after.phase, "peek");
        self.decoder_prev = Some(id);
        self.subgroup_id.get_or_insert(id);
        self.pending = Some(PendingMeta {
            kind: if start_frame { "start" } else { "object" },
            id,
            len,
            conflict,
        });
        self.headers_returned += 1;
        self.decoded_ids.push(id);
        if start_frame {
            self.streamed_ids.push(id);
        }
        if imm_bad {
            self.imm_bad_ids.insert(id);
        }
        if self.has_ledger && conflict {
            self.conflict_ids.insert(id);
        }
    }

    fn deliver_peek(&mut self, after: &ModelState) {
        let meta = self.pending.take().expect("a peeked first part");
        self.prime_ledger(meta.conflict, meta.id);
        if after.phase == "failed" {
            let error = self.expect_error();
            assert!(
                matches!(error, StreamReceiveError::MalformedTrack(_)),
                "{error:?}"
            );
            return;
        }
        if meta.kind == "object" {
            if self.parts {
                match self.poll_receive() {
                    Polled::Parts(Ok(Some(SubgroupPart::Object(object)))) => {
                        assert_eq!(object.location.object_id, meta.id);
                    }
                    Polled::Parts(other) => panic!("expected a peeked object, got {other:?}"),
                    Polled::Whole(_) | Polled::Pending => {
                        panic!("the parts receiver stayed pending")
                    }
                }
            } else {
                match self.poll_receive() {
                    Polled::Whole(Ok(Some(Subgroup::Object(object)))) => {
                        assert_eq!(object.location.object_id, meta.id);
                    }
                    Polled::Whole(other) => panic!("expected a peeked object, got {other:?}"),
                    Polled::Parts(_) | Polled::Pending => {
                        panic!("the whole receiver stayed pending")
                    }
                }
            }
            assert_eq!(after.phase, "between");
            self.objects_delivered.push(meta.id);
        } else {
            assert_eq!(meta.kind, "start");
            self.cur_id = Some(meta.id);
            if self.parts {
                match self.poll_receive() {
                    Polled::Parts(Ok(Some(SubgroupPart::ObjectStart {
                        object,
                        payload_len,
                    }))) => {
                        assert_eq!(object.location.object_id, meta.id);
                        assert_eq!(payload_len as u64, meta.len);
                    }
                    Polled::Parts(other) => panic!("expected a peeked start, got {other:?}"),
                    Polled::Whole(_) | Polled::Pending => {
                        panic!("the parts receiver stayed pending")
                    }
                }
                assert_eq!(after.phase, "inPayload");
                self.starts_delivered.push(meta.id);
            } else {
                self.expect_pending();
                assert_eq!(after.phase, "inPayload");
            }
        }
    }

    fn receive_frame(&mut self, after: &ModelState) {
        let id = after.id.expect("receiveFrame picks id");
        let len = after.len.expect("receiveFrame picks len");
        let start_frame = after.start_frame.expect("receiveFrame picks startFrame");
        let imm_bad = after.imm_bad.expect("receiveFrame picks immBad");
        let conflict = after.conflict.expect("receiveFrame picks conflict");
        self.subgroup_id.get_or_insert(id);
        self.push_object_bytes(id, len, start_frame, imm_bad);
        self.prime_ledger(conflict, id);
        self.decoder_prev = Some(id);
        self.decoded_ids.push(id);
        if start_frame {
            self.streamed_ids.push(id);
        }
        if imm_bad {
            self.imm_bad_ids.insert(id);
        }
        if self.has_ledger && conflict {
            self.conflict_ids.insert(id);
        }
        let inline_fails = !start_frame && (imm_bad || (self.has_ledger && conflict));
        if imm_bad {
            let error = self.expect_error();
            assert!(
                matches!(error, StreamReceiveError::MalformedTrack(_)),
                "{error:?}"
            );
            assert_eq!(after.phase, "failed");
            return;
        }
        if start_frame {
            self.cur_id = Some(id);
            if self.parts {
                match self.poll_receive() {
                    Polled::Parts(Ok(Some(SubgroupPart::ObjectStart {
                        object,
                        payload_len,
                    }))) => {
                        assert_eq!(object.location.object_id, id);
                        assert_eq!(payload_len as u64, len);
                    }
                    Polled::Parts(other) => panic!("expected an object start, got {other:?}"),
                    Polled::Whole(_) | Polled::Pending => {
                        panic!("the parts receiver stayed pending")
                    }
                }
                assert_eq!(after.phase, "inPayload");
                self.starts_delivered.push(id);
            } else {
                self.expect_pending();
                assert_eq!(after.phase, "inPayload");
            }
        } else if inline_fails {
            let error = self.expect_error();
            assert!(
                matches!(error, StreamReceiveError::MalformedTrack(_)),
                "{error:?}"
            );
            assert_eq!(after.phase, "failed");
        } else {
            if self.parts {
                match self.poll_receive() {
                    Polled::Parts(Ok(Some(SubgroupPart::Object(object)))) => {
                        assert_eq!(object.location.object_id, id);
                    }
                    Polled::Parts(other) => panic!("expected an inline object, got {other:?}"),
                    Polled::Whole(_) | Polled::Pending => {
                        panic!("the parts receiver stayed pending")
                    }
                }
            } else {
                match self.poll_receive() {
                    Polled::Whole(Ok(Some(Subgroup::Object(object)))) => {
                        assert_eq!(object.location.object_id, id);
                    }
                    Polled::Whole(other) => panic!("expected an inline object, got {other:?}"),
                    Polled::Parts(_) | Polled::Pending => {
                        panic!("the whole receiver stayed pending")
                    }
                }
            }
            assert_eq!(after.phase, "between");
            self.objects_delivered.push(id);
        }
    }

    fn payload_chunk(&mut self, after: &ModelState) {
        let k = after.k.expect("payloadChunk picks k");
        self.push_bytes(vec![0u8; usize::try_from(k).unwrap()]);
        self.chunks_decoded_total += 1;
        match after.phase.as_str() {
            "inPayload" => {
                if self.parts {
                    match self.poll_receive() {
                        Polled::Parts(Ok(Some(SubgroupPart::Payload { data, last }))) => {
                            assert_eq!(data.len() as u64, k);
                            assert!(!last, "a non-final chunk");
                        }
                        Polled::Parts(other) => panic!("expected a payload part, got {other:?}"),
                        Polled::Whole(_) | Polled::Pending => {
                            panic!("the parts receiver stayed pending")
                        }
                    }
                    self.payload_parts_delivered += 1;
                } else {
                    self.expect_pending();
                }
            }
            "between" => {
                match self.poll_receive() {
                    Polled::Parts(Ok(Some(SubgroupPart::Payload { data, last }))) => {
                        assert_eq!(data.len() as u64, k);
                        assert!(last, "the final chunk");
                        self.payload_parts_delivered += 1;
                    }
                    Polled::Parts(other) => panic!("expected the last payload part, got {other:?}"),
                    Polled::Whole(Ok(Some(Subgroup::Object(object)))) => {
                        assert_eq!(object.location.object_id, self.cur_id.expect("an object"));
                    }
                    Polled::Whole(other) => panic!("expected the completed object, got {other:?}"),
                    Polled::Pending => panic!("the receiver stayed pending"),
                }
                self.objects_delivered
                    .push(self.cur_id.take().expect("an object"));
            }
            "failed" => {
                let error = self.expect_error();
                assert!(
                    matches!(error, StreamReceiveError::MalformedTrack(_)),
                    "{error:?}"
                );
            }
            phase => panic!("unexpected payloadChunk phase {phase}"),
        }
    }

    fn terminate(&mut self, after: &ModelState) {
        let kind = after.kind.as_deref().expect("terminate picks kind");
        let event = match kind {
            "fin" => ReadEvent::End,
            "reset" => ReadEvent::Error(ReadError::Reset(0)),
            "error" => ReadEvent::Error(ReadError::ConnectionLost),
            other => panic!("unknown terminate kind {other}"),
        };
        self.push_event(event);
        if after.phase == "ended" {
            match self.poll_receive() {
                Polled::Parts(Ok(None)) | Polled::Whole(Ok(None)) => {}
                Polled::Parts(other) => panic!("expected a clean end, got {other:?}"),
                Polled::Whole(other) => panic!("expected a clean end, got {other:?}"),
                Polled::Pending => panic!("the receiver stayed pending"),
            }
        } else {
            assert_eq!(after.phase, "failed");
            let _ = self.expect_error();
        }
    }

    fn check(&self, model: &ModelState) {
        assert_eq!(self.fixed, model.fixed, "the fixed header choice");
        assert_eq!(self.parts, model.parts, "the API choice");
        assert_eq!(self.has_ledger, model.has_ledger, "the ledger choice");
        assert_eq!(
            self.decoder_prev.map_or(-1, |id| id as i64),
            model.prev_seen,
            "the previous object id"
        );
        assert_eq!(
            self.headers_returned, model.headers_returned,
            "headers returned"
        );
        assert_eq!(self.decoded_ids, model.decoded_ids, "decoded object ids");
        assert_eq!(self.streamed_ids, model.streamed_ids, "streamed object ids");
        assert_eq!(
            self.starts_delivered, model.starts_delivered,
            "object starts delivered"
        );
        assert_eq!(
            self.objects_delivered, model.objects_delivered,
            "objects delivered"
        );
        assert_eq!(
            self.chunks_decoded_total, model.chunks_decoded_total,
            "payload chunks decoded"
        );
        assert_eq!(
            self.payload_parts_delivered, model.payload_parts_delivered,
            "payload parts delivered"
        );
        assert_eq!(
            self.imm_bad_ids, model.imm_bad_ids,
            "bad immutable properties"
        );
        assert_eq!(self.conflict_ids, model.conflict_ids, "ledger conflicts");
        assert_eq!(
            self.open_subgroups.is_empty(),
            !model.open,
            "the open subgroup guard"
        );
        match model.phase.as_str() {
            "new" => assert!(self.receiver.is_none(), "no receiver before start"),
            "dropped" => {
                assert!(self.receiver.is_none(), "the receiver was dropped");
                assert!(!model.open);
            }
            phase => {
                let Some(receiver) = self.receiver.as_ref() else {
                    panic!("a receiver in phase {phase}");
                };
                let inner = receiver.inner();
                assert_eq!(
                    inner.failed.is_some(),
                    phase == "failed",
                    "the sticky failure"
                );
                assert_eq!(
                    inner.header_returned,
                    model.headers_returned == 1,
                    "the returned header flag"
                );
                assert_eq!(
                    inner.first_part.is_some(),
                    phase == "peek",
                    "the stored first part"
                );
                assert_eq!(
                    inner.arriving.is_some(),
                    model.arriving,
                    "the arriving object"
                );
                assert_eq!(inner.open.is_some(), model.open, "the open guard");
                if matches!(phase, "await" | "peek" | "between" | "ended") {
                    assert!(inner.pending.is_none(), "no pending object in {phase}");
                }
                if phase == "inPayload" {
                    if model.parts {
                        assert!(
                            inner.pending.is_none(),
                            "the parts API keeps no pending object"
                        );
                    } else {
                        assert!(
                            inner.pending.is_some(),
                            "the whole receive keeps its pending object"
                        );
                    }
                }
                if let Some(pending) = &inner.pending {
                    let (object, payload) = &**pending;
                    assert_eq!(
                        object.location.object_id,
                        u64::try_from(model.cur_id).expect("a pending object id"),
                        "the pending object id"
                    );
                    if phase == "inPayload" {
                        assert_eq!(
                            payload.len() as u64,
                            model.payload_got,
                            "the pending payload bytes"
                        );
                    }
                }
                if let Some(arriving) = &inner.arriving {
                    assert_eq!(
                        arriving.as_ref().0.location.object_id,
                        u64::try_from(model.cur_id).expect("an arriving object id"),
                        "the arriving object id"
                    );
                }
                if phase == "peek" {
                    match inner.first_part.as_deref().expect("the first part") {
                        SubgroupPart::Object(object) => {
                            assert_eq!(model.pending_kind, "object");
                            assert_eq!(object.location.object_id, model.pending_id as u64);
                            assert_eq!(object.payload.len() as u64, model.pending_len);
                        }
                        SubgroupPart::ObjectStart {
                            object,
                            payload_len,
                        } => {
                            assert_eq!(model.pending_kind, "start");
                            assert_eq!(object.location.object_id, model.pending_id as u64);
                            assert_eq!(*payload_len as u64, model.pending_len);
                        }
                        other => panic!("unexpected first part {other:?}"),
                    }
                }
            }
        }
    }
}

fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new();
    driver.check(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        eprintln!(
            "{} step {}: {} {:?}",
            trace.path.display(),
            index + 1,
            pair[1].action,
            (
                pair[1].id,
                pair[1].len,
                pair[1].start_frame,
                pair[1].imm_bad,
                pair[1].conflict,
                pair[1].k,
                pair[1].kind.as_deref(),
            )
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
