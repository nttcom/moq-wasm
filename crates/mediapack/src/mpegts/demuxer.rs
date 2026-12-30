use std::collections::HashMap;

use anyhow::Result;
use bytes::BytesMut;

use crate::{
    aac::{AdtsReader, AudioSpecificConfig},
    h264::ParameterSetTracker,
    mpegts::parser::{
        CLOCK_RATE, ElementaryStream, PAT_PID, PacketReader, STREAM_TYPE_AAC_ADTS,
        STREAM_TYPE_H264, TsPacket, parse_packet, parse_pat_pmt_pid, parse_pes_header, parse_pmt,
        parse_section_body,
    },
    sample::{
        AudioConfig, AudioSample, MediaEvent, StreamSet, Timestamp, VideoConfig, VideoSample,
    },
};

/// The bytes all streams together may hold in incomplete PES packets. A PES
/// packet ends only when the next one starts, so a sender that never starts
/// one would otherwise grow memory without end. One bound covers all streams
/// because repeated PMTs can register thousands of them.
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

/// The bytes of one audio PES packet: 64 KiB of payload after the longest PES
/// header (9 + 255 bytes). Only video may leave PES_packet_length unbounded
/// (ISO 13818-1 §2.4.3.7), and one packet of tiny ADTS frames expands many times
/// over in memory.
const MAX_AUDIO_PES_BYTES: usize = 64 * 1024 + 264;

#[derive(Default)]
pub struct Demuxer {
    packets: PacketReader,
    pmt_pid: Option<u16>,
    sections: HashMap<u16, BytesMut>,
    streams: HashMap<u16, PesStream>,
    pending_bytes: usize,
    video: VideoTrack,
    audio: AudioTrack,
    announced_streams: Option<StreamSet>,
    timestamps: TimestampExtender,
    discontinuities: u64,
}

