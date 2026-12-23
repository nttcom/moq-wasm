use bytes::Bytes;

use crate::{
    aac::{self, AudioSpecificConfig},
    h264::{
        AvcDecoderConfigurationRecord,
        annexb::{nal_units, with_start_codes},
        avcc::length_prefixed,
    },
    hevc::{self, HevcDecoderConfigurationRecord},
    loc,
    mp4::{ProgressiveMp4, parse_atom_header},
    mpegts::parser::{PACKET_SIZE, SYNC_BYTE},
    sample::{
        AudioConfig, AudioSample, MediaEvent, StreamSet, Timestamp, VideoConfig, VideoSample,
    },
};

pub(crate) const FIXTURE_TS: &[u8] = include_bytes!("../fixtures/testsrc.ts");
pub(crate) const FIXTURE_FLV: &[u8] = include_bytes!("../fixtures/testsrc.flv");
pub(crate) const FIXTURE_MP4: &[u8] = include_bytes!("../fixtures/testsrc.mp4");
pub(crate) const FIXTURE_PROGRESSIVE_MP4: &[u8] =
    include_bytes!("../fixtures/testsrc_progressive.mp4");
pub(crate) const FIXTURE_MP3_MP4: &[u8] = include_bytes!("../fixtures/testsrc_mp3.mp4");
/// Two 64x48 4:2:0 frames each, a keyframe and an inter frame, as ffmpeg
/// writes them with libvpx, libvpx-vp9 and libaom-av1.
pub(crate) const FIXTURE_VP8_IVF: &[u8] = include_bytes!("../fixtures/testsrc_vp8.ivf");
pub(crate) const FIXTURE_VP9_IVF: &[u8] = include_bytes!("../fixtures/testsrc_vp9.ivf");
pub(crate) const FIXTURE_AV1_IVF: &[u8] = include_bytes!("../fixtures/testsrc_av1.ivf");

/// Two 64x48 4:2:0 frames as ffmpeg writes them with libx265: an IDR picture
/// after its VPS, SPS and PPS, then an inter frame.
pub(crate) const FIXTURE_HEVC: &[u8] = include_bytes!("../fixtures/testsrc_hevc.h265");
/// The `hvcC` payload ffmpeg writes when it remuxes `FIXTURE_HEVC` to MP4.
pub(crate) const FIXTURE_HVCC: &[u8] = &[
    0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1e, 0xf0, 0x00, 0xfc,
    0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0f, 0x03, 0xa0, 0x00, 0x01, 0x00, 0x18, 0x40, 0x01, 0x0c, 0x01,
    0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
    0x1e, 0x92, 0x80, 0x90, 0xa1, 0x00, 0x01, 0x00, 0x27, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00,
    0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x20, 0x83, 0x16, 0x59,
    0x2a, 0xe4, 0xca, 0xf0, 0x16, 0x80, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x0f, 0x04,
    0xa2, 0x00, 0x01, 0x00, 0x06, 0x44, 0x01, 0xc1, 0x73, 0xd0, 0x89,
];
const HEVC_IDR_SLICE: u8 = 20;
const HEVC_TRAILING_SLICE: u8 = 1;

pub(crate) fn hevc_fixture_nal(nal_unit_type: u8) -> Bytes {
    nal_units(FIXTURE_HEVC)
        .find(|nal| hevc::nal::nal_unit_type(nal) == Some(nal_unit_type))
        .map(Bytes::copy_from_slice)
        .unwrap()
}

pub(crate) fn hevc_fixture_record() -> HevcDecoderConfigurationRecord {
    HevcDecoderConfigurationRecord::from_parameter_sets(
        vec![hevc_fixture_nal(hevc::nal::VPS)],
        vec![hevc_fixture_nal(hevc::nal::SPS)],
        vec![hevc_fixture_nal(hevc::nal::PPS)],
    )
    .unwrap()
}

pub(crate) fn hevc_keyframe_annexb() -> Bytes {
    with_start_codes(
        [
            hevc::nal::VPS,
            hevc::nal::SPS,
            hevc::nal::PPS,
            HEVC_IDR_SLICE,
        ]
        .map(hevc_fixture_nal)
        .iter()
        .map(|nal| nal.as_ref()),
    )
}

pub(crate) fn hevc_delta_frame_annexb() -> Bytes {
    with_start_codes([&hevc_fixture_nal(HEVC_TRAILING_SLICE)[..]])
}

