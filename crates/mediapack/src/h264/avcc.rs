use anyhow::{Context, Result, bail, ensure};
use bytes::{BufMut, Bytes, BytesMut};

use crate::{
    h264::{
        annexb::with_start_codes,
        nal::{ACCESS_UNIT_DELIMITER, IDR_SLICE, PPS, SPS, SequenceParameterSet, nal_unit_type},
    },
    parameter_sets::{NalDecoderConfig, NalKind, put_parameter_sets, read_parameter_sets},
    sample::VideoConfig,
};

/// H.264 §7.4.2 has 32 SPS and 256 PPS IDs; an `avcC` counts them in 5 and 8
/// bits.
const MAX_PARAMETER_SETS: [usize; 2] = [31, 255];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcDecoderConfigurationRecord {
    pub profile_idc: u8,
    pub profile_compatibility: u8,
    pub level_idc: u8,
    pub nal_length_size: u8,
    pub sps: Vec<Bytes>,
    pub pps: Vec<Bytes>,
}

impl AvcDecoderConfigurationRecord {
    pub fn parse(data: &[u8]) -> Result<Self> {
        ensure!(
            data.len() >= 7,
            "AVC decoder configuration record too short"
        );
        ensure!(
            data[0] == 1,
            "unsupported AVC configuration version {}",
            data[0]
        );
        let nal_length_size = (data[4] & 0b11) + 1;
        let mut offset = 6;
        let [max_sps, max_pps] = MAX_PARAMETER_SETS;
        let mut total_bytes = 0;
        let sps = read_parameter_sets(
            data,
            &mut offset,
            (data[5] & 0x1F) as usize,
            max_sps,
            &mut total_bytes,
        )?;
        ensure!(
            offset < data.len(),
            "AVC configuration record missing PPS count"
        );
        let pps_count = data[offset] as usize;
        offset += 1;
        let pps = read_parameter_sets(data, &mut offset, pps_count, max_pps, &mut total_bytes)?;
        Ok(Self {
            profile_idc: data[1],
            profile_compatibility: data[2],
            level_idc: data[3],
            nal_length_size,
            sps,
            pps,
        })
    }

    pub fn from_parameter_sets(sps: Vec<Bytes>, pps: Vec<Bytes>) -> Result<Self> {
        let first_sps = sps
            .first()
            .ok_or_else(|| anyhow::anyhow!("no SPS available"))?;
        let parsed = SequenceParameterSet::parse(first_sps)?;
        Ok(Self {
            profile_idc: parsed.profile_idc,
            profile_compatibility: parsed.constraint_flags,
            level_idc: parsed.level_idc,
            nal_length_size: 4,
            sps,
            pps,
        })
    }

    pub fn to_bytes(&self) -> Bytes {
        let mut out = BytesMut::new();
        out.put_u8(1);
        out.put_u8(self.profile_idc);
        out.put_u8(self.profile_compatibility);
        out.put_u8(self.level_idc);
        out.put_u8(0xFC | (self.nal_length_size - 1));
        out.put_u8(0xE0 | self.sps.len() as u8);
        put_parameter_sets(&mut out, &self.sps);
        out.put_u8(self.pps.len() as u8);
        put_parameter_sets(&mut out, &self.pps);
        out.freeze()
    }

    pub fn codec_string(&self) -> String {
        format!(
            "avc1.{:02X}{:02X}{:02X}",
            self.profile_idc, self.profile_compatibility, self.level_idc
        )
    }

    pub fn sequence_parameter_set(&self) -> Result<SequenceParameterSet> {
        let sps = self
            .sps
            .first()
            .ok_or_else(|| anyhow::anyhow!("no SPS in AVC configuration record"))?;
        SequenceParameterSet::parse(sps)
    }
}

impl NalDecoderConfig for AvcDecoderConfigurationRecord {
    const MAX_PARAMETER_SETS: &'static [usize] = &MAX_PARAMETER_SETS;
    const SEQUENCE_PARAMETER_SET: usize = 0;

    fn nal_kind(nal: &[u8]) -> NalKind {
        match nal_unit_type(nal) {
            Some(IDR_SLICE) => NalKind::KeyframeSlice,
            Some(SPS) => NalKind::ParameterSet(0),
            Some(PPS) => NalKind::ParameterSet(1),
            Some(ACCESS_UNIT_DELIMITER) => NalKind::AccessUnitDelimiter,
            _ => NalKind::Other,
        }
    }

