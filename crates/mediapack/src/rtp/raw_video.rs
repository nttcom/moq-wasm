//! Uncompressed video over RTP (RFC 4175), restricted to progressive 8-bit
//! YCbCr 4:2:2, the format of an SMPTE ST 2110-20 HD stream.

use anyhow::{Context, Result, bail, ensure};
use bytes::{Bytes, BytesMut};

use crate::{
    raw_video::{RawVideoFormat, RawVideoFrame},
    rtp::{
        packet::{Header, extend_wrapping},
        reorder::{Ordered, ReorderBuffer},
        sdp::{Codec, MediaDescription},
    },
    sample::Timestamp,
};

/// The Extended Sequence Number that starts every payload (RFC 4175 §4.1).
const EXTENDED_SEQUENCE_LENGTH: usize = 2;
/// Length, F and Line No, C and Offset (RFC 4175 §4.1).
const LINE_HEADER_LENGTH: usize = 6;
/// A 4:2:2 8-bit pixel group holds two pixels as Cb, Y0, Cr, Y1 (§4.3).
const PGROUP_BYTES: usize = 4;
const PGROUP_PIXELS: usize = 2;
const CONTINUATION_BIT: u16 = 0x8000;
const FIELD_BIT: u16 = 0x8000;

/// Turns the RTP packets of one RFC 4175 stream into planar frames. The
/// stream keeps the SSRC of its first packet and ignores other SSRCs and
/// payload types. A frame is released when the packet with the marker bit
/// arrives, and only when every pixel of it arrived: a frame that lost a
/// packet, or that the stream joined partway through, is dropped.
pub struct RawVideoDepacketizer {
    format: RawVideoFormat,
    payload_type: u8,
    clock_rate: u32,
    ssrc: Option<u32>,
    reorder: ReorderBuffer,
    highest_timestamp: Option<u64>,
    first_timestamp: Option<u64>,
    frame: Option<PartialFrame>,
    dropped_frames: u64,
}

struct PartialFrame {
    timestamp: u64,
    data: BytesMut,
    pixels: usize,
    damaged: bool,
}

impl RawVideoDepacketizer {
    /// Fails when `media` is not an RFC 4175 stream this crate carries.
    pub fn new(media: &MediaDescription) -> Result<Self> {
        let Codec::RawVideo(format) = media.codec else {
            bail!("payload type {} is not 4:2:2 raw video", media.payload_type);
        };
        Ok(Self {
            format,
            payload_type: media.payload_type,
            clock_rate: media.clock_rate,
            ssrc: None,
            reorder: ReorderBuffer::new(media.clock_rate),
            highest_timestamp: None,
            first_timestamp: None,
            frame: None,
            dropped_frames: 0,
        })
    }

    pub fn format(&self) -> RawVideoFormat {
        self.format
    }

    /// Frames dropped so far because a packet of theirs was missing.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Fails when `datagram` is not a well-formed RTP packet or its payload
    /// describes pixels outside the picture.
    pub fn push(&mut self, datagram: &[u8]) -> Result<Vec<RawVideoFrame>> {
        let (header, payload) = Header::parse(datagram)?;
        if header.payload_type != self.payload_type
            || *self.ssrc.get_or_insert(header.ssrc) != header.ssrc
        {
            return Ok(Vec::new());
        }
        let mut frames = Vec::new();
        for item in self.reorder.push(header, Bytes::copy_from_slice(payload)) {
            self.handle(item, &mut frames)?;
        }
        Ok(frames)
    }

    /// Releases the packets held for reordering. A frame they leave without
    /// its marker packet is dropped.
    pub fn finish(&mut self) -> Result<Vec<RawVideoFrame>> {
        let mut frames = Vec::new();
        for item in self.reorder.finish() {
            self.handle(item, &mut frames)?;
        }
        if self.frame.take().is_some() {
            self.dropped_frames += 1;
        }
        Ok(frames)
    }