struct PesStream {
    kind: StreamKind,
    pending: BytesMut,
    adts: AdtsReader,
    continuity: Option<u8>,
    corrupt: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamKind {
    H264,
    AacAdts,
}

#[derive(Default)]
struct VideoTrack {
    parameter_sets: ParameterSetTracker,
    last_pts: Timestamp,
    awaiting_keyframe: bool,
}

#[derive(Default)]
struct AudioTrack {
    config: Option<AudioSpecificConfig>,
    /// Where the frame after the last one emitted starts. A PES packet may
    /// omit its PTS, which ISO 13818-1 §2.7.4 requires only every 0.7 s.
    next_pts: Timestamp,
}

impl Demuxer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, data: &[u8]) -> Result<Vec<MediaEvent>> {
        let mut events = Vec::new();
        for packet in self.packets.push(data) {
            let packet = parse_packet(&packet)?;
            if packet.transport_error {
                continue;
            }
            self.handle_packet(&packet, &mut events)?;
        }
        Ok(events)
    }

    /// How many times a continuity counter showed packets had gone missing.
    pub fn discontinuities(&self) -> u64 {
        self.discontinuities
    }

    pub fn finish(&mut self) -> Result<Vec<MediaEvent>> {
        let mut events = Vec::new();
        let mut pids: Vec<u16> = self.streams.keys().copied().collect();
        pids.sort_unstable();
        for pid in pids {
            self.flush_pes(pid, &mut events)?;
        }
        Ok(events)
    }

    fn handle_packet(&mut self, packet: &TsPacket, events: &mut Vec<MediaEvent>) -> Result<()> {
        if packet.pid == PAT_PID || Some(packet.pid) == self.pmt_pid {
            return self.handle_section_packet(packet, events);
        }
        let Some(stream) = self.streams.get_mut(&packet.pid) else {
            return Ok(());
        };
        // Until its first PES start a stream has no continuity counter, and its
        // packets are the tail of a PES packet that began before the join.
        if packet.payload.is_empty() || (stream.continuity.is_none() && !packet.payload_unit_start)
        {
            return Ok(());
        }
        match continuity_of(packet, stream.continuity) {
            Continuity::Duplicate => return Ok(()),
            Continuity::Broken => {
                stream.corrupt = true;
                self.discontinuities += 1;
            }
            Continuity::Intact => {}
        }
        stream.continuity = Some(packet.continuity_counter);
        if packet.payload_unit_start {
            self.flush_pes(packet.pid, events)?;
        }
        if let Some(stream) = self.streams.get_mut(&packet.pid) {
            anyhow::ensure!(
                stream.kind != StreamKind::AacAdts
                    || stream.pending.len() + packet.payload.len() <= MAX_AUDIO_PES_BYTES,
                "an audio PES packet exceeds {MAX_AUDIO_PES_BYTES} bytes"
            );
            anyhow::ensure!(
                self.pending_bytes + packet.payload.len() <= MAX_PENDING_BYTES,
                "incomplete PES packets exceed {MAX_PENDING_BYTES} bytes"
            );
            self.pending_bytes += packet.payload.len();
            stream.pending.extend_from_slice(packet.payload);
        }
        Ok(())
    }

    fn handle_section_packet(
        &mut self,
        packet: &TsPacket,
        events: &mut Vec<MediaEvent>,
    ) -> Result<()> {
        let buffer = self.sections.entry(packet.pid).or_default();
        if packet.payload_unit_start {
            buffer.clear();
            let Some((pointer, rest)) = packet.payload.split_first() else {
                return Ok(());
            };
            buffer.extend_from_slice(rest.get(*pointer as usize..).unwrap_or_default());
        } else {
            buffer.extend_from_slice(packet.payload);
        }
        let Some(body) = parse_section_body(buffer)? else {
            return Ok(());
        };
        if packet.pid == PAT_PID {
            self.pmt_pid = parse_pat_pmt_pid(body);
        } else {
            let streams = parse_pmt(body)?;
            self.register_streams(&streams, events);
        }
        self.sections.remove(&packet.pid);
        Ok(())
    }

    fn register_streams(&mut self, streams: &[ElementaryStream], events: &mut Vec<MediaEvent>) {
        let mut stream_set = StreamSet::default();
        let mut previous = std::mem::take(&mut self.streams);
        for stream in streams {
            let kind = match stream.stream_type {
                STREAM_TYPE_H264 => {
                    stream_set.has_video = true;
                    StreamKind::H264
                }
                STREAM_TYPE_AAC_ADTS => {
                    stream_set.has_audio = true;
                    StreamKind::AacAdts
                }
                _ => continue,
            };
            let pes_stream = match previous.remove(&stream.pid) {
                Some(kept) if kept.kind == kind => kept,
                remapped => {
                    self.pending_bytes -= remapped.map_or(0, |stream| stream.pending.len());
                    PesStream {
                        continuity: None,
                        corrupt: false,
                        kind,
                        pending: BytesMut::new(),
                        adts: AdtsReader::new(),
                    }
                }
            };
            self.streams.insert(stream.pid, pes_stream);
        }
        for dropped in previous.values() {
            self.pending_bytes -= dropped.pending.len();
        }
        if !self.streams.is_empty() && self.announced_streams != Some(stream_set) {
            self.announced_streams = Some(stream_set);
            events.push(MediaEvent::Streams(stream_set));
        }
    }

    fn flush_pes(&mut self, pid: u16, events: &mut Vec<MediaEvent>) -> Result<()> {
        let Some(stream) = self.streams.get_mut(&pid) else {
            return Ok(());
        };
        let pes = std::mem::take(&mut stream.pending);
        self.pending_bytes -= pes.len();
        if std::mem::take(&mut stream.corrupt) {
            match stream.kind {
                StreamKind::H264 => self.video.awaiting_keyframe = true,
                StreamKind::AacAdts => stream.adts = AdtsReader::new(),
            }
            return Ok(());
        }
        let Some(header) = parse_pes_header(&pes)? else {
            return Ok(());
        };
        let payload = &pes[header.header_length..];
        let dts = header
            .dts
            .map(|ticks| Timestamp::from_ticks(self.timestamps.extend(ticks), CLOCK_RATE));
        let pts = header
            .pts
            .map(|ticks| Timestamp::from_ticks(self.timestamps.extend(ticks), CLOCK_RATE));
        match stream.kind {
            StreamKind::H264 => emit_video(&mut self.video, payload, pts, dts, events),
            StreamKind::AacAdts => {
                emit_audio(&mut stream.adts, &mut self.audio, payload, pts, events)
            }
        }
    }
}