    /// H.264 Table 7-1, types 1 to 5.
    fn is_slice(nal: &[u8]) -> bool {
        matches!(nal_unit_type(nal), Some(1..=5))
    }

    /// H.264 §7.4.1.2.3: an access unit delimiter, SEI, SPS, PPS or types 14
    /// to 18, or the first slice of a picture. A first slice has
    /// first_mb_in_slice 0, coded as Exp-Golomb `1`, so the top bit of the
    /// byte after the NAL header is set.
    fn starts_access_unit(nal: &[u8]) -> bool {
        if Self::is_slice(nal) {
            return nal.get(1).is_some_and(|byte| byte & 0x80 != 0);
        }
        matches!(nal_unit_type(nal), Some(6..=9 | 14..=18))
    }

    /// Data partitioning (H.264 Table 7-1, types 2 to 4) is not supported.
    fn ensure_supported(nal: &[u8]) -> Result<()> {
        if let Some(nal_unit_type @ 2..=4) = nal_unit_type(nal) {
            bail!(
                "H.264 data partitioning (NAL unit type {nal_unit_type}) is not supported; \
                 an H.265 stream reads like this"
            );
        }
        Ok(())
    }

    fn from_parameter_sets(sets: Vec<Vec<Bytes>>) -> Result<Self> {
        let [sps, pps]: [Vec<Bytes>; 2] = sets
            .try_into()
            .map_err(|_| anyhow::anyhow!("H.264 takes SPS and PPS"))?;
        Self::from_parameter_sets(sps, pps)
    }

    fn parameter_sets(&self) -> Vec<&[Bytes]> {
        vec![&self.sps, &self.pps]
    }

    fn parse(data: &[u8]) -> Result<Self> {
        Self::parse(data)
    }

    fn nal_length_size(&self) -> u8 {
        self.nal_length_size
    }
}

impl From<AvcDecoderConfigurationRecord> for VideoConfig {
    fn from(record: AvcDecoderConfigurationRecord) -> Self {
        Self::Avc(record)
    }
}

pub fn length_prefixed<'a>(
    nals: impl IntoIterator<Item = &'a [u8]>,
    nal_length_size: usize,
) -> Bytes {
    let mut out = BytesMut::new();
    for nal in nals {
        let length = (nal.len() as u32).to_be_bytes();
        out.put_slice(&length[4 - nal_length_size..]);
        out.put_slice(nal);
    }
    out.freeze()
}