    fn handle(&mut self, item: Ordered, frames: &mut Vec<RawVideoFrame>) -> Result<()> {
        let (header, payload) = match item {
            Ordered::Lost => {
                if let Some(frame) = &mut self.frame {
                    frame.damaged = true;
                }
                return Ok(());
            }
            Ordered::Packet(header, payload) => (header, payload),
        };
        let timestamp = extend_wrapping(&mut self.highest_timestamp, header.timestamp as u64, 32);
        if self
            .frame
            .as_ref()
            .is_some_and(|frame| frame.timestamp != timestamp)
        {
            // The previous frame's marker packet never arrived.
            self.frame = None;
            self.dropped_frames += 1;
        }
        let frame_len = self.format.frame_len();
        let frame = self.frame.get_or_insert_with(|| PartialFrame {
            timestamp,
            data: BytesMut::zeroed(frame_len),
            pixels: 0,
            damaged: false,
        });
        frame.pixels += write_segments(self.format, &payload, &mut frame.data)?;
        if !header.marker {
            return Ok(());
        }
        let frame = self.frame.take().expect("the frame was inserted above");
        let total = self.format.width as usize * self.format.height as usize;
        if frame.damaged || frame.pixels != total {
            self.dropped_frames += 1;
            return Ok(());
        }
        let first = *self.first_timestamp.get_or_insert(frame.timestamp);
        frames.push(RawVideoFrame {
            format: self.format,
            pts: Timestamp::from_ticks(frame.timestamp - first, self.clock_rate),
            data: frame.data.freeze(),
        });
        Ok(())
    }
}

struct LineSegment {
    length: usize,
    line: usize,
    offset: usize,
}