/// PTS and DTS are 33-bit counts of the program's 90 kHz clock, which wraps
/// every 2^33 ticks (ISO 13818-1 §2.4.3.7). Every PID runs on that one clock,
/// so one reference serves them all: each timestamp is extended to the value
/// nearest the last one, which holds while consecutive timestamps of the
/// program lie less than half a wrap (about 13 h) apart. When the first
/// timestamp read is past the wrap, a later one from before it would be
/// negative, so it is returned unextended.
#[derive(Default)]
struct TimestampExtender {
    last: Option<u64>,
}

impl TimestampExtender {
    const WRAP: u64 = 1 << 33;

    fn extend(&mut self, ticks: u64) -> u64 {
        let extended = match self.last {
            None => ticks,
            Some(last) => {
                let candidate = last - last % Self::WRAP + ticks;
                if candidate > last + Self::WRAP / 2 && candidate >= Self::WRAP {
                    candidate - Self::WRAP
                } else if candidate + Self::WRAP / 2 < last {
                    candidate + Self::WRAP
                } else {
                    candidate
                }
            }
        };
        self.last = Some(extended);
        extended
    }
}

enum Continuity {
    Intact,
    Duplicate,
    Broken,
}

/// ISO 13818-1 §2.4.3.3: the counter advances by one per packet with a
/// payload, a repeated value is a duplicate packet, and the discontinuity
/// indicator announces a legitimate jump.
fn continuity_of(packet: &TsPacket, last: Option<u8>) -> Continuity {
    let Some(last) = last else {
        return Continuity::Intact;
    };
    if packet.continuity_counter == last {
        return Continuity::Duplicate;
    }
    if packet.discontinuity || packet.continuity_counter == (last + 1) & 0x0F {
        return Continuity::Intact;
    }
    Continuity::Broken
}

fn emit_video(
    video: &mut VideoTrack,
    payload: &[u8],
    pts: Option<Timestamp>,
    dts: Option<Timestamp>,
    events: &mut Vec<MediaEvent>,
) -> Result<()> {
    let Some(unit) = video.parameter_sets.track(payload)? else {
        return Ok(());
    };
    if let Some(config) = unit.config_changed {
        events.push(MediaEvent::VideoConfig(VideoConfig::Avc(config)));
    }
    if video.awaiting_keyframe && !unit.is_keyframe {
        return Ok(());
    }
    video.awaiting_keyframe = false;
    let pts = pts.unwrap_or(video.last_pts);
    video.last_pts = pts;
    events.push(MediaEvent::Video(VideoSample {
        data: unit.data,
        is_keyframe: unit.is_keyframe,
        pts,
        dts: dts.unwrap_or(pts),
    }));
    Ok(())
}

