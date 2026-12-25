use anyhow::{Result, ensure};
use bytes::{BufMut, Bytes, BytesMut};

use crate::{
    h264::{
        annexb::{nal_units, with_start_codes},
        avcc::length_prefixed,
    },
    sample::{MediaEvent, Timestamp, VideoConfig, VideoSample},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalKind {
    KeyframeSlice,
    /// A parameter set, by the index of its kind in
    /// `NalDecoderConfig::parameter_sets`.
    ParameterSet(usize),
    AccessUnitDelimiter,
    Other,
}

/// What the parameter sets kept for one stream may total. Real ones are tens to
/// hundreds of bytes, and every keyframe that lacks them gets a copy of all.
const MAX_PARAMETER_SET_BYTES: usize = 64 * 1024;

pub trait NalDecoderConfig: Clone + PartialEq + Into<VideoConfig> {
    /// The most sets of each kind, in the order `parameter_sets` gives: the
    /// IDs the codec has, or fewer where the record's count field holds fewer.
    const MAX_PARAMETER_SETS: &'static [usize];
    /// The index, in `parameter_sets`, of the kind a keyframe that can be
    /// decoded on its own carries.
    const SEQUENCE_PARAMETER_SET: usize;

    fn nal_kind(nal: &[u8]) -> NalKind;

    fn is_slice(nal: &[u8]) -> bool;

    /// Whether `nal` starts a new access unit, given that the current one
    /// already holds a slice.
    fn starts_access_unit(nal: &[u8]) -> bool;

    /// Rejects a stream of another codec, which reads as NAL units this one
    /// does not support.
    fn ensure_supported(nal: &[u8]) -> Result<()>;

    /// `sets` holds one list per kind, in the order `parameter_sets` gives.
    fn from_parameter_sets(sets: Vec<Vec<Bytes>>) -> Result<Self>;

    /// One list per kind, in the order a decoder needs them.
    fn parameter_sets(&self) -> Vec<&[Bytes]>;

    fn parse(data: &[u8]) -> Result<Self>;

    fn nal_length_size(&self) -> u8;

    fn parameter_sets_annexb(&self) -> Bytes {
        with_start_codes(
            self.parameter_sets()
                .into_iter()
                .flatten()
                .map(|set| set.as_ref()),
        )
    }

    /// Keyframes must be decodable on their own, so a keyframe that carries no
    /// sequence parameter set gets the record's parameter sets. They follow an
    /// access unit delimiter, which H.264 §7.4.1.2.3 and H.265 §7.4.2.4.4
    /// require to stay first.
    fn with_parameter_sets(&self, annexb: Bytes) -> Bytes {
        let units: Vec<&[u8]> = nal_units(&annexb).collect();
        if units
            .iter()
            .any(|nal| Self::nal_kind(nal) == NalKind::ParameterSet(Self::SEQUENCE_PARAMETER_SET))
        {
            return annexb;
        }
        let parameter_sets = self.parameter_sets_annexb();
        let Some((delimiter, rest)) = units
            .split_first()
            .filter(|(first, _)| Self::nal_kind(first) == NalKind::AccessUnitDelimiter)
        else {
            return Bytes::from([parameter_sets.as_ref(), &annexb].concat());
        };
        with_start_codes(
            [*delimiter]
                .into_iter()
                .chain(nal_units(&parameter_sets))
                .chain(rest.iter().copied()),
        )
    }

    /// Converts Annex-B to an MP4 sample with `nal_length_size`-byte length
    /// prefixes; its sample entry holds the omitted parameter sets.
    fn sample_without_parameter_sets(annexb: &[u8], nal_length_size: usize) -> Bytes {
        let nals = nal_units(annexb)
            .filter(|nal| !matches!(Self::nal_kind(nal), NalKind::ParameterSet(_)));
        length_prefixed(nals, nal_length_size)
    }
}

fn ensure_parameter_set_limit(count: usize, max_count: usize, bytes: usize) -> Result<()> {
    ensure!(
        count <= max_count,
        "more than {max_count} parameter sets of one kind"
    );
    ensure!(
        bytes <= MAX_PARAMETER_SET_BYTES,
        "parameter sets exceed {MAX_PARAMETER_SET_BYTES} bytes"
    );
    Ok(())
}

/// `total_bytes` adds up the sets read from one record.
pub(crate) fn read_parameter_sets(
    data: &[u8],
    offset: &mut usize,
    count: usize,
    max_count: usize,
    total_bytes: &mut usize,
) -> Result<Vec<Bytes>> {
    (0..count)
        .map(|_| {
            let set = read_parameter_set(data, offset)?;
            *total_bytes += set.len();
            ensure_parameter_set_limit(count, max_count, *total_bytes)?;
            Ok(Bytes::copy_from_slice(set))
        })
        .collect()
}

pub(crate) fn read_parameter_set<'a>(data: &'a [u8], offset: &mut usize) -> Result<&'a [u8]> {
    let length = read_record(data, offset, 2)?;
    let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
    read_record(data, offset, length)
}

