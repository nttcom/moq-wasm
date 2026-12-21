use std::{
    collections::{BTreeMap, BTreeSet},
    mem,
};

use anyhow::{Result, ensure};
use bytes::Bytes;

use crate::{
    aac::AudioSpecificConfig,
    h264::{AvcDecoderConfigurationRecord, ParameterSetTracker, annexb::with_start_codes},
    rtp::{
        aac, h264,
        packet::{Header, extend_wrapping},
        reorder::{Ordered, ReorderBuffer},
        rtcp::{self, ReceivedSenderReport},
        sdp::{Codec, OPUS_CLOCK_RATE, SessionDescription},
    },
    sample::{
        AudioConfig, AudioSample, MediaEvent, StreamSet, Timestamp, VideoConfig, VideoSample,
    },
};

/// Turns the RTP datagrams of a session into media events. The session
/// description names the streams; a datagram whose payload type it does not
/// list is ignored. Each stream keeps the SSRC of its first packet. A sender
/// that restarts picks a new SSRC, sequence numbers and timestamps, which
/// cannot be ordered against the old ones, so `push_arrived` drops its
/// packets. Check each datagram with [`Demuxer::is_new_source`] before
/// `push_arrived`, and give a new sender's packets to the demuxer
/// [`Demuxer::for_next_source`] returns.
///
/// Each stream holds its packets until a sender report for its SSRC maps its
/// RTP clock to wall-clock time, or one second passes from its first packet's
/// arrival (`push_arrived` and `push_rtcp` take that time from the caller).
/// The first released stream fixes the timeline; later streams with reports
/// are placed by their captured wall-clock difference from it. A stream that
/// cannot be placed so starts where the first one did.
pub struct Demuxer {
    description: SessionDescription,
    streams: BTreeMap<u8, Stream>,
    reports: BTreeMap<u32, ReceivedSenderReport>,
    timeline: Option<Timeline>,
    announcement: Vec<MediaEvent>,
    discontinuities: u64,
    retired: BTreeSet<u32>,
}

struct Stream {
    ssrc: Option<u32>,
    clock_rate: u32,
    reorder: ReorderBuffer,
    clock: StreamClock,
    codec: StreamCodec,
    release: ReleaseState,
}

enum ReleaseState {
    BeforeFirstPacket,
    Held {
        first_arrived: Timestamp,
        first_timestamp: u32,
        items: Vec<Ordered>,
    },
    Released {
        base_pts: Timestamp,
    },
}

/// Where the first released stream put its first packet.
struct Timeline {
    base_pts: Timestamp,
    arrived_at: Timestamp,
    capture_us: Option<i128>,
}

enum StreamCodec {
    H264(VideoStream),
    Aac(AudioStream),
    /// A-law and Opus: every packet decodes on its own (A-law is sample-based,
    /// RFC 3551 §4.5.14; one Opus packet per RTP packet, RFC 7587 §4.2), so a
    /// loss costs only the packets lost.
    WholeFrames,
}

const MAX_ACCESS_UNIT_NALS: usize = 8192;
const MAX_ACCESS_UNIT_LENGTH: usize = 16 * 1024 * 1024;
/// How long a stream waits for its sender report before it starts without one.
const HOLD_TIMEOUT_US: u64 = 1_000_000;
/// Added to presentation times when sender reports fix the timeline, so a
/// stream released later that was captured earlier stays non-negative.
const TIMELINE_LEAD_US: u64 = 10_000_000;
/// Sender reports whose wall-clock offset between two streams differs from the
/// offset of their first packets' arrival times by more than this come from
/// senders with unrelated clocks; aligning them would misplace a stream by years.
const MAX_STREAM_CLOCK_SKEW_US: i128 = 10_000_000;
/// Sender reports kept for SSRCs no stream has yet. Anyone who reaches the
/// RTCP port can name any SSRC.
const MAX_UNCLAIMED_REPORTS: usize = 16;

struct VideoStream {
    depacketizer: h264::Depacketizer,
    parameter_sets: ParameterSetTracker,
    access_unit: Vec<Bytes>,
    access_unit_length: usize,
    access_unit_timestamp: Option<u32>,
    access_unit_pts: Timestamp,
    corrupt: bool,
    awaiting_keyframe: bool,
}

struct AudioStream {
    depacketizer: aac::Depacketizer,
    frame_duration: Timestamp,
}

#[derive(Default)]
struct StreamClock {
    origin: Option<u64>,
    highest: Option<u64>,
}

impl Demuxer {
    /// Fails when the description has no H.264, AAC, A-law or Opus stream, or
    /// gives two streams the same payload type.
    pub fn new(description: &SessionDescription) -> Result<Self> {
        let mut streams = BTreeMap::new();
        let mut set = StreamSet::default();
        let mut announcement = Vec::new();
        for media in &description.media {
            let codec = match &media.codec {
                Codec::H264 { parameter_sets } => {
                    set.has_video = true;
                    if let Some(record) = parameter_sets {
                        announcement
                            .push(MediaEvent::VideoConfig(VideoConfig::Avc(record.clone())));
                    }
                    StreamCodec::H264(VideoStream::new(parameter_sets.as_ref()))
                }
                Codec::Aac { config, au_headers } => {
                    set.has_audio = true;
                    announcement.push(MediaEvent::AudioConfig(AudioConfig::Aac(config.clone())));
                    StreamCodec::Aac(AudioStream::new(config, *au_headers))
                }
                Codec::Pcma { channels } => {
                    set.has_audio = true;
                    announcement.push(MediaEvent::AudioConfig(AudioConfig::Pcma {
                        sample_rate: media.clock_rate,
                        channels: *channels,
                    }));
                    StreamCodec::WholeFrames
                }
                Codec::Opus { channels } => {
                    set.has_audio = true;
                    announcement.push(MediaEvent::AudioConfig(AudioConfig::Opus {
                        sample_rate: OPUS_CLOCK_RATE,
                        channels: *channels,
                    }));
                    StreamCodec::WholeFrames
                }
                Codec::Unsupported(_) => continue,
            };
            ensure!(
                !streams.contains_key(&media.payload_type),
                "payload type {} describes two streams",
                media.payload_type
            );
            streams.insert(
                media.payload_type,
                Stream {
                    ssrc: None,
                    clock_rate: media.clock_rate,
                    reorder: ReorderBuffer::new(media.clock_rate),
                    clock: StreamClock::default(),
                    codec,
                    release: ReleaseState::BeforeFirstPacket,
                },
            );
        }
        ensure!(
            !streams.is_empty(),
            "session description has no H.264, AAC, A-law or Opus stream"
        );
        announcement.insert(0, MediaEvent::Streams(set));
        Ok(Self {
            description: description.clone(),
            streams,
            reports: BTreeMap::new(),
            timeline: None,
            announcement,
            discontinuities: 0,
            retired: BTreeSet::new(),
        })
    }

    /// Returns a new demuxer for the sender that restarted. It drops packets
    /// from every SSRC whose packets reached this demuxer or its predecessors,
    /// because packets of the old sender still queued on another port would
    /// otherwise claim a stream before the new sender's packets reach it.
    pub fn for_next_source(&self) -> Self {
        let mut next =
            Self::new(&self.description).expect("the description already built this demuxer");
        next.retired = self.retired.clone();
        next.retired
            .extend(self.streams.values().filter_map(|stream| stream.ssrc));
        next.reports = self
            .reports
            .iter()
            .filter(|(ssrc, _)| !next.retired.contains(ssrc))
            .map(|(ssrc, report)| (*ssrc, *report))
            .collect();
        next
    }