pub(crate) const FIXTURE_SPS: [u8; 24] = [
    0x67, 0x42, 0xd0, 0x0b, 0xda, 0x0a, 0x37, 0xe4, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
    0x00, 0x03, 0x00, 0x78, 0x3c, 0x48, 0x9a, 0x80,
];
pub(crate) const FIXTURE_PPS: [u8; 4] = [0x68, 0xce, 0x3c, 0x80];
pub(crate) const IDR_SLICE: [u8; 3] = [0x65, 0x88, 0x84];
pub(crate) const NON_IDR_SLICE: [u8; 3] = [0x41, 0x9a, 0x22];

pub(crate) fn fixture_record() -> AvcDecoderConfigurationRecord {
    AvcDecoderConfigurationRecord::from_parameter_sets(
        vec![Bytes::from_static(&FIXTURE_SPS)],
        vec![Bytes::from_static(&FIXTURE_PPS)],
    )
    .unwrap()
}

pub(crate) fn fixture_video_config() -> VideoConfig {
    VideoConfig::Avc(fixture_record())
}

pub(crate) fn keyframe_annexb() -> Bytes {
    with_start_codes([&FIXTURE_SPS[..], &FIXTURE_PPS, &IDR_SLICE])
}

pub(crate) fn keyframe_sample(pts: Timestamp) -> VideoSample {
    VideoSample {
        data: keyframe_annexb(),
        is_keyframe: true,
        pts,
        dts: pts,
    }
}

pub(crate) fn delta_frame_annexb() -> Bytes {
    with_start_codes([&NON_IDR_SLICE[..]])
}

pub(crate) fn mono_48k() -> AudioSpecificConfig {
    AudioSpecificConfig::new(2, 48_000, 1)
}

pub(crate) fn h264_aac_configs() -> Vec<MediaEvent> {
    vec![
        MediaEvent::Streams(StreamSet {
            has_video: true,
            has_audio: true,
        }),
        MediaEvent::VideoConfig(fixture_video_config()),
        MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k())),
    ]
}

pub(crate) fn video_event(dts_ms: u64, is_keyframe: bool) -> MediaEvent {
    MediaEvent::Video(VideoSample {
        data: if is_keyframe {
            keyframe_annexb()
        } else {
            delta_frame_annexb()
        },
        is_keyframe,
        pts: Timestamp::from_millis(dts_ms + 40),
        dts: Timestamp::from_millis(dts_ms),
    })
}

pub(crate) fn audio_event(pts_ms: u64) -> MediaEvent {
    MediaEvent::Audio(AudioSample {
        data: Bytes::from_static(&[0xDE, 0xAD]),
        pts: Timestamp::from_millis(pts_ms),
        audio_level: None,
    })
}

pub(crate) fn annexb_to_avcc(data: &[u8], nal_length_size: usize) -> Bytes {
    length_prefixed(nal_units(data), nal_length_size)
}

pub(crate) fn adts_frame(payload: &[u8]) -> Vec<u8> {
    aac::adts::frame(&mono_48k(), payload)
        .expect("ADTS signals AAC-LC at 48 kHz")
        .to_vec()
}

pub(crate) fn video_samples(events: &[MediaEvent]) -> Vec<&VideoSample> {
    events
        .iter()
        .filter_map(|event| match event {
            MediaEvent::Video(sample) => Some(sample),
            _ => None,
        })
        .collect()
}

pub(crate) fn audio_samples(events: &[MediaEvent]) -> Vec<&AudioSample> {
    events
        .iter()
        .filter_map(|event| match event {
            MediaEvent::Audio(sample) => Some(sample),
            _ => None,
        })
        .collect()
}

pub(crate) fn count_events(events: &[MediaEvent], matches: impl Fn(&MediaEvent) -> bool) -> usize {
    events.iter().filter(|event| matches(event)).count()
}

pub(crate) fn ts_packet(
    pid: u16,
    payload_unit_start: bool,
    counter: u8,
    payload: &[u8],
) -> Vec<u8> {
    assert!(payload.len() <= PACKET_SIZE - 4);
    let stuffing = PACKET_SIZE - 4 - payload.len();
    let adaptation_field_control = if stuffing == 0 { 0b01 } else { 0b11 };
    let mut packet = vec![
        SYNC_BYTE,
        (payload_unit_start as u8) << 6 | (pid >> 8) as u8,
        pid as u8,
        adaptation_field_control << 4 | counter,
    ];
    if stuffing > 0 {
        let adaptation_length = stuffing - 1;
        packet.push(adaptation_length as u8);
        if adaptation_length > 0 {
            packet.push(0x00);
            packet.extend(std::iter::repeat_n(0xFF, adaptation_length - 1));
        }
    }
    packet.extend_from_slice(payload);
    packet
}