/// Copies the line segments of one payload into the planar frame and returns
/// how many pixels they held.
fn write_segments(format: RawVideoFormat, payload: &[u8], frame: &mut [u8]) -> Result<usize> {
    ensure!(
        payload.len() >= EXTENDED_SEQUENCE_LENGTH,
        "RFC 4175 payload without an extended sequence number"
    );
    let mut position = EXTENDED_SEQUENCE_LENGTH;
    let mut segments = Vec::new();
    loop {
        let header = payload
            .get(position..position + LINE_HEADER_LENGTH)
            .context("RFC 4175 line header is truncated")?;
        let word = |index: usize| u16::from_be_bytes([header[index], header[index + 1]]);
        let (length, line, offset) = (word(0), word(2), word(4));
        ensure!(
            line & FIELD_BIT == 0,
            "RFC 4175 payload of an interlaced field"
        );
        segments.push(LineSegment {
            length: length as usize,
            line: line as usize,
            offset: (offset & !CONTINUATION_BIT) as usize,
        });
        position += LINE_HEADER_LENGTH;
        if offset & CONTINUATION_BIT == 0 {
            break;
        }
    }
    let (width, height) = (format.width as usize, format.height as usize);
    let chroma_width = format.chroma_width() as usize;
    let (luma, chroma) = frame.split_at_mut(width * height);
    let (cb, cr) = chroma.split_at_mut(chroma_width * height);
    let mut pixels = 0;
    for segment in segments {
        let data = payload
            .get(position..position + segment.length)
            .context("RFC 4175 line segment is truncated")?;
        position += segment.length;
        let count = segment.length / PGROUP_BYTES * PGROUP_PIXELS;
        ensure!(
            segment.length % PGROUP_BYTES == 0
                && segment.offset % PGROUP_PIXELS == 0
                && segment.line < height
                && segment.offset + count <= width,
            "RFC 4175 segment of {} bytes at line {} offset {} lies outside the {width}x{height} picture",
            segment.length,
            segment.line,
            segment.offset
        );
        let luma_start = segment.line * width + segment.offset;
        let chroma_start = segment.line * chroma_width + segment.offset / PGROUP_PIXELS;
        for (index, group) in data.as_chunks::<PGROUP_BYTES>().0.iter().enumerate() {
            cb[chroma_start + index] = group[0];
            luma[luma_start + 2 * index] = group[1];
            cr[chroma_start + index] = group[2];
            luma[luma_start + 2 * index + 1] = group[3];
        }
        pixels += count;
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtp::sdp::MediaKind;

    const PAYLOAD_TYPE: u8 = 96;
    const CLOCK_RATE: u32 = 90_000;

    fn media(format: RawVideoFormat) -> MediaDescription {
        MediaDescription {
            kind: MediaKind::Video,
            port: 5004,
            destination: None,
            payload_type: PAYLOAD_TYPE,
            clock_rate: CLOCK_RATE,
            codec: Codec::RawVideo(format),
            ssrc: None,
            rtcp_mux: false,
        }
    }

    fn frame(format: RawVideoFormat, seed: u8, pts: Timestamp) -> RawVideoFrame {
        let data: Vec<u8> = (0..format.frame_len())
            .map(|index| (index as u8).wrapping_mul(31).wrapping_add(seed))
            .collect();
        RawVideoFrame {
            format,
            pts,
            data: Bytes::from(data),
        }
    }

    /// Packs the frame as RFC 4175 payloads of at most `max_payload` bytes:
    /// each line is cut into segments that fit, and as many segments as fit
    /// share a packet.
    fn packetize(
        frame: &RawVideoFrame,
        max_payload: usize,
        sequence: &mut u16,
        timestamp: u32,
    ) -> Vec<Vec<u8>> {
        let format = frame.format;
        let (width, height) = (format.width as usize, format.height as usize);
        let chroma_width = format.chroma_width() as usize;
        let mut segments = Vec::new();
        for line in 0..height {
            let mut offset = 0;
            while offset < width {
                let room = (max_payload - EXTENDED_SEQUENCE_LENGTH - LINE_HEADER_LENGTH)
                    / PGROUP_BYTES
                    * PGROUP_PIXELS;
                let count = room.min(width - offset);
                let mut data = Vec::new();
                for pixel in (offset..offset + count).step_by(2) {
                    let chroma = line * chroma_width + pixel / 2;
                    data.extend_from_slice(&[
                        frame.cb()[chroma],
                        frame.luma()[line * width + pixel],
                        frame.cr()[chroma],
                        frame.luma()[line * width + pixel + 1],
                    ]);
                }
                segments.push((line, offset, data));
                offset += count;
            }
        }
        let mut packets = Vec::new();
        let mut pending: Vec<(usize, usize, Vec<u8>)> = Vec::new();
        let size = |pending: &[(usize, usize, Vec<u8>)]| {
            EXTENDED_SEQUENCE_LENGTH
                + pending
                    .iter()
                    .map(|(_, _, data)| LINE_HEADER_LENGTH + data.len())
                    .sum::<usize>()
        };
        let mut flush = |pending: &mut Vec<(usize, usize, Vec<u8>)>, marker: bool| {
            let mut payload = vec![0, 0];
            for (index, (line, offset, data)) in pending.iter().enumerate() {
                let continuation = if index + 1 < pending.len() {
                    CONTINUATION_BIT
                } else {
                    0
                };
                payload.extend_from_slice(&(data.len() as u16).to_be_bytes());
                payload.extend_from_slice(&(*line as u16).to_be_bytes());
                payload.extend_from_slice(&(*offset as u16 | continuation).to_be_bytes());
            }
            for (_, _, data) in pending.iter() {
                payload.extend_from_slice(data);
            }
            let header = Header {
                marker,
                payload_type: PAYLOAD_TYPE,
                sequence_number: *sequence,
                timestamp,
                ssrc: 7,
            };
            *sequence = sequence.wrapping_add(1);
            pending.clear();
            header.encode(&payload).to_vec()
        };
        let count = segments.len();
        for (index, segment) in segments.into_iter().enumerate() {
            let mut grown = pending.clone();
            grown.push(segment.clone());
            if !pending.is_empty() && size(&grown) > max_payload {
                packets.push(flush(&mut pending, false));
            }
            pending.push(segment);
            if index + 1 == count {
                packets.push(flush(&mut pending, true));
            }
        }
        packets
    }

    fn depacketize(
        depacketizer: &mut RawVideoDepacketizer,
        packets: &[Vec<u8>],
    ) -> Vec<RawVideoFrame> {
        packets
            .iter()
            .flat_map(|packet| depacketizer.push(packet).unwrap())
            .collect()
    }

    #[test]
    fn reassembles_frames_split_over_packets() {
        // Arrange
        let format = RawVideoFormat::new(64, 8).unwrap();
        let mut depacketizer = RawVideoDepacketizer::new(&media(format)).unwrap();
        let first = frame(format, 1, Timestamp::ZERO);
        let second = frame(format, 2, Timestamp::from_micros(33_333));
        let mut sequence = 100;
        let mut packets = packetize(&first, 100, &mut sequence, 1_000);
        packets.extend(packetize(&second, 100, &mut sequence, 4_000));

        // Act
        let frames = depacketize(&mut depacketizer, &packets);

        // Assert
        assert_eq!(frames, vec![first, second]);
    }

    #[test]
    fn drops_the_frame_that_lost_a_packet_and_keeps_the_next() {
        // Arrange
        let format = RawVideoFormat::new(64, 8).unwrap();
        let mut depacketizer = RawVideoDepacketizer::new(&media(format)).unwrap();
        let mut sequence = 0;
        let mut first = packetize(&frame(format, 1, Timestamp::ZERO), 100, &mut sequence, 0);
        first.remove(3);
        let second = frame(format, 2, Timestamp::from_micros(33_333));
        let mut packets = first;
        packets.extend(packetize(&second, 100, &mut sequence, 3_000));

        // Act
        let mut frames = depacketize(&mut depacketizer, &packets);
        frames.extend(depacketizer.finish().unwrap());

        // Assert
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, second.data);
        assert_eq!(depacketizer.dropped_frames(), 1);
    }

    #[test]
    fn drops_a_frame_joined_partway_through() {
        // Arrange
        let format = RawVideoFormat::new(64, 8).unwrap();
        let mut depacketizer = RawVideoDepacketizer::new(&media(format)).unwrap();
        let mut sequence = 0;
        let packets = packetize(&frame(format, 1, Timestamp::ZERO), 100, &mut sequence, 0);

        // Act
        let frames = depacketize(&mut depacketizer, &packets[2..]);

        // Assert
        assert!(frames.is_empty());
        assert_eq!(depacketizer.dropped_frames(), 1);
    }

    #[test]
    fn rejects_a_segment_outside_the_picture() {
        // Arrange
        let format = RawVideoFormat::new(4, 2).unwrap();
        let mut depacketizer = RawVideoDepacketizer::new(&media(format)).unwrap();
        let mut payload = vec![0, 0];
        payload.extend_from_slice(&8u16.to_be_bytes());
        payload.extend_from_slice(&2u16.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.extend_from_slice(&[0; 8]);
        let packet = Header {
            marker: true,
            payload_type: PAYLOAD_TYPE,
            sequence_number: 0,
            timestamp: 0,
            ssrc: 1,
        }
        .encode(&payload);

        // Act / Assert: line 2 of a 2-line picture
        assert!(depacketizer.push(&packet).is_err());
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        fn format() -> impl Strategy<Value = RawVideoFormat> {
            (1u32..=24, 1u32..=6).prop_map(|(half_width, height)| {
                RawVideoFormat::new(half_width * 2, height).unwrap()
            })
        }

        proptest! {
            /// Any cut of the lines into segments and packets, any starting
            /// sequence number and timestamp, near their wraps included,
            /// gives the frames back.
            #[test]
            fn depacketizing_packetized_frames_gives_them_back(
                format in format(),
                max_payload in prop_oneof![Just(14usize), 14usize..64, 64usize..400],
                start_sequence in prop_oneof![Just(u16::MAX - 2), any::<u16>()],
                start_timestamp in prop_oneof![Just(u32::MAX - 1_000), any::<u32>()],
                seeds in prop::collection::vec(any::<u8>(), 1..5),
            ) {
                // Arrange
                let mut depacketizer = RawVideoDepacketizer::new(&media(format)).unwrap();
                let mut sequence = start_sequence;
                let mut packets = Vec::new();
                let mut expected = Vec::new();
                for (index, seed) in seeds.iter().enumerate() {
                    let ticks = index as u32 * 3_000;
                    let frame = frame(format, *seed, Timestamp::from_ticks(ticks as u64, CLOCK_RATE));
                    packets.extend(packetize(&frame, max_payload, &mut sequence, start_timestamp.wrapping_add(ticks)));
                    expected.push(frame);
                }

                // Act
                let frames = depacketize(&mut depacketizer, &packets);

                // Assert
                prop_assert_eq!(frames, expected);
            }
        }
    }
}
