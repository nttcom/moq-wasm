//! Uncompressed video frames, as an SDI capture or an RFC 4175 RTP stream
//! delivers them.

use anyhow::{Result, ensure};
use bytes::Bytes;

use crate::sample::Timestamp;

/// The picture size of 8-bit YCbCr 4:2:2 frames. The width is even, since
/// each chroma sample covers two pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawVideoFormat {
    pub width: u32,
    pub height: u32,
}

impl RawVideoFormat {
    /// Fails on a zero or odd width or a zero height.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        ensure!(
            width > 0 && width.is_multiple_of(2) && height > 0,
            "a 4:2:2 picture needs an even width and a height, not {width}x{height}"
        );
        Ok(Self { width, height })
    }

    pub fn chroma_width(self) -> u32 {
        self.width / 2
    }

    /// The bytes of one planar frame: the Y plane, then Cb, then Cr.
    pub fn frame_len(self) -> usize {
        self.width as usize * self.height as usize * 2
    }
}

/// One planar 8-bit YCbCr 4:2:2 frame: `width * height` luma bytes, then the
/// Cb and the Cr plane of `width / 2 * height` bytes each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVideoFrame {
    pub format: RawVideoFormat,
    pub pts: Timestamp,
    pub data: Bytes,
}

impl RawVideoFrame {
    pub fn luma(&self) -> &[u8] {
        &self.data[..self.luma_len()]
    }

    pub fn cb(&self) -> &[u8] {
        let start = self.luma_len();
        &self.data[start..start + self.chroma_len()]
    }

    pub fn cr(&self) -> &[u8] {
        let start = self.luma_len() + self.chroma_len();
        &self.data[start..start + self.chroma_len()]
    }

    fn luma_len(&self) -> usize {
        self.format.width as usize * self.format.height as usize
    }

    fn chroma_len(&self) -> usize {
        self.format.chroma_width() as usize * self.format.height as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_an_odd_width() {
        // Act / Assert
        assert!(RawVideoFormat::new(1919, 1080).is_err());
    }

    #[test]
    fn splits_a_frame_into_its_planes() {
        // Arrange
        let format = RawVideoFormat::new(4, 2).unwrap();
        let data: Vec<u8> = (0..format.frame_len() as u8).collect();

        // Act
        let frame = RawVideoFrame {
            format,
            pts: Timestamp::ZERO,
            data: Bytes::from(data),
        };

        // Assert
        assert_eq!(frame.luma(), &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(frame.cb(), &[8, 9, 10, 11]);
        assert_eq!(frame.cr(), &[12, 13, 14, 15]);
    }
}
