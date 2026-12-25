//! Limits on an RTMP peer's chunk stream, checked before the bytes reach
//! `rml_rtmp`, which parses every message before the peer has shown any
//! credential and has no limits of its own.

use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};
use rml_rtmp::sessions::{
    ServerSession, ServerSessionConfig, ServerSessionError, ServerSessionResult,
};

const INITIAL_CHUNK_SIZE: usize = 128;
/// The limit for every message but the audio and video of a publish. `connect`,
/// `publish` and `onMetaData` take a few hundred bytes.
const MAX_MESSAGE_LENGTH: u32 = 64 * 1024;
/// `rml_amf0` recurses once per nested value without a limit of its own. Every
/// level costs one object (0x03), ECMA array (0x08) or strict array (0x0a)
/// marker byte, so the number of these bytes in a message bounds the depth
/// without parsing AMF0. A debug build overflows a 2 MiB stack from about 700
/// levels on (ECMA arrays; objects are close, strict arrays take twice as many).
const MAX_CONTAINER_MARKERS: usize = 128;
/// A timestamp field of this value is followed by a 4-byte extended timestamp.
const EXTENDED_TIMESTAMP: u32 = 0x00FF_FFFF;
/// 3 bytes of basic header, 11 of message header, 4 of extended timestamp.
const MAX_HEADER_LENGTH: usize = 18;

const SET_CHUNK_SIZE: u8 = 1;
const AUDIO: u8 = 8;
const VIDEO: u8 = 9;
const AMF0_COMMAND: u8 = 20;
/// `rml_rtmp` reads this one as AMF0 too, after a leading zero byte if any.
const AMF3_COMMAND: u8 = 17;
/// The first bytes of a `createStream` command: an AMF0 string of 12 bytes.
const CREATE_STREAM: &[u8] = b"\x02\x00\x0ccreateStream";
/// The `createStream` commands of a connection. `rml_rtmp` keeps an entry for
/// each, even before `connect`, until a `deleteStream` that it ignores before
/// `connect`. An encoder sends one per stream it starts and publishes at most 4
/// at a time, so this leaves hundreds of restarts and caps the entries at under
/// 100 KB.
const MAX_CREATE_STREAMS: usize = 1024;
/// The chunk streams of a connection. This guard and `rml_rtmp` keep the last
/// header of each until the connection ends, and a peer can name 65,598 of
/// them. Encoders use fewer than 10.
const MAX_CHUNK_STREAMS: usize = 64;

/// The header fields a chunk stream keeps for its later, shorter headers.
#[derive(Clone, Copy, Default)]
struct ChunkStream {
    length: u32,
    type_id: u8,
    timestamp_field: u32,
}

struct Message {
    chunk_stream_id: u32,
    type_id: u8,
    length: usize,
    received: usize,
    container_markers: usize,
    /// The first bytes of the payload: a Set Chunk Size's value, or a
    /// command's name.
    head: [u8; 16],
}

/// A `ServerSession` whose input passes the limits first. The session itself is
/// private, so no input can reach it unchecked.
pub(super) struct GuardedSession {
    guard: ChunkGuard,
    session: ServerSession,
}

impl GuardedSession {
    /// The session and the packets to send before the first input.
    pub(super) fn new() -> Result<(Self, Vec<ServerSessionResult>)> {
        let (session, results) =
            ServerSession::new(ServerSessionConfig::new()).context("create RTMP session")?;
        let guard = ChunkGuard::new();
        Ok((Self { guard, session }, results))
    }

    /// Checks `bytes`, the next ones the peer sent, then parses them. The
    /// connection must end on an error.
    pub(super) fn handle_input(
        &mut self,
        bytes: &[u8],
        publishing: bool,
    ) -> Result<Vec<ServerSessionResult>> {
        self.guard.check(bytes, publishing)?;
        Ok(self.session.handle_input(bytes)?)
    }

    pub(super) fn accept_request(
        &mut self,
        request_id: u32,
    ) -> Result<Vec<ServerSessionResult>, ServerSessionError> {
        self.session.accept_request(request_id)
    }

