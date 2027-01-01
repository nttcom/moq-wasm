//! What a stream's transport is handed: the bytes of head then payload, with a
//! large payload shared instead of copied.

use std::{
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use proptest::{prelude::*, sample::select};

use super::*;
use crate::{
    modules::{
        test_support::{
            WRITTEN, connection_wrapper::SendStreamWrapper, within, written_uni_stream,
        },
        transport::{
            qmux::in_memory::read_to_end,
            transport_send_stream::{TransportSendError, TransportSendStream},
        },
    },
    object::{ExtensionHeaders, ForwardingPreference, Location, Object, ObjectStatus},
};

const START: SubgroupStart = SubgroupStart {
    group_id: 3,
    subgroup_id: 1,
    publisher_priority: 9,
    ends_group: true,
    first_object: true,
};

/// Keeps the trait's `send_chunks`, as the browser and QMux streams do.
#[derive(Debug)]
struct DefaultSendChunks(BoxedSendStream);

impl SendStreamWrapper for DefaultSendChunks {
    fn inner_mut(&mut self) -> &mut BoxedSendStream {
        &mut self.0
    }
}

/// The address and length of each chunk of each `send_chunks` call.
type Calls = Arc<Mutex<Vec<Vec<(usize, usize)>>>>;

#[derive(Debug, Default)]
struct ChunkSendStream(Calls);

#[async_trait::async_trait]
impl TransportSendStream for ChunkSendStream {
    async fn send(&mut self, _buffer: &BytesMut) -> Result<(), TransportSendError> {
        unreachable!("a data stream sends chunks")
    }

    async fn send_chunks(&mut self, chunks: &mut [Bytes]) -> Result<(), TransportSendError> {
        let call = chunks.iter().map(address).collect();
        self.0.lock().unwrap().push(call);
        Ok(())
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        Ok(())
    }

    async fn reset(&mut self, _error_code: u64) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn set_priority(&mut self, _priority: i32) -> Result<(), TransportSendError> {
        Ok(())
    }

    fn poll_stopped(&mut self, _cx: &mut Context<'_>) -> Poll<Option<u64>> {
        Poll::Pending
    }

    fn is_stopped(&mut self) -> bool {
        false
    }
}

fn address(bytes: &Bytes) -> (usize, usize) {
    (bytes.as_ptr() as usize, bytes.len())
}

fn wire_stream(version: Version, send_stream: BoxedSendStream) -> WireStream {
    WireStream::new(
        version,
        WireTrackAlias::new(1),
        send_stream,
        &UnacknowledgedStreams::default(),
    )
}

fn object(object_id: u64, payload_len: usize) -> Object {
    let payload: Vec<u8> = (0..payload_len)
        .map(|index| ((index as u64 + object_id) % 251) as u8)
        .collect();
    Object {
        location: Location {
            group_id: START.group_id,
            object_id,
        },
        forwarding: ForwardingPreference::Subgroup {
            subgroup_id: START.subgroup_id,
        },
        publisher_priority: START.publisher_priority,
        ends_group: false,
        status: ObjectStatus::Normal,
        extension_headers: ExtensionHeaders::default(),
        payload: payload.into(),
    }
}

/// A payload length, and the piece length `send_payload` delivers it in, if
/// not as a whole object.
type Planned = (usize, Option<usize>);

/// What head and payload encoded into one buffer put on the wire.
fn encoded(version: Version, plan: &[Planned]) -> Vec<u8> {
    let mut encoder = SubgroupEncoder::new(version, WireTrackAlias::new(1));
    let mut bytes = encoder.header(START).unwrap().to_vec();
    for (object_id, &(payload_len, _)) in (0..).zip(plan) {
        bytes.extend_from_slice(&encoder.object(&object(object_id, payload_len)).unwrap());
    }
    bytes
}

async fn send(version: Version, send_stream: BoxedSendStream, plan: &[Planned]) {
    let mut sender = StreamDataSender::on_streams(vec![wire_stream(version, send_stream)])
        .start(START)
        .await
        .unwrap();
    for (object_id, &(payload_len, piece_len)) in (0..).zip(plan) {
        let mut object = object(object_id, payload_len);
        match piece_len {
            Some(piece_len) if payload_len > 0 => {
                let mut payload = std::mem::take(&mut object.payload);
                sender.begin_object(&object, payload_len).await.unwrap();
                while !payload.is_empty() {
                    let piece = payload.split_to(piece_len.min(payload.len()));
                    sender.send_payload(&piece).await.unwrap();
                }
            }
            _ => sender.send_object(&object).await.unwrap(),
        }
    }
    sender.close().await.unwrap();
}

/// A real stream of the peer's, and whether its own `send_chunks` is used.
#[derive(Clone, Copy, Debug)]
enum Transport {
    Quic,
    Wt,
    DefaultSendChunks,
}

const TRANSPORTS: [Transport; 3] = [Transport::Quic, Transport::Wt, Transport::DefaultSendChunks];

async fn read_by_peer(version: Version, transport: Transport, plan: &[Planned]) -> Vec<u8> {
    let (scheme, path) = match transport {
        Transport::Wt => ("https", "/moq"),
        Transport::Quic | Transport::DefaultSendChunks => ("moqt", ""),
    };
    let mut stream = written_uni_stream("payload-sharing", scheme, path).await;
    let sender = match transport {
        Transport::DefaultSendChunks => Box::new(DefaultSendChunks(stream.sender)),
        Transport::Quic | Transport::Wt => stream.sender,
    };
    let (_, read) = within(async {
        tokio::join!(
            send(version, sender, plan),
            read_to_end(&mut stream.receiver)
        )
    })
    .await;
    read.unwrap().split_off(WRITTEN.len())
}

fn payload_len() -> impl Strategy<Value = usize> {
    select(vec![
        0, 1, 1023, 1024, 1025, 16_383, 16_384, 16_385, 65_537, 100_000,
    ])
}

fn planned() -> impl Strategy<Value = Planned> {
    let piece_len = select(vec![1_000, 16_383, 16_384, 16_385, 65_536]);
    (payload_len(), prop::option::of(piece_len))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn the_peer_reads_head_then_payload_of_every_object(
        version in select(vec![Version::Draft14, Version::Draft18]),
        plan in prop::collection::vec(planned(), 1..6),
    ) {
        // Arrange
        let expected = encoded(version, &plan);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        for transport in TRANSPORTS {
            // Act
            let read = runtime.block_on(read_by_peer(version, transport, &plan));

            // Assert: compared without printing payloads of 100 kB
            prop_assert!(read == expected, "{transport:?}: {} bytes", read.len());
        }
    }
}

#[tokio::test]
async fn a_payload_larger_than_the_flow_control_window_arrives_whole() {
    for transport in TRANSPORTS {
        // Arrange: the transport takes the chunks over several partial writes
        let plan = [(4 << 20, None), (10, None)];
        let expected = encoded(Version::Draft14, &plan);

        // Act
        let read = read_by_peer(Version::Draft14, transport, &plan).await;

        // Assert
        assert!(read == expected, "{transport:?}: {} bytes", read.len());
    }
}

#[tokio::test]
async fn a_payload_of_1_kib_or_more_is_shared_by_every_stream_and_a_shorter_one_joined() {
    // Arrange: a subgroup sent on two connections
    let (large, short) = (object(0, 1024), object(1, 1023));
    let calls = [Calls::default(), Calls::default()];
    let streams = calls
        .iter()
        .map(|calls| wire_stream(Version::Draft14, Box::new(ChunkSendStream(calls.clone()))))
        .collect();
    let mut sender = StreamDataSender::on_streams(streams)
        .start(START)
        .await
        .unwrap();

    // Act
    sender.send_object(&large).await.unwrap();
    sender.send_object(&short).await.unwrap();

    // Assert: each call list starts with the subgroup header
    for calls in calls {
        let calls = calls.lock().unwrap();
        assert_eq!(calls[1].len(), 2, "head and payload");
        assert_eq!(calls[1][1], address(&large.payload));
        assert_eq!(calls[2].len(), 1, "one buffer");
        assert!(calls[2][0].1 > short.payload.len());
    }
}

#[tokio::test]
async fn a_payload_piece_is_shared_only_from_16_kib() {
    // Arrange
    let mut payload = object(0, 2 * SHARED_PIECE_MIN_LEN - 1).payload;
    let calls = Calls::default();
    let stream = wire_stream(Version::Draft14, Box::new(ChunkSendStream(calls.clone())));
    let mut sender = StreamDataSender::on_streams(vec![stream])
        .start(START)
        .await
        .unwrap();
    sender
        .begin_object(&object(0, 0), payload.len())
        .await
        .unwrap();
    let shared = payload.split_to(SHARED_PIECE_MIN_LEN);

    // Act
    sender.send_payload(&shared).await.unwrap();
    sender.send_payload(&payload).await.unwrap();

    // Assert: after the header and the object's head
    let calls = calls.lock().unwrap();
    assert_eq!(calls[2], [address(&shared)]);
    assert_eq!(calls[3][0].1, payload.len());
    assert_ne!(calls[3][0].0, address(&payload).0, "a copy");
}

#[tokio::test]
async fn an_empty_payload_piece_reaches_no_transport() {
    // Arrange
    let calls = Calls::default();
    let stream = wire_stream(Version::Draft14, Box::new(ChunkSendStream(calls.clone())));
    let mut sender = StreamDataSender::on_streams(vec![stream])
        .start(START)
        .await
        .unwrap();
    sender.begin_object(&object(0, 0), 1).await.unwrap();

    // Act
    sender.send_payload(&Bytes::new()).await.unwrap();

    // Assert: the header and the object's head only; quinn would hold an
    // empty chunk back until the peer grants credit
    assert_eq!(calls.lock().unwrap().len(), 2);
}
