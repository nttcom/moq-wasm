//! High-Throughput JPEG 2000 (ISO/IEC 15444-15) video: every frame is one
//! codestream that decodes on its own.

use anyhow::{Result, ensure};

/// The codec string of an HTJ2K track. WebCodecs registers none for
/// JPEG 2000, so it is named after `image/jphc`, the media type of an HTJ2K
/// codestream.
pub const CODEC_STRING: &str = "jphc";

/// SOC, the marker every codestream starts with (ISO/IEC 15444-1 §A.4.1).
const START_OF_CODESTREAM: [u8; 2] = [0xFF, 0x4F];
/// SIZ, the marker segment that must follow SOC (§A.5.1).
const IMAGE_AND_TILE_SIZE: [u8; 2] = [0xFF, 0x51];
/// SOC, SIZ, Lsiz and Rsiz, then Xsiz, Ysiz, XOsiz and YOsiz of 4 bytes each.
const SIZ_FIELDS_END: usize = 2 + 2 + 2 + 2 + 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Htj2kConfig {
    pub width: u32,
    pub height: u32,
}

impl Htj2kConfig {
    /// Reads the image size from the SIZ marker segment of a codestream:
    /// the reference grid less the image offset. Fails when the codestream
    /// does not start with SOC and SIZ.
    pub fn from_codestream(codestream: &[u8]) -> Result<Self> {
        ensure!(
            codestream.len() >= SIZ_FIELDS_END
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
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The SOC and SIZ of a codestream with the given grid and image offset;
    /// the fields after the offsets do not matter here.
    pub(crate) fn codestream_header(grid: (u32, u32), offset: (u32, u32)) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x2F, 0x40, 0x00];
        for value in [grid.0, grid.1, offset.0, offset.1] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes.extend_from_slice(&[0; 16]);
        bytes
    }

    #[test]
    fn reads_the_image_size_from_siz() {
        // Arrange
        let codestream = codestream_header((1930, 1090), (10, 10));

        // Act
        let config = Htj2kConfig::from_codestream(&codestream).unwrap();

        // Assert
        assert_eq!(
            config,
            Htj2kConfig {
                width: 1920,
                height: 1080
            }
        );
    }

    #[test]
    fn rejects_data_that_is_not_a_codestream() {
        // Arrange
        let mut codestream = codestream_header((1920, 1080), (0, 0));
        codestream[1] = 0x00;

        // Act / Assert
        assert!(Htj2kConfig::from_codestream(&codestream).is_err());
        assert!(Htj2kConfig::from_codestream(&[0xFF, 0x4F, 0xFF, 0x51]).is_err());
    }
}