    pub(super) fn reject_request(
        &mut self,
        request_id: u32,
        code: &str,
        description: &str,
    ) -> Result<Vec<ServerSessionResult>, ServerSessionError> {
        self.session.reject_request(request_id, code, description)
    }
}

/// Follows the chunk stream as `rml_rtmp`'s `ChunkDeserializer` reads it,
/// keeping headers and counts but no payload.
struct ChunkGuard {
    chunk_size: usize,
    /// The bytes of a chunk header that is not complete yet.
    header: Vec<u8>,
    chunk_streams: HashMap<u32, ChunkStream>,
    message: Option<Message>,
    create_streams: usize,
    /// Payload bytes left in the current chunk.
    chunk_remaining: usize,
    #[cfg(test)]
    messages: usize,
}

impl ChunkGuard {
    fn new() -> Self {
        Self {
            chunk_size: INITIAL_CHUNK_SIZE,
            header: Vec::with_capacity(MAX_HEADER_LENGTH),
            chunk_streams: HashMap::new(),
            message: None,
            create_streams: 0,
            chunk_remaining: 0,
            #[cfg(test)]
            messages: 0,
        }
    }

    /// Takes the bytes that `ServerSession::handle_input` gets next, in order.
    /// Audio and video may exceed the length limit once `publishing`.
    ///
    /// Fails on a message that starts before the previous one is complete
    /// (`ChunkDeserializer` has one payload buffer for all chunk streams), on
    /// an over-long or possibly over-nested message, on an unusable chunk
    /// size, and on too many chunk streams or `createStream` commands. The
    /// connection must end then.
    fn check(&mut self, mut bytes: &[u8], publishing: bool) -> Result<()> {
        while let Some((&byte, rest)) = bytes.split_first() {
            if self.chunk_remaining == 0 {
                bytes = rest;
                self.header.push(byte);
                self.read_header(publishing)?;
            } else {
                let (payload, rest) = bytes.split_at(self.chunk_remaining.min(bytes.len()));
                bytes = rest;
                self.read_payload(payload)?;
            }
        }
        Ok(())
    }

    /// Starts the chunk once `header` holds all of its header.
    fn read_header(&mut self, publishing: bool) -> Result<()> {
        let format = self.header[0] >> 6;
        let (chunk_stream_id, mut end) = match (self.header[0] & 0x3f, &self.header[1..]) {
            (0, &[second, ..]) => (u32::from(second) + 64, 2),
            (1, &[second, third, ..]) => (u32::from(third) * 256 + u32::from(second) + 64, 3),
            (0 | 1, _) => return Ok(()),
            (id, _) => (u32::from(id), 1),
        };
        let mut stream = if format == 0 {
            ChunkStream::default()
        } else {
            *self
                .chunk_streams
                .get(&chunk_stream_id)
                .context("an RTMP chunk refers to a header its chunk stream never had")?
        };
        // Format 0: timestamp, length, type, message stream id. 1: no message
        // stream id. 2: timestamp only. 3: nothing.
        let message_header = [11, 7, 3, 0][usize::from(format)];
        let Some(fields) = self.header.get(end..end + message_header) else {
            return Ok(());
        };
        if format < 3 {
            stream.timestamp_field = u32::from_be_bytes([0, fields[0], fields[1], fields[2]]);
        }
        if format < 2 {
            stream.length = u32::from_be_bytes([0, fields[3], fields[4], fields[5]]);
            stream.type_id = fields[6];
        }
        end += message_header;
        if stream.timestamp_field >= EXTENDED_TIMESTAMP {
            end += 4;
        }
        if self.header.len() < end {
            return Ok(());
        }
        self.header.clear();
        self.chunk_streams.insert(chunk_stream_id, stream);
        ensure!(
            self.chunk_streams.len() <= MAX_CHUNK_STREAMS,
            "RTMP client uses more than {MAX_CHUNK_STREAMS} chunk streams"
        );
        self.start_chunk(format, chunk_stream_id, stream, publishing)
    }

