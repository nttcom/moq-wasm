use mediapack::{
    Timestamp,
    raw_video::{RawVideoFormat, RawVideoFrame},
};

/// Turns the I422 frames of OBS's raw video output into `RawVideoFrame`s on
/// a clock that starts at the first frame.
pub(crate) struct RawVideoInput {
    format: RawVideoFormat,
    /// OBS's timestamp of the first frame, in nanoseconds.
    first_timestamp: Option<u64>,
}

impl RawVideoInput {
    pub(crate) fn new(format: RawVideoFormat) -> Self {
        Self {
            format,
            first_timestamp: None,
        }
    }

    /// `planes` are the Y, Cb and Cr planes, each `height` rows of its
    /// `linesizes` entry, which is at least the plane's width; `timestamp` is
    /// in nanoseconds. Panics on a plane shorter than that.
    pub(crate) fn frame(
        &mut self,
        planes: [&[u8]; 3],
        linesizes: [usize; 3],
        timestamp: u64,
    ) -> RawVideoFrame {
        let first = *self.first_timestamp.get_or_insert(timestamp);
        let width = self.format.width as usize;
        let chroma_width = self.format.chroma_width() as usize;
        let mut data = Vec::with_capacity(self.format.frame_len());
        for ((plane, linesize), plane_width) in
            planes
                .into_iter()
                .zip(linesizes)
                .zip([width, chroma_width, chroma_width])
        {
            for row in plane.chunks(linesize).take(self.format.height as usize) {
                data.extend_from_slice(&row[..plane_width]);
            }
        }
        RawVideoFrame {
            format: self.format,
            pts: Timestamp::from_micros(timestamp.saturating_sub(first) / 1_000),
            data: data.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_out_the_padding_at_the_end_of_each_row() {
        // Arrange: 4x2, every row padded to 8 bytes with 0xff
        let mut input = RawVideoInput::new(RawVideoFormat::new(4, 2).unwrap());
        let luma = [
            1, 2, 3, 4, 255, 255, 255, 255, 5, 6, 7, 8, 255, 255, 255, 255,
        ];
        let cb = [
            10, 11, 255, 255, 255, 255, 255, 255, 12, 13, 255, 255, 255, 255, 255, 255,
        ];
        let cr = [
            20, 21, 255, 255, 255, 255, 255, 255, 22, 23, 255, 255, 255, 255, 255, 255,
        ];

        // Act
        let frame = input.frame([&luma, &cb, &cr], [8, 8, 8], 0);

        // Assert
        assert_eq!(frame.luma(), [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(frame.cb(), [10, 11, 12, 13]);
        assert_eq!(frame.cr(), [20, 21, 22, 23]);
    }

    #[test]
    fn counts_time_from_the_first_frame() {
        // Arrange
        let mut input = RawVideoInput::new(RawVideoFormat::new(2, 1).unwrap());
        let planes: [&[u8]; 3] = [&[0, 0], &[0], &[0]];

        // Act
        let pts: Vec<u64> = [5_000_000_000, 5_033_366_666, 4_000_000_000]
            .into_iter()
            .map(|timestamp| input.frame(planes, [2, 1, 1], timestamp).pts.micros())
            .collect();

        // Assert: a timestamp before the first one is clamped to zero
        assert_eq!(pts, [0, 33_366, 0]);
    }
}