pub fn avcc_to_annexb(data: &[u8], nal_length_size: usize) -> Result<Bytes> {
    ensure!(
        (1..=4).contains(&nal_length_size),
        "invalid NAL length size {nal_length_size}"
    );
    let mut nals = Vec::new();
    let mut offset = 0;
    while offset + nal_length_size <= data.len() {
        let mut length_bytes = [0_u8; 4];
        length_bytes[4 - nal_length_size..]
            .copy_from_slice(&data[offset..offset + nal_length_size]);
        offset += nal_length_size;
        let length = u32::from_be_bytes(length_bytes) as usize;
        let nal = data[offset..].get(..length).with_context(|| {
            format!(
                "AVCC NAL unit length {length} exceeds remaining {} bytes",
                data.len() - offset
            )
        })?;
        nals.push(nal);
        offset += length;
    }
    ensure!(
        offset == data.len(),
        "trailing bytes after last AVCC NAL unit"
    );
    Ok(with_start_codes(nals))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_bytes() -> Vec<u8> {
        vec![
            1, 0x42, 0xC0, 0x1E, 0xFF, 0xE1, 0, 3, 0x67, 0x42, 0xC0, 1, 0, 2, 0x68, 0xCE,
        ]
    }

    #[test]
    fn parses_and_serializes_configuration_record() {
        // Arrange
        let bytes = record_bytes();

        // Act
        let record = AvcDecoderConfigurationRecord::parse(&bytes).unwrap();

        // Assert
        assert_eq!(record.codec_string(), "avc1.42C01E");
        assert_eq!(record.nal_length_size, 4);
        assert_eq!(record.sps, [Bytes::from_static(&[0x67, 0x42, 0xC0])]);
        assert_eq!(record.pps, [Bytes::from_static(&[0x68, 0xCE])]);
        assert_eq!(record.to_bytes(), bytes);
    }

    #[test]
    fn rejects_truncated_record() {
        // Arrange
        let mut bytes = record_bytes();
        bytes.truncate(10);

        // Act
        let result = AvcDecoderConfigurationRecord::parse(&bytes);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn converts_avcc_to_annexb() {
        // Arrange
        let avcc = [0, 0, 0, 2, 0x65, 0xCC, 0, 0, 0, 1, 0x41];

        // Act
        let annexb = avcc_to_annexb(&avcc, 4).unwrap();

        // Assert
        assert_eq!(annexb.as_ref(), [0, 0, 0, 1, 0x65, 0xCC, 0, 0, 0, 1, 0x41]);
    }

    #[test]
    fn rejects_avcc_with_overlong_nal_unit() {
        // Arrange
        let avcc = [0, 0, 0, 9, 0x65];

        // Act / Assert
        assert!(avcc_to_annexb(&avcc, 4).is_err());
    }

    #[test]
    fn prepends_parameter_sets_only_when_the_frame_lacks_them() {
        // Arrange
        let record = AvcDecoderConfigurationRecord::parse(&record_bytes()).unwrap();
        let bare = Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88]);

        // Act
        let completed = record.with_parameter_sets(bare.clone());
        let after_delimiter = record
            .with_parameter_sets(Bytes::from([&[0, 0, 0, 1, 0x09, 0xF0][..], &bare].concat()));
        let untouched = record.with_parameter_sets(record.parameter_sets_annexb());

        // Assert
        assert_eq!(
            completed,
            Bytes::from([record.parameter_sets_annexb().as_ref(), &bare].concat())
        );
        assert_eq!(untouched, record.parameter_sets_annexb());
        assert_eq!(
            after_delimiter,
            Bytes::from(
                [
                    &[0, 0, 0, 1, 0x09, 0xF0][..],
                    record.parameter_sets_annexb().as_ref(),
                    &bare
                ]
                .concat()
            )
        );
    }

    #[test]
    fn emits_parameter_sets_as_annexb() {
        // Arrange
        let record = AvcDecoderConfigurationRecord::parse(&record_bytes()).unwrap();

        // Act
        let annexb = record.parameter_sets_annexb();

        // Assert
        assert_eq!(
            annexb.as_ref(),
            [0, 0, 0, 1, 0x67, 0x42, 0xC0, 0, 0, 0, 1, 0x68, 0xCE]
        );
    }

    mod properties {
        use proptest::{collection::vec, prelude::*};

        use super::super::{avcc_to_annexb, length_prefixed, with_start_codes};
        use crate::test_support::boundary_u32;

        proptest! {
            #[test]
            fn length_prefixed_nal_units_read_back_with_start_codes(
                nal_length_size in 1..=4_usize,
                nals in vec(vec(any::<u8>(), 1..16), 0..6),
            ) {
                // Arrange
                let avcc = length_prefixed(nals.iter().map(Vec::as_slice), nal_length_size);

                // Act
                let annexb = avcc_to_annexb(&avcc, nal_length_size).unwrap();

                // Assert
                prop_assert_eq!(annexb, with_start_codes(nals.iter().map(Vec::as_slice)));
            }

            #[test]
            fn a_length_past_the_data_is_an_error_not_a_panic(
                nal_length_size in 1..=4_usize,
                length in boundary_u32(),
                rest in vec(any::<u8>(), 0..64),
            ) {
                // Arrange
                let field = &length.to_be_bytes()[4 - nal_length_size..];
                let declared = field.iter().fold(0_u64, |value, byte| value << 8 | u64::from(*byte));
                let avcc = [field, &rest].concat();

                // Act
                let result = avcc_to_annexb(&avcc, nal_length_size);

                // Assert
                if declared > rest.len() as u64 {
                    prop_assert!(result.is_err());
                }
            }
        }
    }

    #[test]
    fn rejects_a_record_with_oversized_parameter_sets() {
        // Arrange
        let mut record = record_with_sets(Vec::new());
        record.pps = vec![Bytes::from(vec![0x68; u16::MAX as usize]); 128];
        let bytes = record.to_bytes();

        // Act
        let result = AvcDecoderConfigurationRecord::parse(&bytes);

        // Assert
        assert!(result.is_err());
    }

    fn record_with_sets(pps: Vec<Bytes>) -> AvcDecoderConfigurationRecord {
        AvcDecoderConfigurationRecord {
            pps,
            ..AvcDecoderConfigurationRecord::parse(&record_bytes()).unwrap()
        }
    }
}