#[derive(Default)]
pub(crate) struct TsStreamBuilder {
    bytes: Vec<u8>,
    counters: std::collections::HashMap<u16, u8>,
}

impl TsStreamBuilder {
    pub(crate) fn push(&mut self, pid: u16, payload: &[u8]) -> &mut Self {
        for (index, chunk) in payload.chunks(PACKET_SIZE - 4).enumerate() {
            let counter = self.counters.entry(pid).or_default();
            self.bytes
                .extend(ts_packet(pid, index == 0, *counter, chunk));
            *counter = (*counter + 1) & 0x0F;
        }
        self
    }

    pub(crate) fn packet_count(&self) -> usize {
        self.bytes.len() / PACKET_SIZE
    }

    pub(crate) fn without_packet(&self, index: usize) -> Vec<u8> {
        let mut bytes = self.bytes.clone();
        bytes.drain(index * PACKET_SIZE..(index + 1) * PACKET_SIZE);
        bytes
    }

    pub(crate) fn with_packet_repeated(&self, index: usize) -> Vec<u8> {
        let mut bytes = self.bytes.clone();
        let packet = bytes[index * PACKET_SIZE..(index + 1) * PACKET_SIZE].to_vec();
        bytes.splice((index + 1) * PACKET_SIZE..(index + 1) * PACKET_SIZE, packet);
        bytes
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        self.bytes.clone()
    }
}

fn psi_section(table_id: u8, body: &[u8]) -> Vec<u8> {
    let section_length = 5 + body.len() + 4;
    let mut section = vec![0x00];
    section.push(table_id);
    section.push(0xB0 | (section_length >> 8) as u8);
    section.push(section_length as u8);
    section.extend_from_slice(&[0x00, 0x01, 0xC1, 0x00, 0x00]);
    section.extend_from_slice(body);
    section.extend_from_slice(&[0, 0, 0, 0]);
    section
}

pub(crate) fn pat_section(pmt_pid: u16) -> Vec<u8> {
    psi_section(
        0x00,
        &[0x00, 0x01, 0xE0 | (pmt_pid >> 8) as u8, pmt_pid as u8],
    )
}

pub(crate) fn pmt_section(streams: &[(u16, u8)]) -> Vec<u8> {
    let mut body = vec![0xE1, 0x00, 0xF0, 0x00];
    for (pid, stream_type) in streams {
        body.push(*stream_type);
        body.push(0xE0 | (pid >> 8) as u8);
        body.push(*pid as u8);
        body.extend_from_slice(&[0xF0, 0x00]);
    }
    psi_section(0x02, &body)
}

fn pes_timestamp(prefix: u8, ticks: u64) -> [u8; 5] {
    [
        prefix << 4 | ((ticks >> 29) as u8 & 0x0E) | 1,
        (ticks >> 22) as u8,
        ((ticks >> 14) as u8 & 0xFE) | 1,
        (ticks >> 7) as u8,
        ((ticks << 1) as u8) | 1,
    ]
}

pub(crate) fn pes_packet(stream_id: u8, pts: u64, dts: Option<u64>, payload: &[u8]) -> Vec<u8> {
    let mut header_data = pes_timestamp(if dts.is_some() { 0x3 } else { 0x2 }, pts).to_vec();
    if let Some(dts) = dts {
        header_data.extend(pes_timestamp(0x1, dts));
    }
    let mut pes = vec![0x00, 0x00, 0x01, stream_id, 0x00, 0x00, 0x80];
    pes.push(if dts.is_some() { 0xC0 } else { 0x80 });
    pes.push(header_data.len() as u8);
    pes.extend(header_data);
    pes.extend_from_slice(payload);
    pes
}

/// The frame payloads of an IVF file: a header whose length is at byte 6,
/// then frames each prefixed by a 4-byte size and an 8-byte timestamp.
pub(crate) fn ivf_frames(file: &[u8]) -> Vec<Bytes> {
    let mut position = u16::from_le_bytes([file[6], file[7]]) as usize;
    let mut frames = Vec::new();
    while position < file.len() {
        let size = u32::from_le_bytes(file[position..position + 4].try_into().unwrap()) as usize;
        position += 12;
        frames.push(Bytes::copy_from_slice(&file[position..position + size]));
        position += size;
    }
    frames
}