    /// Feeds one RTP datagram that reached the caller at `arrived_at` (Unix
    /// time). Fails when `datagram` is not a well-formed RTP packet or its
    /// payload breaks the stream's payload format.
    pub fn push_arrived(
        &mut self,
        datagram: &[u8],
        arrived_at: Timestamp,
    ) -> Result<Vec<MediaEvent>> {
        let mut events = mem::take(&mut self.announcement);
        self.release_due(arrived_at, &mut events)?;
        let (header, payload) = Header::parse(datagram)?;
        let mut release_now = false;
        {
            let Some(stream) = self.streams.get_mut(&header.payload_type) else {
                return Ok(events);
            };
            if self.retired.contains(&header.ssrc)
                || *stream.ssrc.get_or_insert(header.ssrc) != header.ssrc
            {
                return Ok(events);
            }
            let ordered = stream.reorder.push(header, Bytes::copy_from_slice(payload));
            match &mut stream.release {
                ReleaseState::BeforeFirstPacket => {
                    stream.release = ReleaseState::Held {
                        first_arrived: arrived_at,
                        first_timestamp: header.timestamp,
                        items: ordered,
                    };
                    release_now = true;
                }
                ReleaseState::Held { items, .. } => items.extend(ordered),
                ReleaseState::Released { .. } => {
                    for item in ordered {
                        self.discontinuities += stream.handle(item, &mut events)?;
                    }
                }
            }
        }
        if release_now && self.reports.contains_key(&header.ssrc) {
            self.release_stream(header.payload_type, &mut events)?;
        }
        Ok(events)
    }

    /// Feeds one RTCP datagram that reached the caller at `arrived_at` (Unix
    /// time). Sender reports release the held packets of the streams with
    /// their SSRC; reports for streams that have not started are kept until
    /// their first packet. Fails when `datagram` is not well-formed RTCP.
    pub fn push_rtcp(&mut self, datagram: &[u8], arrived_at: Timestamp) -> Result<Vec<MediaEvent>> {
        let reports = rtcp::parse_sender_reports(datagram)?;
        let mut events = Vec::new();
        self.release_due(arrived_at, &mut events)?;
        for report in reports {
            if self.retired.contains(&report.ssrc) {
                continue;
            }
            self.keep_report(report);
            let held: Vec<u8> = self
                .streams
                .iter()
                .filter_map(|(payload_type, stream)| {
                    (stream.ssrc == Some(report.ssrc)
                        && matches!(stream.release, ReleaseState::Held { .. }))
                    .then_some(*payload_type)
                })
                .collect();
            for payload_type in held {
                self.release_stream(payload_type, &mut events)?;
            }
        }
        Ok(events)
    }

    fn keep_report(&mut self, report: ReceivedSenderReport) {
        let claimed: BTreeSet<u32> = self
            .streams
            .values()
            .filter_map(|stream| stream.ssrc)
            .collect();
        let unclaimed = self
            .reports
            .keys()
            .filter(|ssrc| !claimed.contains(ssrc))
            .count();
        if unclaimed >= MAX_UNCLAIMED_REPORTS {
            self.reports.retain(|ssrc, _| claimed.contains(ssrc));
        }
        self.reports.insert(report.ssrc, report);
    }

    fn release_due(&mut self, now: Timestamp, events: &mut Vec<MediaEvent>) -> Result<()> {
        let due: Vec<u8> = self
            .streams
            .iter()
            .filter_map(|(payload_type, stream)| {
                let ReleaseState::Held { first_arrived, .. } = stream.release else {
                    return None;
                };
                (now.micros() >= first_arrived.micros().saturating_add(HOLD_TIMEOUT_US))
                    .then_some(*payload_type)
            })
            .collect();
        for payload_type in due {
            self.release_stream(payload_type, events)?;
        }
        Ok(())
    }

    fn release_stream(&mut self, payload_type: u8, events: &mut Vec<MediaEvent>) -> Result<()> {
        let Some((ssrc, first_arrived, first_timestamp, clock_rate)) =
            self.streams.get(&payload_type).and_then(|stream| {
                let ReleaseState::Held {
                    first_arrived,
                    first_timestamp,
                    ..
                } = &stream.release
                else {
                    return None;
                };
                Some((
                    stream.ssrc?,
                    *first_arrived,
                    *first_timestamp,
                    stream.clock_rate,
                ))
            })
        else {
            return Ok(());
        };
        let report = self.reports.get(&ssrc).copied();
        let capture_us = report.map(|report| capture_time(&report, first_timestamp, clock_rate));
        let base_pts = self.align_stream(first_arrived, capture_us);
        let stream = self
            .streams
            .get_mut(&payload_type)
            .expect("stream was just read");
        let previous = mem::replace(&mut stream.release, ReleaseState::Released { base_pts });
        let ReleaseState::Held { items, .. } = previous else {
            unreachable!("stream was held when released");
        };
        for item in items {
            self.discontinuities += stream.handle(item, events)?;
        }
        Ok(())
    }

    fn align_stream(&mut self, first_arrived: Timestamp, capture_us: Option<i128>) -> Timestamp {
        let Some(timeline) = &self.timeline else {
            let base_pts = match capture_us {
                Some(_) => Timestamp::from_micros(TIMELINE_LEAD_US),
                None => Timestamp::ZERO,
            };
            self.timeline = Some(Timeline {
                base_pts,
                arrived_at: first_arrived,
                capture_us,
            });
            return base_pts;
        };
        let (Some(reference_us), Some(capture_us)) = (timeline.capture_us, capture_us) else {
            return timeline.base_pts;
        };
        let capture_offset = capture_us - reference_us;
        let arrival_offset = first_arrived.micros() as i128 - timeline.arrived_at.micros() as i128;
        let first_pts = timeline.base_pts.micros() as i128 + capture_offset;
        if (capture_offset - arrival_offset).abs() > MAX_STREAM_CLOCK_SKEW_US || first_pts < 0 {
            tracing::warn!("ignoring RTP sender reports that disagree with packet arrival times");
            return timeline.base_pts;
        }
        Timestamp::from_micros(first_pts as u64)
    }

    /// The arrival time of a sample at `pts`, counted from the first released
    /// stream's first packet, so it leaves out how long the sample was held.
    /// `None` before a stream is released.
    pub fn arrival_of(&self, pts: Timestamp) -> Option<Timestamp> {
        let timeline = self.timeline.as_ref()?;
        Some(
            timeline
                .arrived_at
                .saturating_add(pts)
                .saturating_sub(timeline.base_pts),
        )
    }

    /// Whether `datagram` has another SSRC than the first packet of its
    /// stream. False for a datagram that does not parse, has an unlisted
    /// payload type, comes before its stream's first packet, or carries an
    /// SSRC that [`Demuxer::for_next_source`] retired.
    pub fn is_new_source(&self, datagram: &[u8]) -> bool {
        let Ok((header, _)) = Header::parse(datagram) else {
            return false;
        };
        !self.retired.contains(&header.ssrc)
            && self
                .streams
                .get(&header.payload_type)
                .and_then(|stream| stream.ssrc)
                .is_some_and(|ssrc| ssrc != header.ssrc)
    }

    /// How many times packets were found missing.
    pub fn discontinuities(&self) -> u64 {
        self.discontinuities
    }

    /// Releases the packets held for alignment and reordering and the open
    /// access unit.
    pub fn finish(&mut self) -> Result<Vec<MediaEvent>> {
        let mut events = mem::take(&mut self.announcement);
        let payload_types: Vec<u8> = self.streams.keys().copied().collect();
        for payload_type in payload_types {
            self.release_stream(payload_type, &mut events)?;
            let stream = self
                .streams
                .get_mut(&payload_type)
                .expect("stream was just read");
            for item in stream.reorder.finish() {
                self.discontinuities += stream.handle(item, &mut events)?;
            }
            if let StreamCodec::H264(video) = &mut stream.codec {
                video.complete(&mut events)?;
            }
        }
        Ok(events)
    }
}

fn capture_time(report: &ReceivedSenderReport, rtp_timestamp: u32, clock_rate: u32) -> i128 {
    let delta = rtp_timestamp.wrapping_sub(report.rtp_timestamp) as i32 as i128;
    report.wallclock.micros() as i128 + delta * 1_000_000 / clock_rate as i128
}

