//! High-Throughput JPEG 2000 (ISO/IEC 15444-15) video: every frame is one
//! codestream that decodes on its own.

use anyhow::{Result, bail, ensure};

/// The codec string of an HTJ2K track. WebCodecs registers none for
/// JPEG 2000, so it is named after `image/jphc`, the media type of an HTJ2K
/// codestream.
pub const CODEC_STRING: &str = "jphc";

/// SOC, the marker every codestream starts with (ISO/IEC 15444-1 §A.4.1).
const START_OF_CODESTREAM: [u8; 2] = [0xFF, 0x4F];
/// SIZ, the marker segment that must follow SOC (§A.5.1).
const IMAGE_AND_TILE_SIZE: [u8; 2] = [0xFF, 0x51];
/// SOC, SIZ, Lsiz and Rsiz, then Xsiz, Ysiz, XOsiz, YOsiz, XTsiz, YTsiz,
/// XTOsiz and YTOsiz of 4 bytes each.
const COMPONENT_COUNT_OFFSET: usize = 2 + 2 + 2 + 2 + 32;
/// Csiz, then Ssiz, XRsiz and YRsiz of the first two components.
const SIZ_FIELDS_END: usize = COMPONENT_COUNT_OFFSET + 2 + 2 * 3;

/// How the components sample the picture, read from the subsampling of the
/// second component; the first is luma at full size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Htj2kSampling {
    Grayscale,
    YCbCr444,
    YCbCr422,
    YCbCr420,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Htj2kConfig {
    pub width: u32,
    pub height: u32,
    pub sampling: Htj2kSampling,
}

impl Htj2kConfig {
    /// Reads the image size, the reference grid less the image offset, and
    /// the sampling from the SIZ marker segment of a codestream. Fails when
    /// the codestream does not start with SOC and SIZ, or its components are
    /// neither one nor three in a sampling `Htj2kSampling` names.
    pub fn from_codestream(codestream: &[u8]) -> Result<Self> {
        ensure!(
            codestream.len() >= COMPONENT_COUNT_OFFSET + 2
                && codestream[..2] == START_OF_CODESTREAM
                && codestream[2..4] == IMAGE_AND_TILE_SIZE,
            "JPEG 2000 codestream does not start with SOC and SIZ"
        );
        let field = |offset: usize| {
            u32::from_be_bytes(codestream[offset..offset + 4].try_into().expect("4 bytes"))
        };
        let (x_size, y_size, x_offset, y_offset) = (field(8), field(12), field(16), field(20));
        ensure!(
            x_size > x_offset && y_size > y_offset,
            "JPEG 2000 image offset {x_offset}x{y_offset} lies outside the grid {x_size}x{y_size}"
        );
        Ok(Self {
            width: x_size - x_offset,
            height: y_size - y_offset,
            sampling: sampling(codestream)?,
        })
    }
}

fn sampling(codestream: &[u8]) -> Result<Htj2kSampling> {
    let offset = COMPONENT_COUNT_OFFSET;
    let components = u16::from_be_bytes([codestream[offset], codestream[offset + 1]]);
    if components == 1 {
        return Ok(Htj2kSampling::Grayscale);
    }
    ensure!(
        components == 3 && codestream.len() >= SIZ_FIELDS_END,
        "JPEG 2000 codestream of {components} components"
    );
    let chroma = (codestream[offset + 6], codestream[offset + 7]);
    Ok(match chroma {
        (1, 1) => Htj2kSampling::YCbCr444,
        (2, 1) => Htj2kSampling::YCbCr422,
        (2, 2) => Htj2kSampling::YCbCr420,
        (x, y) => bail!("JPEG 2000 chroma subsampled {x}x{y}"),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The SOC and SIZ of an 8-bit codestream with the given grid, image
    /// offset and chroma subsampling, in one tile.
    pub(crate) fn codestream_header(
        grid: (u32, u32),
        offset: (u32, u32),
        chroma: Option<(u8, u8)>,
    ) -> Vec<u8> {
        let components = if chroma.is_some() { 3 } else { 1 };
        let mut bytes = vec![0xFF, 0x4F, 0xFF, 0x51];
        bytes.extend_from_slice(&(38 + 3 * components as u16).to_be_bytes());
        bytes.extend_from_slice(&[0x40, 0x00]);
        for value in [grid.0, grid.1, offset.0, offset.1, grid.0, grid.1, 0, 0] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes.extend_from_slice(&(components as u16).to_be_bytes());
        bytes.extend_from_slice(&[7, 1, 1]);
        if let Some((x, y)) = chroma {
            bytes.extend_from_slice(&[7, x, y, 7, x, y]);
        }
        bytes
    }

    #[test]
    fn reads_the_image_size_from_siz() {
        // Arrange
        let codestream = codestream_header((1930, 1090), (10, 10), Some((2, 1)));

        // Act
        let config = Htj2kConfig::from_codestream(&codestream).unwrap();

        // Assert
        assert_eq!(
            config,
            Htj2kConfig {
                width: 1920,
                height: 1080,
                sampling: Htj2kSampling::YCbCr422,
            }
        );
    }

    #[test]
    fn reads_the_sampling_from_the_chroma_subsampling() {
        // Arrange
        let cases = [
            (None, Some(Htj2kSampling::Grayscale)),
            (Some((1, 1)), Some(Htj2kSampling::YCbCr444)),
            (Some((2, 2)), Some(Htj2kSampling::YCbCr420)),
            (Some((4, 1)), None),
        ];

        // Act
        let sampled: Vec<Option<Htj2kSampling>> = cases
            .iter()
            .map(|(chroma, _)| {
                Htj2kConfig::from_codestream(&codestream_header((64, 32), (0, 0), *chroma))
                    .ok()
                    .map(|config| config.sampling)
            })
            .collect();

        // Assert
        assert_eq!(sampled, cases.map(|(_, expected)| expected));
    }

    #[test]
    fn rejects_data_that_is_not_a_codestream() {
        // Arrange
        let mut codestream = codestream_header((1920, 1080), (0, 0), Some((2, 1)));
        codestream[1] = 0x00;

        // Act / Assert
        assert!(Htj2kConfig::from_codestream(&codestream).is_err());
        assert!(Htj2kConfig::from_codestream(&[0xFF, 0x4F, 0xFF, 0x51]).is_err());
    }
}