pub(crate) fn put_parameter_sets(out: &mut BytesMut, sets: &[Bytes]) {
    for set in sets {
        out.put_u16(set.len() as u16);
        out.put_slice(set);
    }
}

pub(crate) fn read_record<'a>(
    data: &'a [u8],
    offset: &mut usize,
    length: usize,
) -> Result<&'a [u8]> {
    let bytes = data
        .get(*offset..*offset + length)
        .ok_or_else(|| anyhow::anyhow!("decoder configuration record truncated"))?;
    *offset += length;
    Ok(bytes)
}

pub struct ParameterSetTracker<C> {
    sets: Vec<Vec<Bytes>>,
    config: Option<C>,
}

pub struct TrackedAccessUnit<C> {
    pub data: Bytes,
    pub is_keyframe: bool,
    pub config_changed: Option<C>,
}

impl<C: NalDecoderConfig> TrackedAccessUnit<C> {
    /// The `VideoConfig` first when the parameter sets changed, then the
    /// sample.
    pub fn into_events(self, pts: Timestamp, dts: Timestamp) -> Vec<MediaEvent> {
        let config = self
            .config_changed
            .map(|config| MediaEvent::VideoConfig(config.into()));
        let sample = MediaEvent::Video(VideoSample {
            data: self.data,
            is_keyframe: self.is_keyframe,
            pts,
            dts,
        });
        config.into_iter().chain([sample]).collect()
    }
}

impl<C: NalDecoderConfig> Default for ParameterSetTracker<C> {
    fn default() -> Self {
        Self {
            sets: vec![Vec::new(); C::MAX_PARAMETER_SETS.len()],
            config: None,
        }
    }
}

impl<C: NalDecoderConfig> ParameterSetTracker<C> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts with parameter sets announced out of band, so a keyframe that
    /// arrives without them is still completed and the configuration is not
    /// reported again unless the in-band sets differ.
    pub fn from_record(record: &C) -> Self {
        Self {
            sets: record
                .parameter_sets()
                .into_iter()
                .map(<[Bytes]>::to_vec)
                .collect(),
            config: Some(record.clone()),
        }
    }

    /// Takes in the parameter sets `annexb` carries and returns it as an
    /// access unit, with the known parameter sets on a keyframe that lacks
    /// them. `None` when it holds no slice (parameter sets, SEI or an access
    /// unit delimiter alone); the configuration its parameter sets make is
    /// reported with the next access unit that holds a slice.
    pub fn track(&mut self, annexb: &[u8]) -> Result<Option<TrackedAccessUnit<C>>> {
        let nals: Vec<&[u8]> = nal_units(annexb).collect();
        let mut has_slice = false;
        let mut is_keyframe = false;
        let mut inline: Vec<Vec<Bytes>> = vec![Vec::new(); C::MAX_PARAMETER_SETS.len()];
        let mut inline_bytes = 0;
        for nal in &nals {
            has_slice |= C::is_slice(nal);
            match C::nal_kind(nal) {
                NalKind::KeyframeSlice => is_keyframe = true,
                NalKind::ParameterSet(kind) => {
                    // Some encoders repeat the sets before every slice.
                    if inline[kind].iter().any(|set| set.as_ref() == *nal) {
                        continue;
                    }
                    inline_bytes += nal.len();
                    ensure_parameter_set_limit(
                        inline[kind].len() + 1,
                        C::MAX_PARAMETER_SETS[kind],
                        inline_bytes,
                    )?;
                    inline[kind].push(Bytes::copy_from_slice(nal));
                }
                NalKind::AccessUnitDelimiter | NalKind::Other => {}
            }
        }
        let kept_bytes = self
            .sets
            .iter()
            .zip(&inline)
            .flat_map(|(known, inline)| if inline.is_empty() { known } else { inline })
            .map(Bytes::len)
            .sum::<usize>();
        ensure!(
            kept_bytes <= MAX_PARAMETER_SET_BYTES,
            "parameter sets exceed {MAX_PARAMETER_SET_BYTES} bytes"
        );
        for (known, inline) in self.sets.iter_mut().zip(inline) {
            if !inline.is_empty() {
                *known = inline;
            }
        }
        if !has_slice {
            return Ok(None);
        }
        let mut config_changed = None;
        if self.sets.iter().all(|sets| !sets.is_empty()) {
            let config = C::from_parameter_sets(self.sets.clone())?;
            if self.config.as_ref() != Some(&config) {
                self.config = Some(config.clone());
                config_changed = Some(config);
            }
        }
        let data = with_start_codes(nals);
        let data = match &self.config {
            Some(config) if is_keyframe => config.with_parameter_sets(data),
            _ => data,
        };
        Ok(Some(TrackedAccessUnit {
            data,
            is_keyframe,
            config_changed,
        }))
    }
}