impl Stream {
    fn handle(&mut self, item: Ordered, events: &mut Vec<MediaEvent>) -> Result<u64> {
        match item {
            Ordered::Lost => {
                match &mut self.codec {
                    StreamCodec::H264(video) => {
                        video.depacketizer.reset();
                        video.corrupt = true;
                    }
                    StreamCodec::Aac(audio) => audio.depacketizer.reset(),
                    StreamCodec::WholeFrames => {}
                }
                Ok(1)
            }
            Ordered::Packet(header, payload) => {
                let ReleaseState::Released { base_pts } = self.release else {
                    unreachable!("only a released stream handles its packets");
                };
                let ticks = self.clock.elapsed_ticks(header.timestamp);
                let pts = base_pts.saturating_add(Timestamp::from_ticks(ticks, self.clock_rate));
                match &mut self.codec {
                    StreamCodec::H264(video) => video.packet(&header, &payload, pts, events)?,
                    StreamCodec::Aac(audio) => audio.packet(&header, &payload, pts, events)?,
                    StreamCodec::WholeFrames => events.push(MediaEvent::Audio(AudioSample {
                        data: payload,
                        pts,
                        audio_level: None,
                    })),
                }
                Ok(0)
            }
        }
    }
}

impl VideoStream {
    fn new(parameter_sets: Option<&AvcDecoderConfigurationRecord>) -> Self {
        Self {
            depacketizer: h264::Depacketizer::new(),
            parameter_sets: parameter_sets
                .map_or_else(ParameterSetTracker::new, ParameterSetTracker::from_record),
            access_unit: Vec::new(),
            access_unit_length: 0,
            access_unit_timestamp: None,
            access_unit_pts: Timestamp::ZERO,
            corrupt: false,
            awaiting_keyframe: false,
        }
    }

    fn packet(
        &mut self,
        header: &Header,
        payload: &[u8],
        pts: Timestamp,
        events: &mut Vec<MediaEvent>,
    ) -> Result<()> {
        if self
            .access_unit_timestamp
            .is_some_and(|timestamp| timestamp != header.timestamp)
        {
            self.complete(events)?;
        }
        self.access_unit_timestamp = Some(header.timestamp);
        self.access_unit_pts = pts;
        let nals = self.depacketizer.push(payload)?;
        self.access_unit_length += nals.iter().map(Bytes::len).sum::<usize>();
        self.access_unit.extend(nals);
        if self.access_unit.len() > MAX_ACCESS_UNIT_NALS
            || self.access_unit_length > MAX_ACCESS_UNIT_LENGTH
        {
            self.access_unit.clear();
            self.access_unit_length = 0;
            self.depacketizer.reset();
            self.corrupt = true;
        }
        if header.marker {
            self.complete(events)?;
        }
        Ok(())
    }

    fn complete(&mut self, events: &mut Vec<MediaEvent>) -> Result<()> {
        let nals = mem::take(&mut self.access_unit);
        self.access_unit_length = 0;
        self.access_unit_timestamp = None;
        if mem::take(&mut self.corrupt) {
            self.awaiting_keyframe = true;
            return Ok(());
        }
        if nals.is_empty() {
            return Ok(());
        }
        let annexb = with_start_codes(nals.iter().map(Bytes::as_ref));
        let Some(unit) = self.parameter_sets.track(&annexb)? else {
            return Ok(());
        };
        if let Some(config) = unit.config_changed {
            events.push(MediaEvent::VideoConfig(VideoConfig::Avc(config)));
        }
        if self.awaiting_keyframe && !unit.is_keyframe {
            return Ok(());
        }
        self.awaiting_keyframe = false;
        events.push(MediaEvent::Video(VideoSample {
            data: unit.data,
            is_keyframe: unit.is_keyframe,
            pts: self.access_unit_pts,
            dts: self.access_unit_pts,
        }));
        Ok(())
    }
}

impl AudioStream {
    fn new(config: &AudioSpecificConfig, au_headers: aac::AuHeaderConfig) -> Self {
        Self {
            depacketizer: aac::Depacketizer::new(au_headers),
            frame_duration: config.frame_duration(),
        }
    }

    fn packet(
        &mut self,
        header: &Header,
        payload: &[u8],
        pts: Timestamp,
        events: &mut Vec<MediaEvent>,
    ) -> Result<()> {
        for unit in self.depacketizer.push(payload, header.marker)? {
            let offset = Timestamp::from_micros(self.frame_duration.micros() * unit.frame_offset);
            events.push(MediaEvent::Audio(AudioSample {
                data: unit.data,
                pts: pts.saturating_add(offset),
                audio_level: None,
            }));
        }
        Ok(())
    }
}