    fn start_chunk(
        &mut self,
        format: u8,
        chunk_stream_id: u32,
        stream: ChunkStream,
        publishing: bool,
    ) -> Result<()> {
        let message = match &self.message {
            Some(message) => {
                ensure!(
                    format == 3 && message.chunk_stream_id == chunk_stream_id,
                    "an RTMP message starts while one is incomplete"
                );
                message
            }
            None => {
                let media = publishing && matches!(stream.type_id, AUDIO | VIDEO);
                ensure!(
                    media || stream.length <= MAX_MESSAGE_LENGTH,
                    "RTMP message of {} bytes is longer than {MAX_MESSAGE_LENGTH}",
                    stream.length
                );
                self.message.insert(Message {
                    chunk_stream_id,
                    type_id: stream.type_id,
                    length: stream.length as usize,
                    received: 0,
                    container_markers: 0,
                    head: [0; 16],
                })
            }
        };
        self.chunk_remaining = self.chunk_size.min(message.length - message.received);
        self.end_message_if_complete()
    }

    fn read_payload(&mut self, payload: &[u8]) -> Result<()> {
        let message = self
            .message
            .as_mut()
            .unwrap_or_else(|| unreachable!("chunk payload belongs to a message"));
        if !matches!(message.type_id, AUDIO | VIDEO) {
            message.container_markers += payload
                .iter()
                .filter(|byte| matches!(byte, 0x03 | 0x08 | 0x0a))
                .count();
            ensure!(
                message.container_markers <= MAX_CONTAINER_MARKERS,
                "RTMP message with more than {MAX_CONTAINER_MARKERS} AMF0 container markers"
            );
        }
        let missing = message.head.iter_mut().skip(message.received);
        missing.zip(payload).for_each(|(to, from)| *to = *from);
        message.received += payload.len();
        self.chunk_remaining -= payload.len();
        self.end_message_if_complete()
    }

