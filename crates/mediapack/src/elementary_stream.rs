use anyhow::{Result, bail};
use bytes::{Bytes, BytesMut};

use crate::{
    h264::annexb::{nal_units, with_start_codes},
    parameter_sets::{NalDecoderConfig, ParameterSetTracker},
};

const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

/// Reads a raw Annex-B elementary stream in chunks of any size and returns
/// its access units in Annex-B; `C` is the decoder configuration of the
/// stream's codec. A keyframe without its parameter sets gets the last ones
/// seen.
pub struct ElementaryStreamDemuxer<C> {
    pending: BytesMut,
    /// Bytes of `pending` already scanned; no start code lies in them beyond
    /// the leading one.
    scanned: usize,
    access_unit: Vec<Bytes>,
    access_unit_has_slice: bool,
    parameter_sets: ParameterSetTracker<C>,
}

impl<C: NalDecoderConfig> Default for ElementaryStreamDemuxer<C> {
    fn default() -> Self {
        Self {
            pending: BytesMut::new(),
            scanned: 0,
            access_unit: Vec::new(),
            access_unit_has_slice: false,
            parameter_sets: ParameterSetTracker::new(),
        }
    }
}

impl<C: NalDecoderConfig> ElementaryStreamDemuxer<C> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The access units `data` completes. Fails when 16 MiB arrive without a
    /// start code, or on a NAL unit `C` does not support, such as one from a
    /// stream of another codec.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Bytes>> {
        self.pending.extend_from_slice(data);
        let complete = match last_start_code(&self.pending, self.scanned.saturating_sub(3)) {
            Some(position) => self.pending.split_to(position).freeze(),
            None => Bytes::new(),
        };
        self.scanned = self.pending.len();
        if self.pending.len() > MAX_PENDING_BYTES {
            bail!("no Annex-B start code within {MAX_PENDING_BYTES} bytes");
        }
        let mut access_units = Vec::new();
        for nal in nal_units(&complete) {
            self.push_nal(complete.slice_ref(nal), &mut access_units)?;
        }
        if self.access_unit_has_slice
            && let Some(next) = nal_units(&self.pending[..self.pending.len().min(7)]).next()
            && next.len() >= 2
            && C::starts_access_unit(next)
        {
            self.finish_access_unit(&mut access_units)?;
        }
        Ok(access_units)
    }

    /// Reports the last access unit, which no further start code completes.
    pub fn finish(&mut self) -> Result<Vec<Bytes>> {
        self.scanned = 0;
        let rest = std::mem::take(&mut self.pending).freeze();
        let mut access_units = Vec::new();
        for nal in nal_units(&rest) {
            self.push_nal(rest.slice_ref(nal), &mut access_units)?;
        }
        self.finish_access_unit(&mut access_units)?;
        Ok(access_units)
    }

    fn push_nal(&mut self, nal: Bytes, access_units: &mut Vec<Bytes>) -> Result<()> {
        C::ensure_supported(&nal)?;
        if self.access_unit_has_slice && C::starts_access_unit(&nal) {
            self.finish_access_unit(access_units)?;
        }
        self.access_unit_has_slice |= C::is_slice(&nal);
        self.access_unit.push(nal);
        Ok(())
    }

    fn finish_access_unit(&mut self, access_units: &mut Vec<Bytes>) -> Result<()> {
        let nals = std::mem::take(&mut self.access_unit);
        if !std::mem::take(&mut self.access_unit_has_slice) {
            return Ok(());
        }
        let annexb = with_start_codes(nals.iter().map(Bytes::as_ref));
        access_units.extend(self.parameter_sets.track(&annexb)?.map(|unit| unit.data));
        Ok(())
    }
}