impl StreamClock {
    fn elapsed_ticks(&mut self, timestamp: u32) -> u64 {
        let extended = extend_wrapping(&mut self.highest, timestamp as u64, 32);
        let origin = *self.origin.get_or_insert(extended);
        extended.saturating_sub(origin)
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;
    use crate::{
        rtp::rtcp::SenderReport,
        rtp::{
            muxer::{Destination, Muxer, MuxerOptions, StreamPacket},
            sdp::MediaKind,
        },
        test_support::{
            FIXTURE_PPS, FIXTURE_SPS, NON_IDR_SLICE, audio_samples, delta_frame_annexb,
            fixture_video_config, h264_aac_configs, keyframe_annexb, keyframe_sample,
            video_samples,
        },
    };

    const BASE_TIME_US: u64 = 1_700_000_000_000_000;
    const LEAD_US: u64 = TIMELINE_LEAD_US;

    fn at_micros(offset_us: i64) -> Timestamp {
        Timestamp::from_micros((BASE_TIME_US as i64 + offset_us) as u64)
    }

    fn first_header(packets: &[StreamPacket], kind: MediaKind) -> Header {
        let packet = packets
            .iter()
            .find(|packet| packet.kind == kind)
            .expect("stream has a packet");
        Header::parse(&packet.data).unwrap().0
    }

    fn sender_report(
        packets: &[StreamPacket],
        kind: MediaKind,
        wallclock: Timestamp,
        rtp_timestamp: u32,
    ) -> Bytes {
        SenderReport {
            ssrc: first_header(packets, kind).ssrc,
            wallclock,
            rtp_timestamp,
            packet_count: 0,
            octet_count: 0,
            cname: "test",
        }
        .encode()
    }

    fn report_at(packets: &[StreamPacket], kind: MediaKind, wallclock: Timestamp) -> Bytes {
        sender_report(
            packets,
            kind,
            wallclock,
            first_header(packets, kind).timestamp,
        )
    }

    fn push_kind(
        demuxer: &mut Demuxer,
        packets: &[StreamPacket],
        kind: MediaKind,
        arrived_at: Timestamp,
        events: &mut Vec<MediaEvent>,
    ) {
        for packet in packets.iter().filter(|packet| packet.kind == kind) {
            events.extend(demuxer.push_arrived(&packet.data, arrived_at).unwrap());
        }
    }

    fn events_at(video_ms: u64, audio_ms: u64) -> (Vec<StreamPacket>, SessionDescription) {
        let mut events = h264_aac_configs();
        events.push(MediaEvent::Video(keyframe_sample(Timestamp::from_millis(
            video_ms,
        ))));
        events.push(MediaEvent::Audio(AudioSample {
            data: Bytes::from_static(&[0x21, 0x10, 0x04]),
            pts: Timestamp::from_millis(audio_ms),
            audio_level: None,
        }));
        mux(&events)
    }

    #[test]
    fn aligns_audio_that_starts_two_seconds_after_video() {
        // Arrange
        let (packets, description) = events_at(1_000, 3_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let video_arrival = at_micros(0);
        let audio_arrival = at_micros(2_000_000);

        // Act
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            video_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Video, video_arrival),
                    video_arrival,
                )
                .unwrap(),
        );
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            audio_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Audio, audio_arrival),
                    audio_arrival,
                )
                .unwrap(),
        );
        events.extend(demuxer.finish().unwrap());

        // Assert
        let video = video_samples(&events);
        let audio = audio_samples(&events);
        assert_eq!(
            audio[0].pts.micros() as i128 - video[0].pts.micros() as i128,
            2_000_000
        );
    }

    #[test]
    fn uses_a_sender_report_that_arrives_before_the_first_packet() {
        // Arrange
        let (packets, description) = events_at(1_000, 1_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let arrival = at_micros(0);
        let report = report_at(&packets, MediaKind::Video, arrival);

        // Act
        let before_packet = demuxer.push_rtcp(&report, arrival).unwrap();
        let mut events = Vec::new();
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            arrival,
            &mut events,
        );

        // Assert
        assert!(before_packet.is_empty());
        assert_eq!(
            video_samples(&events)[0].pts,
            Timestamp::from_micros(LEAD_US)
        );
    }

    #[test]
    fn places_audio_captured_before_video_without_a_negative_pts() {
        // Arrange
        let (packets, description) = events_at(1_000, 900);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let video_arrival = at_micros(0);
        let audio_arrival = at_micros(2_000_000);

        // Act
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            video_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Video, video_arrival),
                    video_arrival,
                )
                .unwrap(),
        );
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            audio_arrival,
            &mut events,
        );
        let early = at_micros(-100_000);
        events.extend(
            demuxer
                .push_rtcp(&report_at(&packets, MediaKind::Audio, early), audio_arrival)
                .unwrap(),
        );
        events.extend(demuxer.finish().unwrap());

        // Assert
        let video = video_samples(&events);
        let audio = audio_samples(&events);
        assert_eq!(
            video[0].pts.micros() as i128 - audio[0].pts.micros() as i128,
            100_000
        );
        assert!(audio[0].pts.micros() > 0);
    }

    #[test]
    fn starts_at_zero_when_no_report_arrives() {
        // Arrange
        let (packets, description) = mux(&source_events());
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();

        // Act
        for packet in &packets {
            events.extend(demuxer.push_arrived(&packet.data, at_micros(0)).unwrap());
        }
        events.extend(demuxer.finish().unwrap());

        // Assert: the same first PTS and sample offsets as before sender reports
        let video = video_samples(&events);
        assert_eq!(video[0].pts, Timestamp::ZERO);
        assert_eq!(video[1].pts, Timestamp::from_millis(33));
        assert_eq!(video[2].pts, Timestamp::from_millis(66));
        let audio = audio_samples(&events);
        assert_eq!(audio[0].pts, Timestamp::ZERO);
        assert_eq!(audio[1].pts, Timestamp::from_millis(21));
    }

    #[test]
    fn starts_a_later_stream_without_a_report_where_the_first_one_started() {
        // Arrange: only video has a report, audio times out without one
        let (packets, description) = events_at(1_000, 3_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let video_arrival = at_micros(0);

        // Act
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            video_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Video, video_arrival),
                    video_arrival,
                )
                .unwrap(),
        );
        let audio_arrival = at_micros(2_000_000);
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            audio_arrival,
            &mut events,
        );
        wait_past_hold(&mut demuxer, audio_arrival, &mut events);
        events.extend(demuxer.finish().unwrap());

        // Assert
        assert_eq!(
            video_samples(&events)[0].pts,
            Timestamp::from_micros(LEAD_US)
        );
        assert_eq!(
            audio_samples(&events)[0].pts,
            Timestamp::from_micros(LEAD_US)
        );
    }

    #[test]
    fn the_arrival_of_a_held_sample_leaves_out_the_hold() {
        // Arrange
        let (packets, description) = events_at(1_000, 1_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let arrival = at_micros(0);
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            arrival,
            &mut events,
        );
        let while_held = demuxer.arrival_of(Timestamp::ZERO);

        // Act
        wait_past_hold(&mut demuxer, arrival, &mut events);

        // Assert
        assert_eq!(while_held, None);
        assert_eq!(
            demuxer.arrival_of(video_samples(&events)[0].pts),
            Some(arrival)
        );
        assert_eq!(
            demuxer.arrival_of(Timestamp::from_millis(500)),
            Some(at_micros(500_000))
        );
    }

    #[test]
    fn reports_for_unknown_senders_are_bounded_and_keep_those_of_the_streams() {
        // Arrange
        let (packets, description) = events_at(1_000, 1_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let arrival = at_micros(0);
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            arrival,
            &mut events,
        );
        demuxer
            .push_rtcp(&report_at(&packets, MediaKind::Video, arrival), arrival)
            .unwrap();
        let video_ssrc = first_header(&packets, MediaKind::Video).ssrc;

        // Act
        for ssrc in 0..1_000 {
            demuxer
                .push_rtcp(&sender_report_for_ssrc(ssrc, arrival), arrival)
                .unwrap();
        }

        // Assert
        assert!(demuxer.reports.len() <= MAX_UNCLAIMED_REPORTS + 1);
        assert!(demuxer.reports.contains_key(&video_ssrc));
    }

    #[test]
    fn a_packet_that_arrives_after_the_hold_releases_the_held_stream() {
        // Arrange
        let (packets, description) = events_at(1_000, 1_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let arrival = at_micros(0);
        let past_hold = at_micros(HOLD_TIMEOUT_US as i64);
        let mut while_held = Vec::new();
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            arrival,
            &mut while_held,
        );

        // Act
        let mut released = Vec::new();
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            past_hold,
            &mut released,
        );

        // Assert
        assert!(video_samples(&while_held).is_empty());
        assert_eq!(demuxer.arrival_of(Timestamp::ZERO), Some(arrival));
    }

    fn wait_past_hold(demuxer: &mut Demuxer, since: Timestamp, events: &mut Vec<MediaEvent>) {
        let later = since.saturating_add(Timestamp::from_micros(HOLD_TIMEOUT_US));
        // A report for an unknown SSRC advances the stream's clock past its hold.
        let report = sender_report_for_ssrc(0xDEAD_BEEF, later);
        events.extend(demuxer.push_rtcp(&report, later).unwrap());
    }

    fn sender_report_for_ssrc(ssrc: u32, wallclock: Timestamp) -> Bytes {
        SenderReport {
            ssrc,
            wallclock,
            rtp_timestamp: 0,
            packet_count: 0,
            octet_count: 0,
            cname: "other",
        }
        .encode()
    }

    #[test]
    fn starts_a_later_stream_at_zero_when_the_first_stream_has_no_report() {
        // Arrange
        let (packets, description) = events_at(1_000, 3_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let video_arrival = at_micros(0);

        // Act: video times out before audio or its report arrives
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            video_arrival,
            &mut events,
        );
        wait_past_hold(&mut demuxer, video_arrival, &mut events);
        let audio_arrival = at_micros(2_000_000);
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            audio_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Audio, audio_arrival),
                    audio_arrival,
                )
                .unwrap(),
        );
        events.extend(demuxer.finish().unwrap());

        // Assert
        assert_eq!(video_samples(&events)[0].pts, Timestamp::ZERO);
        assert_eq!(audio_samples(&events)[0].pts, Timestamp::ZERO);
    }

    #[test]
    fn treats_an_ntp_timestamp_of_zero_as_no_report() {
        // Arrange: clear the NTP timestamp in a sender report
        let (packets, description) = events_at(1_000, 1_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let arrival = at_micros(0);
        let mut zero_ntp = report_at(&packets, MediaKind::Video, arrival).to_vec();
        zero_ntp[8..16].fill(0);

        // Act
        let before_packet = demuxer.push_rtcp(&zero_ntp, arrival).unwrap();
        let mut events = Vec::new();
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            arrival,
            &mut events,
        );
        let while_held = video_samples(&events).len();
        events.extend(demuxer.finish().unwrap());

        // Assert
        assert!(before_packet.is_empty());
        assert_eq!(while_held, 0);
        assert_eq!(video_samples(&events)[0].pts, Timestamp::ZERO);
    }

    #[test]
    fn ignores_reports_whose_stream_clocks_are_unrelated_to_arrival() {
        // Arrange: audio's report says it was captured 30 s later than arrival
        let (packets, description) = events_at(1_000, 3_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let video_arrival = at_micros(0);
        let audio_arrival = at_micros(2_000_000);

        // Act
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            video_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Video, video_arrival),
                    video_arrival,
                )
                .unwrap(),
        );
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            audio_arrival,
            &mut events,
        );
        let unrelated = at_micros(30_000_000);
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Audio, unrelated),
                    audio_arrival,
                )
                .unwrap(),
        );
        events.extend(demuxer.finish().unwrap());

        // Assert
        assert_eq!(
            video_samples(&events)[0].pts,
            Timestamp::from_micros(LEAD_US)
        );
        assert_eq!(
            audio_samples(&events)[0].pts,
            Timestamp::from_micros(LEAD_US)
        );
    }

    #[test]
    fn aligns_a_stream_that_starts_long_after_the_first_by_its_report() {
        // Arrange: audio arrives 15 s after video, and its report agrees
        let (packets, description) = events_at(1_000, 1_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let video_arrival = at_micros(0);
        let audio_arrival = at_micros(15_000_000);

        // Act
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            video_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Video, video_arrival),
                    video_arrival,
                )
                .unwrap(),
        );
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            audio_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Audio, audio_arrival),
                    audio_arrival,
                )
                .unwrap(),
        );
        events.extend(demuxer.finish().unwrap());

        // Assert
        let video = video_samples(&events);
        let audio = audio_samples(&events);
        assert_eq!(
            audio[0].pts.micros() as i128 - video[0].pts.micros() as i128,
            15_000_000
        );
    }

    #[test]
    fn places_a_stream_captured_the_largest_skew_before_the_first_at_zero() {
        // Arrange: audio arrives with video, but its report says it was captured 10 s earlier,
        // the largest skew from arrival that is trusted
        let (packets, description) = events_at(1_000, 1_000);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let arrival = at_micros(0);

        // Act
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(&report_at(&packets, MediaKind::Video, arrival), arrival)
                .unwrap(),
        );
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            arrival,
            &mut events,
        );
        let captured = at_micros(-10_000_000);
        events.extend(
            demuxer
                .push_rtcp(&report_at(&packets, MediaKind::Audio, captured), arrival)
                .unwrap(),
        );
        events.extend(demuxer.finish().unwrap());

        // Assert: the audio takes up the whole 10 s lead of the video
        assert_eq!(
            video_samples(&events)[0].pts,
            Timestamp::from_micros(LEAD_US)
        );
        assert_eq!(audio_samples(&events)[0].pts, Timestamp::ZERO);
    }

    #[test]
    fn a_later_report_does_not_move_a_published_stream() {
        // Arrange
        let (packets, description) = mux(&source_events());
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let arrival = at_micros(0);
        let video_packets: Vec<&StreamPacket> = packets
            .iter()
            .filter(|packet| packet.kind == MediaKind::Video)
            .collect();
        let first_marker = video_packets
            .iter()
            .position(|packet| Header::parse(&packet.data).unwrap().0.marker)
            .unwrap();

        // Act: publish the first keyframe, then send a report 5 s off
        for packet in &video_packets[..=first_marker] {
            events.extend(demuxer.push_arrived(&packet.data, arrival).unwrap());
        }
        events.extend(
            demuxer
                .push_rtcp(&report_at(&packets, MediaKind::Video, arrival), arrival)
                .unwrap(),
        );
        let first_pts = video_samples(&events)[0].pts;
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Video, at_micros(5_000_000)),
                    arrival,
                )
                .unwrap(),
        );
        for packet in &video_packets[first_marker + 1..] {
            events.extend(
                demuxer
                    .push_arrived(&packet.data, at_micros(33_000))
                    .unwrap(),
            );
        }
        events.extend(demuxer.finish().unwrap());

        // Assert
        let video = video_samples(&events);
        assert_eq!(first_pts, Timestamp::from_micros(LEAD_US));
        assert_eq!(video[1].pts, Timestamp::from_micros(LEAD_US + 33_000));
    }

    #[test]
    fn accounts_for_a_32_bit_wrap_between_the_report_and_the_first_packet() {
        // Arrange: video's first timestamp sits just after the wrap and the report names one just before it
        let (packets, description) = events_at(1_000, 1_000);
        let first_video = first_header(&packets, MediaKind::Video);
        let shift = 0x50_u32.wrapping_sub(first_video.timestamp);
        let mut packets = packets;
        for packet in packets
            .iter_mut()
            .filter(|packet| packet.kind == MediaKind::Video)
        {
            let (header, payload) = Header::parse(&packet.data).unwrap();
            packet.data = Header {
                timestamp: header.timestamp.wrapping_add(shift),
                ..header
            }
            .encode(payload);
        }
        let video_header = first_header(&packets, MediaKind::Video);
        assert_eq!(video_header.timestamp, 0x50);
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut events = Vec::new();
        let video_arrival = at_micros(100_000);
        let audio_arrival = at_micros(200_000);

        // Act: the report maps a timestamp 9 000 ticks (100 ms) before video's first packet
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Video,
            video_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &sender_report(
                        &packets,
                        MediaKind::Video,
                        at_micros(0),
                        video_header.timestamp.wrapping_sub(9_000),
                    ),
                    video_arrival,
                )
                .unwrap(),
        );
        push_kind(
            &mut demuxer,
            &packets,
            MediaKind::Audio,
            audio_arrival,
            &mut events,
        );
        events.extend(
            demuxer
                .push_rtcp(
                    &report_at(&packets, MediaKind::Audio, audio_arrival),
                    audio_arrival,
                )
                .unwrap(),
        );
        events.extend(demuxer.finish().unwrap());

        // Assert: audio arrived 100 ms after video and its report agrees
        let video = video_samples(&events);
        let audio = audio_samples(&events);
        assert_eq!(
            audio[0].pts.micros() as i128 - video[0].pts.micros() as i128,
            100_000
        );
    }

    #[test]
    fn keeps_a_restart_report_until_the_new_sender_s_first_packet() {
        // Arrange
        let (first_run, description) = mux(&source_events());
        let old_ssrc = first_header(&first_run, MediaKind::Video).ssrc;
        let mut restarted = Muxer::new(MuxerOptions {
            video_ssrc: Some(old_ssrc.wrapping_add(1)),
            audio_ssrc: Some(old_ssrc.wrapping_add(2)),
            ..MuxerOptions::default()
        });
        let second_run: Vec<StreamPacket> = source_events()
            .iter()
            .flat_map(|event| restarted.push(event).unwrap())
            .collect();
        let new_ssrc = first_header(&second_run, MediaKind::Video).ssrc;
        let mut demuxer = Demuxer::new(&description).unwrap();

        // Act
        let report = report_at(&second_run, MediaKind::Video, at_micros(10_000_000));
        demuxer.push_rtcp(&report, at_micros(9_000_000)).unwrap();
        let mut next = demuxer.for_next_source();
        let mut events = Vec::new();
        push_kind(
            &mut next,
            &second_run,
            MediaKind::Video,
            at_micros(10_000_000),
            &mut events,
        );

        // Assert: the carried report released the new stream at once
        assert_eq!(video_samples(&events).len(), 3);
        assert_eq!(
            video_samples(&events)[0].pts,
            Timestamp::from_micros(LEAD_US)
        );
        assert_ne!(new_ssrc, old_ssrc);
    }

    const DESTINATION: Destination = Destination {
        address: IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        video_port: 5_004,
        audio_port: 5_006,
        rtcp_mux: false,
    };

    fn source_events() -> Vec<MediaEvent> {
        let mut events = h264_aac_configs();
        events.extend([
            MediaEvent::Video(keyframe_sample(Timestamp::from_millis(1_000))),
            MediaEvent::Audio(AudioSample {
                data: Bytes::from_static(&[0x21, 0x10, 0x04]),
                pts: Timestamp::from_millis(1_000),
                audio_level: None,
            }),
            MediaEvent::Video(VideoSample {
                data: delta_frame_annexb(),
                is_keyframe: false,
                pts: Timestamp::from_millis(1_033),
                dts: Timestamp::from_millis(1_033),
            }),
            MediaEvent::Audio(AudioSample {
                data: Bytes::from_static(&[0xDE, 0x02]),
                pts: Timestamp::from_millis(1_021),
                audio_level: None,
            }),
            MediaEvent::Video(keyframe_sample(Timestamp::from_millis(1_066))),
        ]);
        events
    }

    fn mux(events: &[MediaEvent]) -> (Vec<StreamPacket>, SessionDescription) {
        let mut muxer = Muxer::default();
        let packets = events
            .iter()
            .flat_map(|event| muxer.push(event).unwrap())
            .collect();
        let description = muxer.session_description(&DESTINATION).unwrap();
        (packets, description)
    }

    fn demux(packets: &[StreamPacket], description: &SessionDescription) -> (Vec<MediaEvent>, u64) {
        let mut demuxer = Demuxer::new(description).unwrap();
        let mut events: Vec<MediaEvent> = packets
            .iter()
            .flat_map(|packet| demuxer.push_arrived(&packet.data, Timestamp::ZERO).unwrap())
            .collect();
        events.extend(demuxer.finish().unwrap());
        (events, demuxer.discontinuities())
    }

    #[test]
    fn round_trips_video_and_audio_through_the_muxer() {
        // Arrange
        let (packets, description) = mux(&source_events());

        // Act
        let (events, discontinuities) = demux(&packets, &description);

        // Assert: timestamps restart at the first packet of each stream
        assert_eq!(discontinuities, 0);
        assert_eq!(&events[..3], h264_aac_configs().as_slice());
        let video = video_samples(&events);
        assert_eq!(video.len(), 3);
        assert_eq!(video[0].data, keyframe_annexb());
        assert!(video[0].is_keyframe);
        assert_eq!(video[0].pts, Timestamp::ZERO);
        assert_eq!(video[1].data, delta_frame_annexb());
        assert_eq!(video[1].pts, Timestamp::from_millis(33));
        assert_eq!(video[2].pts, Timestamp::from_millis(66));
        let audio = audio_samples(&events);
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].data.as_ref(), [0x21, 0x10, 0x04]);
        assert_eq!(audio[0].pts, Timestamp::ZERO);
        assert_eq!(audio[1].pts, Timestamp::from_millis(21));
    }

    #[test]
    fn reorders_packets_that_arrive_out_of_sequence() {
        // Arrange: the IDR arrives before the PPS of the same keyframe
        let (mut packets, description) = mux(&source_events());
        packets.swap(1, 2);

        // Act
        let (events, discontinuities) = demux(&packets, &description);

        // Assert
        assert_eq!(discontinuities, 0);
        assert_eq!(video_samples(&events)[0].data, keyframe_annexb());
    }

    #[test]
    fn drops_the_frames_cut_by_a_loss_until_the_next_keyframe() {
        // Arrange
        let (mut packets, description) = mux(&source_events());
        let pps_index = packets
            .iter()
            .position(|packet| packet.data[12..] == FIXTURE_PPS)
            .unwrap();
        packets.remove(pps_index);

        // Act
        let (events, discontinuities) = demux(&packets, &description);

        // Assert: the first keyframe and the delta frame are gone, the second keyframe plays
        assert_eq!(discontinuities, 1);
        let video = video_samples(&events);
        assert_eq!(video.len(), 1);
        assert_eq!(video[0].pts, Timestamp::from_millis(66));
        assert_eq!(audio_samples(&events).len(), 2);
    }

    #[test]
    fn counts_a_loss_found_while_its_stream_is_held_or_after_its_release() {
        for later_arrival in [at_micros(0), at_micros(HOLD_TIMEOUT_US as i64)] {
            // Arrange: the frames are 300 ms apart, so the lost second one is given up once the
            // fourth arrives
            let mut events = h264_aac_configs();
            events.extend([1_000, 1_300, 1_600, 1_900].map(|pts_ms| {
                MediaEvent::Audio(AudioSample {
                    data: Bytes::from_static(&[0x21, 0x10, 0x04]),
                    pts: Timestamp::from_millis(pts_ms),
                    audio_level: None,
                })
            }));
            let (packets, description) = mux(&events);
            let mut audio = packets
                .iter()
                .filter(|packet| packet.kind == MediaKind::Audio);
            let first = audio.next().unwrap();
            audio.next();
            let mut demuxer = Demuxer::new(&description).unwrap();
            demuxer.push_arrived(&first.data, at_micros(0)).unwrap();

            // Act
            for packet in audio {
                demuxer.push_arrived(&packet.data, later_arrival).unwrap();
            }
            demuxer.finish().unwrap();

            // Assert
            assert_eq!(demuxer.discontinuities(), 1, "{later_arrival:?}");
        }
    }

    fn after_an_unterminated_access_unit(
        payload: &[u8],
        count: usize,
    ) -> (Vec<StreamPacket>, SessionDescription) {
        let (packets, description) = mux(&source_events());
        let first_video = packets
            .iter()
            .find(|packet| packet.kind == MediaKind::Video)
            .unwrap();
        let (template, _) = Header::parse(&first_video.data).unwrap();
        let mut crafted: Vec<StreamPacket> = (1..=count)
            .rev()
            .map(|before| StreamPacket {
                kind: MediaKind::Video,
                data: Header {
                    marker: false,
                    sequence_number: template.sequence_number.wrapping_sub(before as u16),
                    timestamp: template.timestamp.wrapping_sub(3_000),
                    ..template
                }
                .encode(payload),
            })
            .collect();
        crafted.extend(packets);
        (crafted, description)
    }

    #[test]
    fn drops_an_access_unit_with_too_many_nal_units() {
        // Arrange
        let (packets, description) =
            after_an_unterminated_access_unit(&NON_IDR_SLICE, MAX_ACCESS_UNIT_NALS + 1);

        // Act
        let (events, discontinuities) = demux(&packets, &description);

        // Assert
        assert_eq!(discontinuities, 0);
        let video = video_samples(&events);
        assert_eq!(video.len(), 3);
        assert!(video[0].is_keyframe);
    }

    #[test]
    fn drops_an_access_unit_with_too_many_bytes() {
        // Arrange
        let nal = vec![NON_IDR_SLICE[0]; 1024 * 1024];
        let count = MAX_ACCESS_UNIT_LENGTH / nal.len() + 1;
        let (packets, description) = after_an_unterminated_access_unit(&nal, count);

        // Act
        let (events, discontinuities) = demux(&packets, &description);

        // Assert
        assert_eq!(discontinuities, 0);
        let video = video_samples(&events);
        assert_eq!(video.len(), 3);
        assert!(video[0].is_keyframe);
    }

    #[test]
    fn seeds_parameter_sets_from_the_session_description() {
        // Arrange
        let (packets, description) = mux(&source_events());
        let bare_keyframe: Vec<&StreamPacket> = packets
            .iter()
            .filter(|packet| packet.data[12..] != FIXTURE_SPS && packet.data[12..] != FIXTURE_PPS)
            .collect();
        let mut demuxer = Demuxer::new(&description).unwrap();

        // Act
        let mut events: Vec<MediaEvent> = bare_keyframe
            .iter()
            .flat_map(|packet| demuxer.push_arrived(&packet.data, Timestamp::ZERO).unwrap())
            .collect();
        events.extend(demuxer.finish().unwrap());

        // Assert
        assert_eq!(events[1], MediaEvent::VideoConfig(fixture_video_config()));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, MediaEvent::VideoConfig(_)))
                .count(),
            1
        );
        assert_eq!(video_samples(&events)[0].data, keyframe_annexb());
    }

    #[test]
    fn leaves_a_restarted_sender_to_a_new_demuxer() {
        // Arrange
        let (first_run, description) = mux(&source_events());
        let mut restarted = Muxer::new(MuxerOptions {
            video_ssrc: Some(7),
            ..MuxerOptions::default()
        });
        let second_run: Vec<StreamPacket> = source_events()
            .iter()
            .flat_map(|event| restarted.push(event).unwrap())
            .collect();
        let mut demuxer = Demuxer::new(&description).unwrap();
        for packet in &first_run {
            demuxer.push_arrived(&packet.data, Timestamp::ZERO).unwrap();
        }

        let straggler = first_run
            .iter()
            .find(|packet| packet.kind == MediaKind::Audio)
            .unwrap();

        // Act
        let detected = demuxer.is_new_source(&second_run[0].data);
        let mixed_in = demuxer
            .push_arrived(&second_run[0].data, Timestamp::ZERO)
            .unwrap();
        let mut next = demuxer.for_next_source();
        next.push_arrived(&straggler.data, Timestamp::ZERO).unwrap();
        let mut events = Vec::new();
        let mut flagged_as_new = 0;
        for packet in &second_run {
            flagged_as_new += next.is_new_source(&packet.data) as usize;
            events.extend(next.push_arrived(&packet.data, Timestamp::ZERO).unwrap());
        }
        events.extend(next.finish().unwrap());

        // Assert
        assert!(!demuxer.is_new_source(&first_run[0].data));
        assert!(detected);
        assert!(mixed_in.is_empty());
        assert!(!next.is_new_source(&straggler.data));
        assert_eq!(flagged_as_new, 0);
        assert_eq!(video_samples(&events).len(), 3);
        assert_eq!(audio_samples(&events).len(), 2);
    }

    #[test]
    fn ignores_datagrams_of_other_payload_types() {
        // Arrange
        let (packets, description) = mux(&source_events());
        let mut demuxer = Demuxer::new(&description).unwrap();
        let mut rtcp_like = packets[0].data.to_vec();
        rtcp_like[1] = 0xC8;

        // Act
        let first = demuxer.push_arrived(&rtcp_like, Timestamp::ZERO).unwrap();
        let second = demuxer.push_arrived(&rtcp_like, Timestamp::ZERO).unwrap();

        // Assert: the announcement still comes with the first datagram
        assert_eq!(first.len(), 3);
        assert!(second.is_empty());
    }

    #[test]
    fn round_trips_a_law_and_opus_frames() {
        // Arrange
        let round_trip = |config: AudioConfig| {
            let source = [
                MediaEvent::Streams(StreamSet {
                    has_video: false,
                    has_audio: true,
                }),
                MediaEvent::AudioConfig(config),
                MediaEvent::Audio(AudioSample {
                    data: Bytes::from_static(&[0xD5; 160]),
                    pts: Timestamp::from_millis(500),
                    audio_level: None,
                }),
                MediaEvent::Audio(AudioSample {
                    data: Bytes::from_static(&[0x55; 160]),
                    pts: Timestamp::from_millis(520),
                    audio_level: None,
                }),
            ];
            let (packets, description) = mux(&source);
            demux(&packets, &description).0
        };

        // Act
        let pcma = round_trip(AudioConfig::Pcma {
            sample_rate: 8_000,
            channels: 1,
        });
        let opus = round_trip(AudioConfig::Opus {
            sample_rate: 48_000,
            channels: 2,
        });

        // Assert
        for (events, config) in [
            (
                &pcma,
                AudioConfig::Pcma {
                    sample_rate: 8_000,
                    channels: 1,
                },
            ),
            (
                &opus,
                AudioConfig::Opus {
                    sample_rate: 48_000,
                    channels: 2,
                },
            ),
        ] {
            assert_eq!(events[1], MediaEvent::AudioConfig(config));
            let audio = audio_samples(events);
            assert_eq!(audio.len(), 2);
            assert_eq!(audio[1].data.as_ref(), [0x55; 160]);
            assert_eq!(audio[1].pts, Timestamp::from_millis(20));
        }
    }

    #[test]
    fn rejects_descriptions_without_a_supported_stream() {
        // Arrange
        let description =
            SessionDescription::parse("m=audio 5006 RTP/AVP 9\na=rtpmap:9 G722/8000\n").unwrap();
        let (_, mut duplicated) = mux(&source_events());
        duplicated.media[1].payload_type = duplicated.media[0].payload_type;

        // Act / Assert
        assert!(Demuxer::new(&description).is_err());
        assert!(Demuxer::new(&duplicated).is_err());
    }

    mod properties {
        use bytes::Bytes;
        use proptest::{collection::vec, prelude::*};

        use super::{BASE_TIME_US, at_micros, demux, mux, report_at, source_events};
        use crate::{
            aac::AudioSpecificConfig,
            h264::annexb::with_start_codes,
            rtp::{
                muxer::{MAX_PAYLOAD, StreamPacket, VIDEO_CLOCK_RATE},
                packet::{HEADER_LENGTH, Header},
                sdp::{MediaKind, SessionDescription},
            },
            sample::{AudioConfig, AudioSample, MediaEvent, StreamSet, Timestamp, VideoSample},
            test_support::{
                FIXTURE_PPS, FIXTURE_SPS, audio_samples, fixture_video_config, video_samples,
            },
        };

        const IDR_HEADER: u8 = 0x65;
        /// Non-IDR slice headers of each nal_ref_idc an FU-A indicator copies.
        const NON_IDR_HEADERS: [u8; 3] = [0x41, 0x21, 0x01];

        /// `length` bytes, none of them zero, so a NAL unit holds no start
        /// code and ends in no zero byte. Their 255-byte period does not
        /// divide a fragment, so fragments out of order read differently.
        fn pattern(length: usize, seed: u8) -> impl Iterator<Item = u8> {
            (0..length).map(move |index| ((seed as usize + index) % 255) as u8 + 1)
        }

        fn nal_length() -> impl Strategy<Value = usize> {
            prop_oneof![
                1..=16usize,
                1_197..=1_203usize,
                (1..=4usize, 0..=6usize)
                    .prop_map(|(fragments, delta)| 1 + 1_198 * fragments + delta - 3),
                1..=6_000usize,
            ]
        }

        fn aac_length() -> impl Strategy<Value = usize> {
            prop_oneof![
                1..=16usize,
                (1..=6usize, 0..=6usize)
                    .prop_map(|(fragments, delta)| 1_196 * fragments + delta - 3),
                8_188..=8_191usize,
                1..=8_191usize,
            ]
        }

        fn video(start: u64) -> impl Strategy<Value = Vec<(VideoSample, Bytes)>> {
            let slice = (nal_length(), any::<u8>(), 0..NON_IDR_HEADERS.len());
            let frame = (
                1..=100_000u64,
                any::<bool>(),
                any::<bool>(),
                vec(slice, 1..4),
            );
            vec(frame, 1..12).prop_map(move |frames| {
                let mut pts = start;
                frames
                    .into_iter()
                    .map(|(step, is_keyframe, in_band, slices)| {
                        let slices: Vec<Vec<u8>> = slices
                            .into_iter()
                            .map(|(length, seed, reference)| {
                                let header = if is_keyframe {
                                    IDR_HEADER
                                } else {
                                    NON_IDR_HEADERS[reference]
                                };
                                std::iter::once(header)
                                    .chain(pattern(length - 1, seed))
                                    .collect()
                            })
                            .collect();
                        let slices = slices.iter().map(Vec::as_slice);
                        let parameter_sets = [&FIXTURE_SPS[..], &FIXTURE_PPS];
                        let played = if is_keyframe {
                            with_start_codes(parameter_sets.into_iter().chain(slices.clone()))
                        } else {
                            with_start_codes(slices.clone())
                        };
                        let sample = VideoSample {
                            data: if in_band {
                                played.clone()
                            } else {
                                with_start_codes(slices)
                            },
                            is_keyframe,
                            pts: Timestamp::from_micros(pts),
                            dts: Timestamp::from_micros(pts),
                        };
                        pts += step;
                        (sample, played)
                    })
                    .collect()
            })
        }

        fn audio(start: u64) -> impl Strategy<Value = Vec<AudioSample>> {
            vec((1..=100_000u64, aac_length(), any::<u8>()), 1..12).prop_map(move |frames| {
                let mut pts = start;
                frames
                    .into_iter()
                    .map(|(step, length, seed)| {
                        let sample = AudioSample {
                            data: pattern(length, seed).collect(),
                            pts: Timestamp::from_micros(pts),
                            audio_level: None,
                        };
                        pts += step;
                        sample
                    })
                    .collect()
            })
        }

        #[derive(Debug)]
        struct Media {
            video: Vec<(VideoSample, Bytes)>,
            audio: Vec<AudioSample>,
            audio_config: AudioSpecificConfig,
        }

        fn media() -> impl Strategy<Value = Media> {
            let sample_rate = prop_oneof![Just(48_000u32), Just(44_100), Just(16_000)];
            (0..100_000_000_000u64, sample_rate).prop_flat_map(|(start, sample_rate)| {
                (video(start), audio(start)).prop_map(move |(video, audio)| Media {
                    video,
                    audio,
                    audio_config: AudioSpecificConfig::new(2, sample_rate, 1),
                })
            })
        }

        fn stream_start() -> impl Strategy<Value = (u16, u32)> {
            (
                prop_oneof![u16::MAX - 64..=u16::MAX, any::<u16>()],
                prop_oneof![u32::MAX - 100_000..=u32::MAX, any::<u32>()],
            )
        }

        fn muxed(
            media: &Media,
            starts: [(u16, u32); 2],
        ) -> (Vec<StreamPacket>, SessionDescription) {
            let mut events = vec![
                MediaEvent::Streams(StreamSet {
                    has_video: true,
                    has_audio: true,
                }),
                MediaEvent::VideoConfig(fixture_video_config()),
                MediaEvent::AudioConfig(AudioConfig::Aac(media.audio_config.clone())),
            ];
            let mut samples: Vec<MediaEvent> = media
                .video
                .iter()
                .map(|(sample, _)| MediaEvent::Video(sample.clone()))
                .chain(media.audio.iter().cloned().map(MediaEvent::Audio))
                .collect();
            samples.sort_by_key(|event| match event {
                MediaEvent::Video(sample) => sample.pts,
                MediaEvent::Audio(sample) => sample.pts,
                _ => Timestamp::ZERO,
            });
            events.extend(samples);
            let (mut packets, description) = mux(&events);
            for (kind, (sequence_number, timestamp)) in
                [MediaKind::Video, MediaKind::Audio].into_iter().zip(starts)
            {
                let mut shift = None;
                for packet in packets.iter_mut().filter(|packet| packet.kind == kind) {
                    let (header, payload) = Header::parse(&packet.data).unwrap();
                    let (sequence_shift, timestamp_shift) = *shift.get_or_insert((
                        sequence_number.wrapping_sub(header.sequence_number),
                        timestamp.wrapping_sub(header.timestamp),
                    ));
                    packet.data = Header {
                        sequence_number: header.sequence_number.wrapping_add(sequence_shift),
                        timestamp: header.timestamp.wrapping_add(timestamp_shift),
                        ..header
                    }
                    .encode(payload);
                }
            }
            (packets, description)
        }

        fn on_rtp_clock(pts: Timestamp, first: Timestamp, clock_rate: u32) -> Timestamp {
            Timestamp::from_ticks(pts.ticks(clock_rate) - first.ticks(clock_rate), clock_rate)
        }

        fn expected_video(media: &Media) -> Vec<VideoSample> {
            let first = media.video[0].0.pts;
            media
                .video
                .iter()
                .map(|(sample, played)| {
                    let pts = on_rtp_clock(sample.pts, first, VIDEO_CLOCK_RATE);
                    VideoSample {
                        data: played.clone(),
                        is_keyframe: sample.is_keyframe,
                        pts,
                        dts: pts,
                    }
                })
                .collect()
        }

        fn expected_audio(media: &Media) -> Vec<AudioSample> {
            let first = media.audio[0].pts;
            let clock_rate = media.audio_config.sample_rate;
            media
                .audio
                .iter()
                .map(|sample| AudioSample {
                    pts: on_rtp_clock(sample.pts, first, clock_rate),
                    ..sample.clone()
                })
                .collect()
        }

        fn swap_adjacent(packets: Vec<StreamPacket>, swaps: &[bool]) -> Vec<StreamPacket> {
            [MediaKind::Video, MediaKind::Audio]
                .into_iter()
                .flat_map(|kind| {
                    let mut stream: Vec<StreamPacket> = packets
                        .iter()
                        .filter(|packet| packet.kind == kind)
                        .cloned()
                        .collect();
                    let mut index = 1;
                    while index + 1 < stream.len() {
                        if swaps.get(index).copied().unwrap_or(false) {
                            stream.swap(index, index + 1);
                            index += 2;
                        } else {
                            index += 1;
                        }
                    }
                    stream
                })
                .collect()
        }

        proptest! {
            #[test]
            fn demuxing_muxed_samples_gives_them_back(
                media in media(),
                video_start in stream_start(),
                audio_start in stream_start(),
            ) {
                // Arrange
                let (packets, description) = muxed(&media, [video_start, audio_start]);

                // Act
                let (events, discontinuities) = demux(&packets, &description);

                // Assert
                prop_assert!(packets.iter().all(|packet| packet.data.len() <= HEADER_LENGTH + MAX_PAYLOAD));
                prop_assert_eq!(discontinuities, 0);
                prop_assert_eq!(video_samples(&events).into_iter().cloned().collect::<Vec<_>>(), expected_video(&media));
                prop_assert_eq!(audio_samples(&events).into_iter().cloned().collect::<Vec<_>>(), expected_audio(&media));
            }

            #[test]
            fn demuxing_gives_the_samples_back_when_adjacent_packets_swap(
                media in media(),
                video_start in stream_start(),
                audio_start in stream_start(),
                swaps in vec(any::<bool>(), 0..256),
            ) {
                // Arrange
                let (packets, description) = muxed(&media, [video_start, audio_start]);
                let packets = swap_adjacent(packets, &swaps);

                // Act
                let (events, discontinuities) = demux(&packets, &description);

                // Assert
                prop_assert_eq!(discontinuities, 0);
                prop_assert_eq!(video_samples(&events).into_iter().cloned().collect::<Vec<_>>(), expected_video(&media));
                prop_assert_eq!(audio_samples(&events).into_iter().cloned().collect::<Vec<_>>(), expected_audio(&media));
            }

            #[test]
            fn aligned_pts_difference_matches_capture_difference(
                video_arrival_us in 0..=200_000i64,
                audio_arrival_us in 0..=700_000i64,
                video_report_delay_us in -500_000..=900_000i64,
                audio_report_delay_us in -500_000..=900_000i64,
                capture_offset_us in -5_000_000..=5_000_000i64,
            ) {
                // Arrange: both streams start within the 1 s hold; video was captured at BASE_TIME_US and audio capture_offset_us from it
                let (packets, description) = mux(&source_events());
                let origin_us = 5_000_000i64;
                let video_first_arrival = at_micros(origin_us + video_arrival_us);
                let audio_first_arrival = at_micros(origin_us + audio_arrival_us);
                let wallclock = |offset_us: i64| {
                    Timestamp::from_micros((BASE_TIME_US as i128 + offset_us as i128) as u64)
                };
                let video_report = report_at(&packets, MediaKind::Video, wallclock(0));
                let audio_report = report_at(&packets, MediaKind::Audio, wallclock(capture_offset_us));
                let video_report_at = at_micros(
                    origin_us + video_arrival_us + video_report_delay_us,
                );
                let audio_report_at = at_micros(
                    origin_us + audio_arrival_us + audio_report_delay_us,
                );
                #[derive(Clone, Copy)]
                enum Step {
                    VideoPacket,
                    AudioPacket,
                    VideoReport,
                    AudioReport,
                }
                let mut schedule: Vec<(Timestamp, Step, Option<Bytes>)> = Vec::new();
                let mut video_index = 0u64;
                let mut audio_index = 0u64;
                for packet in &packets {
                    let index = match packet.kind {
                        MediaKind::Video => {
                            video_index += 1;
                            video_index - 1
                        }
                        MediaKind::Audio => {
                            audio_index += 1;
                            audio_index - 1
                        }
                    };
                    let first = match packet.kind {
                        MediaKind::Video => video_first_arrival,
                        MediaKind::Audio => audio_first_arrival,
                    };
                    let step = match packet.kind {
                        MediaKind::Video => Step::VideoPacket,
                        MediaKind::Audio => Step::AudioPacket,
                    };
                    schedule.push((
                        first.saturating_add(Timestamp::from_micros(index * 10_000)),
                        step,
                        Some(packet.data.clone()),
                    ));
                }
                schedule.push((video_report_at, Step::VideoReport, Some(video_report)));
                schedule.push((audio_report_at, Step::AudioReport, Some(audio_report)));
                schedule.sort_by_key(|(at, _, _)| *at);

                // Act
                let mut demuxer = crate::rtp::Demuxer::new(&description).unwrap();
                let mut events = Vec::new();
                for (at, step, datagram) in schedule {
                    let datagram = datagram.expect("every step has a datagram");
                    match step {
                        Step::VideoPacket | Step::AudioPacket => {
                            events.extend(demuxer.push_arrived(&datagram, at).unwrap());
                        }
                        Step::VideoReport | Step::AudioReport => {
                            events.extend(demuxer.push_rtcp(&datagram, at).unwrap());
                        }
                    }
                }
                events.extend(demuxer.finish().unwrap());

                // Assert
                let video = video_samples(&events);
                let audio = audio_samples(&events);
                prop_assert!(!video.is_empty());
                prop_assert!(!audio.is_empty());
                prop_assert_eq!(
                    audio[0].pts.micros() as i128 - video[0].pts.micros() as i128,
                    capture_offset_us as i128
                );
            }
        }
    }
}