    fn end_message_if_complete(&mut self) -> Result<()> {
        let Some(message) = self
            .message
            .take_if(|message| message.received == message.length)
        else {
            return Ok(());
        };
        #[cfg(test)]
        {
            self.messages += 1;
        }
        // `ServerSession` applies the new size before it reads the next chunk. A
        // message too short to hold one makes it fail. Abort (type 2) changes
        // nothing in `rml_rtmp`, so it changes nothing here.
        if message.type_id == SET_CHUNK_SIZE && message.length >= 4 {
            let size = u32::from_be_bytes([
                message.head[0],
                message.head[1],
                message.head[2],
                message.head[3],
            ]);
            if size == 0 || size > i32::MAX as u32 {
                bail!("RTMP Set Chunk Size of {size}");
            }
            self.chunk_size = size as usize;
        }
        let command = match message.type_id {
            AMF0_COMMAND => &message.head[..],
            AMF3_COMMAND => message.head.strip_prefix(&[0]).unwrap_or(&message.head),
            _ => &[],
        };
        if command.starts_with(CREATE_STREAM) {
            self.create_streams += 1;
            ensure!(
                self.create_streams <= MAX_CREATE_STREAMS,
                "RTMP client sent more than {MAX_CREATE_STREAMS} createStream commands"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use proptest::prelude::*;
    use rml_rtmp::{
        chunk_io::{ChunkDeserializer, ChunkSerializer},
        messages::MessagePayload,
        time::RtmpTimestamp,
    };

    use super::*;

    const LIMIT: usize = MAX_MESSAGE_LENGTH as usize;

    /// A chunk with a header of `format`, on a chunk stream below 64.
    fn chunk(format: u8, chunk_stream_id: u8, type_id: u8, length: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![format << 6 | chunk_stream_id];
        let mut header = vec![0, 0, 0];
        header.extend_from_slice(&length.to_be_bytes()[1..]);
        header.extend_from_slice(&[type_id, 0, 0, 0, 0]);
        bytes.extend_from_slice(&header[..[11, 7, 3, 0][usize::from(format)]]);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn payload(type_id: u8, data: Vec<u8>, timestamp: u32) -> MessagePayload {
        MessagePayload {
            timestamp: RtmpTimestamp::new(timestamp),
            type_id,
            message_stream_id: 1,
            data: Bytes::from(data),
        }
    }

    fn serialized(type_id: u8, data: Vec<u8>) -> Vec<u8> {
        ChunkSerializer::new()
            .serialize(&payload(type_id, data, 0), false, false)
            .unwrap()
            .bytes
    }

    fn verdict(bytes: &[u8], publishing: bool) -> Result<()> {
        ChunkGuard::new().check(bytes, publishing)
    }

    #[test]
    fn a_message_of_the_length_limit_is_accepted_and_a_longer_one_refused() {
        // Act / Assert
        for type_id in [AMF0_COMMAND, AUDIO, VIDEO] {
            assert!(verdict(&serialized(type_id, vec![0; LIMIT]), false).is_ok());
            assert!(verdict(&serialized(type_id, vec![0; LIMIT + 1]), false).is_err());
        }
    }

    #[test]
    fn only_audio_and_video_of_a_publish_may_exceed_the_length_limit() {
        // Act / Assert
        assert!(verdict(&serialized(AUDIO, vec![0; LIMIT + 1]), true).is_ok());
        assert!(verdict(&serialized(VIDEO, vec![0; LIMIT + 1]), true).is_ok());
        assert!(verdict(&serialized(AMF0_COMMAND, vec![0; LIMIT + 1]), true).is_err());
    }

    #[test]
    fn a_message_starting_inside_an_incomplete_one_is_refused() {
        // Arrange: 128 of 1,000 bytes on chunk stream 3, after a message on stream 4
        let start = [
            chunk(0, 4, AMF0_COMMAND, 1, &[0]),
            chunk(0, 3, AMF0_COMMAND, 1000, &[0; 128]),
        ]
        .concat();
        let interrupting = [
            chunk(0, 3, AMF0_COMMAND, 100, &[]),
            chunk(1, 3, AMF0_COMMAND, 100, &[]),
            chunk(2, 3, 0, 0, &[]),
            chunk(3, 4, 0, 0, &[]),
        ];

        // Act / Assert: only a format 3 chunk of the same chunk stream continues it
        for next in interrupting {
            assert!(
                verdict(&[start.clone(), next.clone()].concat(), false).is_err(),
                "{next:?}"
            );
        }
        let continued = [start, chunk(3, 3, 0, 0, &[0; 128])].concat();
        assert!(verdict(&continued, false).is_ok());
    }

    #[test]
    fn a_header_of_a_chunk_stream_without_a_previous_one_is_refused() {
        // Act / Assert
        for format in 1..=3 {
            assert!(verdict(&chunk(format, 3, AUDIO, 1, &[0]), false).is_err());
        }
    }

    #[test]
    fn a_connection_that_uses_too_many_chunk_streams_is_refused() {
        // Arrange: one empty message on each of the most chunk streams
        let empty = |id: usize| {
            let mut bytes = chunk(0, 0, AMF0_COMMAND, 0, &[]);
            bytes.insert(1, u8::try_from(id).unwrap());
            bytes
        };
        let most: Vec<u8> = (0..MAX_CHUNK_STREAMS).flat_map(empty).collect();
        let again = [most.clone(), empty(0)].concat();
        let one_more = [most.clone(), empty(MAX_CHUNK_STREAMS)].concat();

        // Act / Assert
        assert!(verdict(&again, false).is_ok());
        assert!(verdict(&one_more, false).is_err());
    }

    #[test]
    fn a_message_with_too_many_container_markers_is_refused_unless_it_is_media() {
        for marker in [0x03, 0x08, 0x0a] {
            // Arrange
            let most = vec![marker; MAX_CONTAINER_MARKERS];
            let too_many = vec![marker; MAX_CONTAINER_MARKERS + 1];

            // Act / Assert
            assert!(verdict(&serialized(AMF0_COMMAND, most), false).is_ok());
            assert!(verdict(&serialized(AMF0_COMMAND, too_many.clone()), false).is_err());
            assert!(verdict(&serialized(VIDEO, too_many), true).is_ok());
        }
    }

    #[test]
    fn a_set_chunk_size_changes_the_size_of_the_chunks_after_it() {
        // Arrange
        let mut serializer = ChunkSerializer::new();
        let mut bytes = serializer
            .set_max_chunk_size(1000, RtmpTimestamp::new(0))
            .unwrap()
            .bytes;
        let message = payload(AMF0_COMMAND, vec![0; 1000], 0);
        bytes.extend(serializer.serialize(&message, false, false).unwrap().bytes);
        bytes.extend(serializer.serialize(&message, false, false).unwrap().bytes);
        let mut guard = ChunkGuard::new();

        // Act
        guard.check(&bytes, false).unwrap();

        // Assert
        assert_eq!(guard.messages, 3);
    }

    #[test]
    fn a_set_chunk_size_of_zero_or_with_the_top_bit_set_is_refused() {
        // Act / Assert
        for size in [0, 0x8000_0000_u32, u32::MAX] {
            let bytes = chunk(0, 2, SET_CHUNK_SIZE, 4, &size.to_be_bytes());
            assert!(verdict(&bytes, false).is_err(), "{size}");
        }
    }

    /// The messages `ChunkDeserializer` returns for `bytes`, applying each
    /// Set Chunk Size as `ServerSession` does.
    fn deserialized_count(bytes: &[u8]) -> Result<usize> {
        let mut deserializer = ChunkDeserializer::new();
        let mut input = bytes;
        let mut count = 0;
        while let Some(message) = deserializer.get_next_message(input)? {
            input = &[];
            count += 1;
            if message.type_id == SET_CHUNK_SIZE
                && let Some(size) = message.data.first_chunk::<4>()
            {
                deserializer.set_max_chunk_size(u32::from_be_bytes(*size) as usize)?;
            }
        }
        Ok(count)
    }

    #[derive(Debug, Clone)]
    enum Sent {
        ChunkSize(u32),
        Message {
            type_id: u8,
            length: usize,
            fill: u8,
            markers: usize,
            timestamp: u32,
            droppable: bool,
        },
    }

    fn timestamp() -> impl Strategy<Value = u32> {
        prop_oneof![
            0..100_u32,
            EXTENDED_TIMESTAMP - 2..EXTENDED_TIMESTAMP + 3,
            any::<u32>(),
        ]
    }

    fn sent() -> impl Strategy<Value = Sent> {
        let length = prop_oneof![0..300_usize, Just(LIMIT - 1), Just(LIMIT)];
        let message = (
            prop_oneof![Just(AUDIO), Just(VIDEO), Just(AMF0_COMMAND), Just(18_u8)],
            length,
            any::<u8>().prop_filter("not a marker", |byte| !matches!(byte, 0x03 | 0x08 | 0x0a)),
            prop_oneof![0..4_usize, Just(MAX_CONTAINER_MARKERS)],
            timestamp(),
            any::<bool>(),
        )
            .prop_map(|(type_id, length, fill, markers, timestamp, droppable)| {
                Sent::Message {
                    type_id,
                    length,
                    fill,
                    markers,
                    timestamp,
                    droppable,
                }
            });
        prop_oneof![
            // Below 4 the serializer splits its own Set Chunk Size into format 0 chunks.
            1 => prop_oneof![4..300_u32, Just(4096), Just(i32::MAX as u32)].prop_map(Sent::ChunkSize),
            4 => message,
        ]
    }

    /// Chunks that are mostly well formed, so that both parsers get far: the
    /// payload is usually what the first or the second chunk of a message holds.
    fn loose_chunk() -> impl Strategy<Value = Vec<u8>> {
        let type_id = prop_oneof![Just(SET_CHUNK_SIZE), Just(AUDIO), Just(AMF0_COMMAND)];
        let length = prop_oneof![0..10_u32, 126..131_u32, Just(MAX_MESSAGE_LENGTH + 1)];
        (
            prop_oneof![2 => Just(0_u8), 1 => 1..4_u8],
            2..4_u8,
            type_id,
            length,
        )
            .prop_flat_map(|(format, id, type_id, length)| {
                let first = length.min(128) as usize;
                let second = (length.saturating_sub(128)).min(128) as usize;
                prop_oneof![
                    4 => Just(vec![0; first]),
                    2 => Just(vec![0; second]),
                    1 => Just(vec![0, 0, 0, 2]),
                    1 => prop::collection::vec(any::<u8>(), 0..10),
                ]
                .prop_map(move |payload| chunk(format, id, type_id, length, &payload))
            })
    }

    fn arbitrary_bytes() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            prop::collection::vec(any::<u8>(), 0..600),
            prop::collection::vec(loose_chunk(), 0..12).prop_map(|chunks| chunks.concat()),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn create_stream_commands_are_counted_however_they_arrive(
            (type_id, prefix) in prop_oneof![
                Just((AMF0_COMMAND, &[][..])),
                Just((AMF3_COMMAND, &[][..])),
                Just((AMF3_COMMAND, &[0][..])),
            ],
            count in MAX_CREATE_STREAMS - 2..MAX_CREATE_STREAMS + 3,
            chunk_size in 4..40_u32,
            cuts in prop::collection::vec(any::<prop::sample::Index>(), 0..8),
        ) {
            // Arrange
            let mut serializer = ChunkSerializer::new();
            let mut bytes = serializer
                .set_max_chunk_size(chunk_size, RtmpTimestamp::new(0))
                .unwrap()
                .bytes;
            let command = payload(type_id, [prefix, CREATE_STREAM].concat(), 0);
            for _ in 0..count {
                bytes.extend(serializer.serialize(&command, false, false).unwrap().bytes);
            }
            let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut.index(bytes.len() + 1)).collect();
            cuts.extend([0, bytes.len()]);
            cuts.sort_unstable();
            let mut guard = ChunkGuard::new();

            // Act
            let result = cuts
                .windows(2)
                .try_for_each(|cut| guard.check(&bytes[cut[0]..cut[1]], false));

            // Assert
            prop_assert_eq!(result.is_ok(), count <= MAX_CREATE_STREAMS, "{:?}", result);
        }

        #[test]
        fn messages_within_the_limits_are_accepted(messages in prop::collection::vec(sent(), 0..12)) {
            // Arrange
            let mut serializer = ChunkSerializer::new();
            let mut bytes = Vec::new();
            for sent in &messages {
                let packet = match *sent {
                    Sent::ChunkSize(size) => {
                        serializer.set_max_chunk_size(size, RtmpTimestamp::new(0))
                    }
                    Sent::Message { type_id, length, fill, markers, timestamp, droppable } => {
                        let mut data = vec![fill; length];
                        data.iter_mut().take(markers).for_each(|byte| *byte = 0x0a);
                        serializer.serialize(&payload(type_id, data, timestamp), false, droppable)
                    }
                };
                bytes.extend(packet.unwrap().bytes);
            }
            let mut guard = ChunkGuard::new();

            // Act
            let result = guard.check(&bytes, false);

            // Assert: an empty message has no chunk at all
            prop_assert!(result.is_ok(), "{result:?}");
            let chunked = messages
                .iter()
                .filter(|sent| !matches!(sent, Sent::Message { length: 0, .. }))
                .count();
            prop_assert_eq!(guard.messages, chunked);
        }

        #[test]
        fn the_verdict_does_not_depend_on_how_the_bytes_are_split(
            bytes in arbitrary_bytes(),
            cuts in prop::collection::vec(any::<prop::sample::Index>(), 0..8),
            publishing: bool,
        ) {
            // Arrange
            let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut.index(bytes.len() + 1)).collect();
            cuts.extend([0, bytes.len()]);
            cuts.sort_unstable();
            let mut guard = ChunkGuard::new();

            // Act
            let split = cuts
                .windows(2)
                .try_for_each(|cut| guard.check(&bytes[cut[0]..cut[1]], publishing));

            // Assert
            prop_assert_eq!(split.is_ok(), verdict(&bytes, publishing).is_ok());
        }

        #[test]
        fn accepted_bytes_are_read_the_same_way_by_the_deserializer(bytes in arbitrary_bytes()) {
            // Arrange
            let mut guard = ChunkGuard::new();

            // Act
            let accepted = guard.check(&bytes, false).is_ok();

            // Assert: the same messages end at the same places, so the deserializer
            // buffers nothing beyond the message the guard has in progress
            if accepted {
                let count = deserialized_count(&bytes);
                prop_assert!(count.is_ok(), "{count:?}");
                prop_assert_eq!(count.unwrap(), guard.messages);
            }
        }
    }
}