pub(crate) fn ivf_events(codec: loc::VideoCodec, fixture: &[u8]) -> Vec<MediaEvent> {
    loc_events(codec, ivf_frames(fixture))
}

pub(crate) fn hevc_events() -> Vec<MediaEvent> {
    loc_events(
        loc::VideoCodec::H265,
        vec![hevc_keyframe_annexb(), hevc_delta_frame_annexb()],
    )
}

fn loc_events(codec: loc::VideoCodec, payloads: Vec<Bytes>) -> Vec<MediaEvent> {
    let mut demuxer = loc::Demuxer::video(codec);
    let mut events = Vec::new();
    for (index, payload) in payloads.into_iter().enumerate() {
        let object = loc::LocObject {
            extensions: vec![loc::LocExtension::varint(
                loc::TIMESTAMP_ID,
                index as u64 * 33_333,
            )],
            payload,
        };
        events.extend(demuxer.push(&object).unwrap());
    }
    events
}

pub(crate) fn convert_fragmented_mp4(file: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut builder = None;
    let mut offset = 0_usize;
    while offset < file.len() {
        let header = parse_atom_header(&file[offset..], (file.len() - offset) as u64)?;
        let size = header.size as usize;
        let atom = &file[offset..offset + size];
        match &header.kind {
            b"moov" => builder = Some(ProgressiveMp4::new(atom)?),
            b"moof" => {
                let mdat_offset = offset + size;
                let mdat =
                    parse_atom_header(&file[mdat_offset..], (file.len() - mdat_offset) as u64)?;
                assert_eq!(mdat.kind, *b"mdat");
                builder
                    .as_mut()
                    .unwrap()
                    .push_fragment(atom, offset as u64, mdat.size)?;
                offset += size + mdat.size as usize;
                continue;
            }
            _ => {}
        }
        offset += size;
    }
    let plan = builder.unwrap().finish()?;
    let mut out = plan.header.to_vec();
    for range in plan.ranges {
        out.extend_from_slice(&file[range.start as usize..range.end as usize]);
    }
    Ok(out)
}

pub(crate) fn cuts() -> impl proptest::strategy::Strategy<Value = Vec<proptest::sample::Index>> {
    proptest::collection::vec(proptest::prelude::any::<proptest::sample::Index>(), 0..16)
}

pub(crate) fn push_in_chunks<T>(
    bytes: &[u8],
    cuts: &[proptest::sample::Index],
    mut push: impl FnMut(&[u8]) -> anyhow::Result<Vec<T>>,
) -> anyhow::Result<Vec<T>> {
    let mut offsets: Vec<usize> = cuts
        .iter()
        .map(|cut| cut.index(bytes.len() + 1))
        .chain([0, bytes.len()])
        .collect();
    offsets.sort_unstable();
    let mut output = Vec::new();
    for chunk in offsets.windows(2) {
        output.extend(push(&bytes[chunk[0]..chunk[1]])?);
    }
    Ok(output)
}

pub(crate) fn boundary_u32() -> impl proptest::strategy::Strategy<Value = u32> {
    use proptest::prelude::*;
    prop_oneof![
        Just(0),
        Just(1),
        Just(2),
        Just(0x7FFF_FFFF),
        Just(0x8000_0000),
        Just(u32::MAX - 1),
        Just(u32::MAX),
        0..64u32,
        any::<u32>(),
    ]
}

pub(crate) fn atom_offsets(file: &[u8], kind: &[u8; 4]) -> Vec<usize> {
    file.windows(4)
        .enumerate()
        .filter(|(position, window)| *position >= 4 && window == kind)
        .map(|(position, _)| position - 4)
        .collect()
}

pub(crate) fn atom_words(file: &[u8], offset: usize) -> impl Iterator<Item = usize> {
    let size = u32::from_be_bytes(file[offset..offset + 4].try_into().unwrap()) as usize;
    let end = (offset + size).min(file.len());
    (offset..end.saturating_sub(3)).step_by(4)
}

pub(crate) fn overwrite_words(
    file: &[u8],
    words: &[usize],
    writes: &[(proptest::sample::Index, u32)],
) -> Vec<u8> {
    let mut file = file.to_vec();
    for (word, value) in writes {
        let offset = words[word.index(words.len())];
        file[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    file
}