fn last_start_code(data: &[u8], from: usize) -> Option<usize> {
    let position = from
        + data
            .get(from..)?
            .windows(3)
            .rposition(|window| window == [0, 0, 1])?;
    Some(if position > 0 && data[position - 1] == 0 {
        position - 1
    } else {
        position
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        h264::{AvcDecoderConfigurationRecord, annexb::with_start_codes},
        hevc::HevcDecoderConfigurationRecord,
        test_support::{
            FIXTURE_HEVC, FIXTURE_PPS, FIXTURE_SPS, IDR_SLICE, NON_IDR_SLICE, delta_frame_annexb,
            hevc_delta_frame_annexb, hevc_keyframe_annexb, keyframe_annexb,
        },
    };

    type ElementaryStreamDemuxer = super::ElementaryStreamDemuxer<AvcDecoderConfigurationRecord>;

    fn stream() -> Bytes {
        with_start_codes([
            &FIXTURE_SPS[..],
            &FIXTURE_PPS,
            &IDR_SLICE,
            &NON_IDR_SLICE,
            &NON_IDR_SLICE,
        ])
    }

    fn demux_in_chunks(stream: &[u8], chunk_size: usize) -> Vec<Bytes> {
        let mut demuxer = ElementaryStreamDemuxer::new();
        let mut access_units = Vec::new();
        for chunk in stream.chunks(chunk_size) {
            access_units.extend(demuxer.push(chunk).unwrap());
        }
        access_units.extend(demuxer.finish().unwrap());
        access_units
    }

    #[test]
    fn splits_a_stream_into_access_units() {
        // Arrange
        let mut demuxer = ElementaryStreamDemuxer::new();

        // Act
        let mut access_units = demuxer.push(&stream()).unwrap();
        access_units.extend(demuxer.finish().unwrap());

        // Assert
        assert_eq!(
            access_units,
            [
                keyframe_annexb(),
                delta_frame_annexb(),
                delta_frame_annexb()
            ]
        );
    }

    #[test]
    fn chunk_boundaries_do_not_change_the_access_units() {
        // Arrange
        let whole = demux_in_chunks(&stream(), usize::MAX);

        // Act
        let byte_by_byte = demux_in_chunks(&stream(), 1);

        // Assert
        assert_eq!(byte_by_byte, whole);
    }

    #[test]
    fn an_access_unit_comes_out_with_the_chunk_that_starts_the_next_one() {
        // Arrange
        let mut demuxer = ElementaryStreamDemuxer::new();
        let first = demuxer.push(&keyframe_annexb()).unwrap();

        // Act
        let second = demuxer.push(&delta_frame_annexb()).unwrap();

        // Assert
        assert!(first.is_empty());
        assert_eq!(second, [keyframe_annexb()]);
    }

    #[test]
    fn waits_for_a_whole_header_before_splitting() {
        // Arrange
        let mut demuxer = ElementaryStreamDemuxer::new();
        let next_header = with_start_codes([&FIXTURE_PPS[..1]]);

        // Act
        let first = demuxer
            .push(&[keyframe_annexb().as_ref(), &next_header].concat())
            .unwrap();
        let second = demuxer.push(&FIXTURE_PPS[1..]).unwrap();

        // Assert
        assert!(first.is_empty());
        assert_eq!(second, [keyframe_annexb()]);
    }

    #[test]
    fn groups_the_slices_of_one_picture_into_one_access_unit() {
        // Arrange: the second IDR slice continues the picture (first_mb_in_slice != 0)
        const CONTINUING_IDR_SLICE: [u8; 3] = [0x65, 0x40, 0x84];
        let stream = with_start_codes([
            &FIXTURE_SPS[..],
            &FIXTURE_PPS,
            &IDR_SLICE,
            &CONTINUING_IDR_SLICE,
            &NON_IDR_SLICE,
        ]);

        // Act
        let access_units = demux_in_chunks(&stream, usize::MAX);

        // Assert
        assert_eq!(
            access_units,
            [
                with_start_codes([
                    &FIXTURE_SPS[..],
                    &FIXTURE_PPS,
                    &IDR_SLICE,
                    &CONTINUING_IDR_SLICE
                ]),
                delta_frame_annexb(),
            ]
        );
    }

    #[test]
    fn gives_a_bare_keyframe_the_parameter_sets_seen_before() {
        // Arrange
        let stream = with_start_codes([&FIXTURE_SPS[..], &FIXTURE_PPS, &IDR_SLICE, &IDR_SLICE]);

        // Act
        let access_units = demux_in_chunks(&stream, usize::MAX);

        // Assert
        assert_eq!(access_units, [keyframe_annexb(), keyframe_annexb()]);
    }

    #[test]
    fn splits_an_h265_stream_into_access_units() {
        // Arrange
        let mut demuxer = super::ElementaryStreamDemuxer::<HevcDecoderConfigurationRecord>::new();

        // Act
        let mut access_units = demuxer.push(FIXTURE_HEVC).unwrap();
        access_units.extend(demuxer.finish().unwrap());

        // Assert
        assert_eq!(
            access_units,
            [hevc_keyframe_annexb(), hevc_delta_frame_annexb()]
        );
    }

    #[test]
    fn rejects_an_h265_stream_read_as_h264() {
        // Arrange
        let mut demuxer = ElementaryStreamDemuxer::new();

        // Act
        let result = demuxer.push(FIXTURE_HEVC);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn rejects_an_h264_stream_read_as_h265() {
        // Arrange
        let mut demuxer = super::ElementaryStreamDemuxer::<HevcDecoderConfigurationRecord>::new();

        // Act
        let result = demuxer.push(&stream());

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn rejects_data_without_a_start_code() {
        // Arrange
        let mut demuxer = ElementaryStreamDemuxer::new();
        demuxer.push(&keyframe_annexb()).unwrap();
        let garbage = vec![0xFF; MAX_PENDING_BYTES + 1];

        // Act
        let result = demuxer.push(&garbage);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn holds_16_mib_without_a_start_code_and_fails_past_them() {
        // Arrange
        let mut demuxer = ElementaryStreamDemuxer::new();

        // Act
        let within = demuxer.push(&vec![0xFF; 16 * 1024 * 1024]);
        let past = demuxer.push(&[0xFF]);

        // Assert
        assert!(within.unwrap().is_empty());
        assert!(past.is_err());
    }

    mod properties {
        use bytes::Bytes;
        use proptest::prelude::*;

        use crate::{
            elementary_stream::ElementaryStreamDemuxer,
            hevc::HevcDecoderConfigurationRecord,
            test_support::{FIXTURE_HEVC, cuts, push_in_chunks},
        };

        fn demux(cuts: &[proptest::sample::Index]) -> Vec<Bytes> {
            let mut demuxer = ElementaryStreamDemuxer::<HevcDecoderConfigurationRecord>::new();
            let mut access_units =
                push_in_chunks(FIXTURE_HEVC, cuts, |chunk| demuxer.push(chunk)).unwrap();
            access_units.extend(demuxer.finish().unwrap());
            access_units
        }

        proptest! {
            #[test]
            fn the_access_units_do_not_depend_on_how_the_input_is_chunked(cuts in cuts()) {
                // Arrange
                let whole = demux(&[]);

                // Act
                let chunked = demux(&cuts);
                let mut demuxer = ElementaryStreamDemuxer::<HevcDecoderConfigurationRecord>::new();
                let (mut pushed, mut completed) = (0, Vec::new());
                push_in_chunks(FIXTURE_HEVC, &cuts, |chunk| {
                    pushed += chunk.len();
                    completed.extend(demuxer.push(chunk)?);
                    let whole_prefix = ElementaryStreamDemuxer::<HevcDecoderConfigurationRecord>::new()
                        .push(&FIXTURE_HEVC[..pushed])?;
                    anyhow::ensure!(completed == whole_prefix, "after {pushed} bytes");
                    Ok(Vec::<Bytes>::new())
                })
                .unwrap();

                // Assert
                prop_assert_eq!(chunked, whole);
            }
        }
    }
}