fn emit_audio(
    adts: &mut AdtsReader,
    audio: &mut AudioTrack,
    payload: &[u8],
    pts: Option<Timestamp>,
    events: &mut Vec<MediaEvent>,
) -> Result<()> {
    let mut pts = pts.unwrap_or(audio.next_pts);
    for frame in adts.push(payload)? {
        if audio.config.as_ref() != Some(&frame.config) {
            events.push(MediaEvent::AudioConfig(AudioConfig::Aac(
                frame.config.clone(),
            )));
            audio.config = Some(frame.config.clone());
        }
        events.push(MediaEvent::Audio(AudioSample {
            data: frame.data,
            pts,
            audio_level: None,
        }));
        pts = pts.saturating_add(frame.config.frame_duration());
    }
    audio.next_pts = pts;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        h264::{
            annexb::{nal_units, with_start_codes},
            nal::{SPS, nal_unit_type},
        },
        mpegts::parser::PACKET_SIZE,
        test_support::{
            FIXTURE_PPS, FIXTURE_SPS, FIXTURE_TS, IDR_SLICE, NON_IDR_SLICE, TsStreamBuilder,
            adts_frame, audio_samples, count_events, delta_frame_annexb, keyframe_annexb, mono_48k,
            pat_section, pes_packet, pmt_section, video_samples,
        },
    };
    use bytes::Bytes;

    const VIDEO_PID: u16 = 0x100;
    const AUDIO_PID: u16 = 0x101;

    fn program_tables() -> TsStreamBuilder {
        let mut stream = TsStreamBuilder::default();
        stream.push(PAT_PID, &pat_section(0x1000));
        stream.push(
            0x1000,
            &pmt_section(&[
                (VIDEO_PID, STREAM_TYPE_H264),
                (AUDIO_PID, STREAM_TYPE_AAC_ADTS),
            ]),
        );
        stream
    }

    fn hand_built_stream() -> TsStreamBuilder {
        let mut stream = program_tables();
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 90_000, Some(86_400), &keyframe_annexb()),
        );
        let mut audio = adts_frame(&[1, 2, 3]);
        audio.extend(adts_frame(&[4, 5, 6]));
        stream.push(AUDIO_PID, &pes_packet(0xC0, 90_000, None, &audio));
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 93_000, None, &delta_frame_annexb()),
        );
        stream
    }

    fn long_keyframe_annexb() -> Bytes {
        let filler = [&[0x0C][..], &[0xFF; 400]].concat();
        with_start_codes([&FIXTURE_SPS[..], &FIXTURE_PPS, &IDR_SLICE, &filler])
    }

    fn demux_all(stream: &[u8]) -> (Demuxer, Vec<MediaEvent>) {
        let mut demuxer = Demuxer::new();
        let mut events = demuxer.push(stream).unwrap();
        events.extend(demuxer.finish().unwrap());
        (demuxer, events)
    }

    #[test]
    fn a_pmt_repeated_in_a_later_push_reports_no_streams_again() {
        // Arrange
        let stream = hand_built_stream().build();
        let mut demuxer = Demuxer::new();
        demuxer.push(&stream).unwrap();

        // Act
        let events = demuxer.push(&stream).unwrap();

        // Assert
        assert_eq!(
            count_events(&events, |event| matches!(event, MediaEvent::Streams(_))),
            0
        );
    }

    #[test]
    fn timestamps_keep_rising_across_the_33_bit_wrap() {
        // Arrange: the second frame is presented 0.2 s after the first, past the wrap
        let before_wrap = (1 << 33) - 9_000;
        let mut stream = program_tables();
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, before_wrap, None, &keyframe_annexb()),
        );
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 9_000, None, &delta_frame_annexb()),
        );

        // Act
        let (_, events) = demux_all(&stream.build());

        // Assert
        let video = video_samples(&events);
        assert_eq!(video[0].pts, Timestamp::from_ticks(before_wrap, CLOCK_RATE));
        assert_eq!(
            video[1].pts,
            Timestamp::from_ticks(1 << 33 | 9_000, CLOCK_RATE)
        );
    }

    #[test]
    fn demuxes_hand_built_program() {
        // Arrange
        let stream = hand_built_stream().build();

        // Act
        let (_, events) = demux_all(&stream);

        // Assert
        assert_eq!(
            events[0],
            MediaEvent::Streams(StreamSet {
                has_video: true,
                has_audio: true
            })
        );
        let MediaEvent::VideoConfig(VideoConfig::Avc(config)) = &events[1] else {
            panic!("expected video config, got {:?}", events[1]);
        };
        assert_eq!(config.codec_string(), "avc1.42D00B");
        assert_eq!(config.sequence_parameter_set().unwrap().width, 160);
        assert!(events.contains(&MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k()))));

        let video = video_samples(&events);
        assert_eq!(video.len(), 2);
        assert!(video[0].is_keyframe);
        assert_eq!(video[0].data, keyframe_annexb());
        assert_eq!(video[0].pts, Timestamp::from_micros(1_000_000));
        assert_eq!(video[0].dts, Timestamp::from_micros(960_000));
        assert!(!video[1].is_keyframe);
        assert_eq!(video[1].data, delta_frame_annexb());
        assert_eq!(video[1].dts, video[1].pts);

        let audio = audio_samples(&events);
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].data.as_ref(), [1, 2, 3]);
        assert_eq!(audio[0].pts, Timestamp::from_micros(1_000_000));
        assert_eq!(audio[1].pts, Timestamp::from_micros(1_021_333));
    }

    #[test]
    fn an_audio_pes_packet_without_a_pts_starts_after_the_frames_before_it() {
        // Arrange
        let mut stream = program_tables();
        let mut audio = adts_frame(&[1, 2, 3]);
        audio.extend(adts_frame(&[4, 5, 6]));
        stream.push(AUDIO_PID, &pes_packet(0xC0, 90_000, None, &audio));
        let without_pts = [
            &[0, 0, 1, 0xC0, 0, 0, 0x80, 0x00, 0x00][..],
            &adts_frame(&[7, 8, 9]),
        ];
        stream.push(AUDIO_PID, &without_pts.concat());

        // Act
        let (_, events) = demux_all(&stream.build());

        // Assert: two 1024-sample frames at 48 kHz after 1 s
        let audio = audio_samples(&events);
        assert_eq!(audio.len(), 3);
        assert_eq!(audio[2].data.as_ref(), [7, 8, 9]);
        assert_eq!(audio[2].pts, Timestamp::from_micros(1_042_666));
    }

    #[test]
    fn prepends_known_parameter_sets_to_bare_keyframes() {
        // Arrange
        let mut stream = hand_built_stream();
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 96_000, None, &with_start_codes([&IDR_SLICE[..]])),
        );

        // Act
        let (_, events) = demux_all(&stream.build());

        // Assert
        let video = video_samples(&events);
        assert_eq!(video.len(), 3);
        assert!(video[2].is_keyframe);
        assert_eq!(video[2].data, keyframe_annexb());
    }

    #[test]
    fn ignores_pes_data_before_program_map() {
        // Arrange
        let orphan = TsStreamBuilder::default()
            .push(
                VIDEO_PID,
                &pes_packet(0xE0, 1, None, &with_start_codes([&NON_IDR_SLICE[..]])),
            )
            .build();
        let mut demuxer = Demuxer::new();

        // Act
        let events = demuxer.push(&orphan).unwrap();

        // Assert
        assert!(events.is_empty());
    }

    #[test]
    fn drops_the_stream_of_a_pid_a_newer_program_map_no_longer_lists() {
        // Arrange
        let mut stream = hand_built_stream();
        stream.push(0x1000, &pmt_section(&[(VIDEO_PID, STREAM_TYPE_H264)]));
        stream.push(
            AUDIO_PID,
            &pes_packet(0xC0, 96_000, None, &adts_frame(&[7, 8, 9])),
        );

        // Act
        let (demuxer, events) = demux_all(&stream.build());

        // Assert: the audio PES pending at the new PMT is dropped with its stream
        assert!(audio_samples(&events).is_empty());
        assert_eq!(demuxer.streams.keys().collect::<Vec<_>>(), [&VIDEO_PID]);
        assert_eq!(demuxer.pending_bytes, 0);
    }

    #[test]
    fn reads_a_pid_a_newer_program_map_remaps_as_its_new_stream_type() {
        // Arrange
        let mut stream = hand_built_stream();
        stream.push(0x1000, &pmt_section(&[(VIDEO_PID, STREAM_TYPE_AAC_ADTS)]));
        stream.push(
            VIDEO_PID,
            &pes_packet(0xC0, 96_000, None, &adts_frame(&[7, 8, 9])),
        );

        // Act
        let (_, events) = demux_all(&stream.build());

        // Assert
        let audio = audio_samples(&events);
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].data.as_ref(), [7, 8, 9]);
    }

    fn program_with_two_keyframes() -> TsStreamBuilder {
        let mut stream = TsStreamBuilder::default();
        stream.push(PAT_PID, &pat_section(0x1000));
        stream.push(0x1000, &pmt_section(&[(VIDEO_PID, STREAM_TYPE_H264)]));
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 90_000, None, &long_keyframe_annexb()),
        );
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 93_000, None, &delta_frame_annexb()),
        );
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 96_000, None, &long_keyframe_annexb()),
        );
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 99_000, None, &delta_frame_annexb()),
        );
        stream
    }

    #[test]
    fn drops_the_frame_cut_by_a_lost_packet_and_the_frames_predicted_from_it() {
        // Arrange: the second packet of the first keyframe never arrives
        let stream = program_with_two_keyframes();
        assert!(stream.packet_count() >= 8);
        let cut = stream.without_packet(3);

        // Act
        let (demuxer, events) = demux_all(&cut);

        // Assert
        let video = video_samples(&events);
        assert_eq!(video.len(), 2);
        assert!(video[0].is_keyframe);
        assert_eq!(video[0].pts, Timestamp::from_micros(1_066_666));
        assert!(!video[1].is_keyframe);
        assert_eq!(demuxer.discontinuities(), 1);
    }

    #[test]
    fn rejects_pes_data_that_outgrows_the_pending_limit_across_streams() {
        // Arrange
        let over_half = vec![0u8; MAX_PENDING_BYTES / 2 + 1];
        let stream = TsStreamBuilder::default()
            .push(PAT_PID, &pat_section(0x1000))
            .push(
                0x1000,
                &pmt_section(&[(VIDEO_PID, STREAM_TYPE_H264), (AUDIO_PID, STREAM_TYPE_H264)]),
            )
            .push(VIDEO_PID, &over_half)
            .push(AUDIO_PID, &over_half)
            .build();

        // Act
        let error = Demuxer::new().push(&stream).unwrap_err().to_string();

        // Assert
        assert!(error.contains("incomplete PES packets"), "{error}");
    }

    #[test]
    fn rejects_an_audio_pes_packet_over_64_kib() {
        // Arrange
        let audio = pes_packet(0xC0, 90_000, None, &vec![0; 100 * 1024]);
        let stream = program_tables().push(AUDIO_PID, &audio).build();

        // Act
        let result = Demuxer::new().push(&stream);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn takes_a_1_mib_video_pes_packet() {
        // Arrange
        let filler = [&[0x0C][..], &vec![0xFF; 1024 * 1024]].concat();
        let keyframe = with_start_codes([&FIXTURE_SPS[..], &FIXTURE_PPS, &IDR_SLICE, &filler]);
        let stream = program_tables()
            .push(VIDEO_PID, &pes_packet(0xE0, 90_000, None, &keyframe))
            .build();

        // Act
        let (_, events) = demux_all(&stream);

        // Assert
        assert_eq!(video_samples(&events).len(), 1);
    }

    #[test]
    fn ignores_a_duplicated_packet() {
        // Arrange
        let stream = program_with_two_keyframes();
        let repeated = stream.with_packet_repeated(2);

        // Act
        let (demuxer, events) = demux_all(&repeated);

        // Assert
        assert_eq!(video_samples(&events).len(), 4);
        assert_eq!(demuxer.discontinuities(), 0);
    }

    #[test]
    fn joins_a_stream_in_the_middle_of_a_pes_packet() {
        // Arrange: SDT, PAT, PMT, then the first video PES without its first packet
        let joined = [
            &FIXTURE_TS[..3 * PACKET_SIZE],
            &FIXTURE_TS[4 * PACKET_SIZE..],
        ]
        .concat();
        let (_, whole) = demux_all(FIXTURE_TS);

        // Act
        let (demuxer, events) = demux_all(&joined);

        // Assert
        assert_eq!(video_samples(&events), video_samples(&whole)[1..]);
        assert_eq!(audio_samples(&events), audio_samples(&whole));
        assert_eq!(demuxer.discontinuities(), 0);
    }

    #[test]
    fn a_loss_before_the_first_pes_start_leaves_the_first_pes_packet_intact() {
        // Arrange: of the keyframe's three packets, only the middle one arrives
        let mut stream = program_tables();
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 90_000, None, &long_keyframe_annexb()),
        );
        stream.push(
            VIDEO_PID,
            &pes_packet(0xE0, 93_000, None, &delta_frame_annexb()),
        );
        let mut joined = stream.build();
        joined.drain(4 * PACKET_SIZE..5 * PACKET_SIZE);
        joined.drain(2 * PACKET_SIZE..3 * PACKET_SIZE);

        // Act
        let (demuxer, events) = demux_all(&joined);

        // Assert
        let video = video_samples(&events);
        assert_eq!(video.len(), 1);
        assert_eq!(video[0].data, delta_frame_annexb());
        assert_eq!(demuxer.discontinuities(), 0);
    }

    #[test]
    fn demuxes_ffmpeg_generated_transport_stream_in_chunks() {
        // Arrange
        let mut demuxer = Demuxer::new();
        let mut events = Vec::new();

        // Act
        for chunk in FIXTURE_TS.chunks(PACKET_SIZE * 3 + 17) {
            events.extend(demuxer.push(chunk).unwrap());
        }
        events.extend(demuxer.finish().unwrap());

        // Assert
        let video = video_samples(&events);
        let audio = audio_samples(&events);
        assert_eq!(video.len(), 9);
        assert_eq!(video.iter().filter(|sample| sample.is_keyframe).count(), 2);
        assert_eq!(audio.len(), 30);
        assert_eq!(
            count_events(&events, |event| matches!(event, MediaEvent::VideoConfig(_))),
            1
        );
        assert_eq!(video[0].pts, Timestamp::from_ticks(127_920, CLOCK_RATE));
        assert!(video.windows(2).all(|pair| pair[0].dts < pair[1].dts));
        assert!(audio.windows(2).all(|pair| pair[0].pts < pair[1].pts));
        assert!(
            video
                .iter()
                .all(|sample| sample.data.starts_with(&[0, 0, 0, 1]))
        );
        assert!(
            video.iter().filter(|s| s.is_keyframe).all(|sample| {
                nal_units(&sample.data).any(|nal| nal_unit_type(nal) == Some(SPS))
            })
        );
    }

    mod properties {
        use std::collections::HashSet;

        use proptest::{collection::vec, prelude::*};

        use super::{AUDIO_PID, Demuxer, PACKET_SIZE, VIDEO_PID, program_tables};
        use crate::test_support::{FIXTURE_TS, audio_samples, cuts, push_in_chunks, video_samples};

        fn pes_packet() -> impl Strategy<Value = Vec<u8>> {
            (
                prop_oneof![Just(0x00_u8), Just(0x40), Just(0x80), Just(0xC0)],
                0..=12_u8,
                vec(any::<u8>(), 0..24),
            )
                .prop_map(|(flags, header_data_length, rest)| {
                    let mut pes = vec![0, 0, 1, 0xE0, 0, 0, 0x80, flags, header_data_length];
                    pes.extend(rest);
                    pes
                })
        }

        fn demux(stream: &[u8], cuts: &[proptest::sample::Index]) -> Vec<crate::MediaEvent> {
            let mut demuxer = Demuxer::new();
            let mut events = push_in_chunks(stream, cuts, |chunk| demuxer.push(chunk)).unwrap();
            events.extend(demuxer.finish().unwrap());
            events
        }

        /// The packets of `packets` from the first PES start of their PID on.
        fn from_first_pes_starts(packets: &[u8]) -> Vec<u8> {
            let mut started = HashSet::new();
            packets
                .chunks(PACKET_SIZE)
                .filter(|packet| {
                    let pid = u16::from_be_bytes([packet[1] & 0x1F, packet[2]]);
                    if packet[1] & 0x40 != 0 {
                        started.insert(pid);
                    }
                    started.contains(&pid)
                })
                .flatten()
                .copied()
                .collect()
        }

        proptest! {
            #[test]
            fn the_events_do_not_depend_on_how_the_input_is_chunked(cuts in cuts()) {
                // Arrange
                let whole = demux(FIXTURE_TS, &[]);

                // Act
                let chunked = demux(FIXTURE_TS, &cuts);

                // Assert
                prop_assert_eq!(chunked, whole);
            }

            #[test]
            fn a_stream_joined_at_any_packet_starts_at_each_streams_next_pes_packet(
                join in any::<proptest::sample::Index>(),
                cuts in cuts(),
            ) {
                // Arrange: the fixture's SDT, PAT and PMT, then its packets from `join` on
                let (tables, packets) = FIXTURE_TS.split_at(3 * PACKET_SIZE);
                let join = join.index(packets.len() / PACKET_SIZE + 1);
                let tail = &packets[join * PACKET_SIZE..];
                let whole = demux(FIXTURE_TS, &[]);
                let complete = demux(&[tables, &from_first_pes_starts(tail)].concat(), &[]);

                // Act
                let joined = demux(&[tables, tail].concat(), &cuts);

                // Assert
                prop_assert_eq!(&joined, &complete);
                prop_assert!(video_samples(&whole).ends_with(&video_samples(&joined)));
                prop_assert!(audio_samples(&whole).ends_with(&audio_samples(&joined)));
            }

            #[test]
            fn a_malformed_pes_packet_is_an_error_not_a_panic(
                packets in vec((any::<bool>(), pes_packet()), 1..8),
            ) {
                // Arrange
                let mut stream = program_tables();
                for (is_audio, pes) in &packets {
                    stream.push(if *is_audio { AUDIO_PID } else { VIDEO_PID }, pes);
                }
                let mut demuxer = Demuxer::new();

                // Act / Assert
                let _ = demuxer.push(&stream.build()).and_then(|_| demuxer.finish());
            }
        }
    }
}
