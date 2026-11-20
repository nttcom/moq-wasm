use std::{
    ffi::{CStr, c_char, c_int},
    ptr::NonNull,
};

use anyhow::{Result, bail, ensure};
use bytes::Bytes;
use mediapack::{
    Timestamp,
    raw_video::{RawVideoFormat, RawVideoFrame},
};

#[repr(C)]
struct RawDecoder {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn htj2k_decoder_new() -> *mut RawDecoder;
    fn htj2k_decoder_decode(
        decoder: *mut RawDecoder,
        codestream: *const u8,
        length: usize,
        skip_resolutions: u32,
        dims: *mut u32,
        components: *mut u32,
        data: *mut *const u8,
        data_length: *mut usize,
    ) -> c_int;
    fn htj2k_decoder_error(decoder: *const RawDecoder) -> *const c_char;
    fn htj2k_decoder_free(decoder: *mut RawDecoder);
}

pub struct Htj2kDecoder {
    raw: NonNull<RawDecoder>,
}

// SAFETY: the decoder owns its OpenJPH state and output buffer, and
// `&mut self` keeps any two calls on them from running at once.
unsafe impl Send for Htj2kDecoder {}

impl Htj2kDecoder {
    /// Fails when the allocation fails.
    pub fn new() -> Result<Self> {
        // SAFETY: no arguments; a null result is handled.
        let Some(raw) = NonNull::new(unsafe { htj2k_decoder_new() }) else {
            bail!("failed to allocate an HTJ2K decoder");
        };
        Ok(Self { raw })
    }

    /// Decodes an 8-bit YCbCr 4:2:2 codestream with its `skip_resolutions`
    /// finest resolutions left out, each halving the picture. Fails on a
    /// codestream OpenJPH rejects or of another sampling.
    pub fn decode(
        &mut self,
        codestream: &[u8],
        skip_resolutions: u8,
        pts: Timestamp,
    ) -> Result<RawVideoFrame> {
        let mut dims = [0_u32; 6];
        let mut components = 0;
        let mut data = std::ptr::null();
        let mut length = 0;
        // SAFETY: `codestream` is valid for its length, and `dims` holds the
        // two values of each of up to three components the shim writes.
        let status = unsafe {
            htj2k_decoder_decode(
                self.raw.as_ptr(),
                codestream.as_ptr(),
                codestream.len(),
                u32::from(skip_resolutions),
                dims.as_mut_ptr(),
                &mut components,
                &mut data,
                &mut length,
            )
        };
        if status != 0 {
            // SAFETY: after a failure the shim holds a NUL-terminated
            // message that lives until the next call on this decoder.
            let message = unsafe { CStr::from_ptr(htj2k_decoder_error(self.raw.as_ptr())) };
            bail!("OpenJPH failed: {}", message.to_string_lossy());
        }
        let [width, height, chroma_width, chroma_height, _, _] = dims;
        ensure!(
            components == 3
                && chroma_height == height
                && chroma_width == width.div_ceil(2)
                && dims[4..] == [chroma_width, chroma_height],
            "codestream of {components} components of {dims:?} is not 4:2:2"
        );
        let format = RawVideoFormat::new(width, height)?;
        // SAFETY: on success `data` points at `length` bytes the decoder
        // owns until its next call; they are copied out before returning.
        let planes = unsafe { std::slice::from_raw_parts(data, length) };
        Ok(RawVideoFrame {
            format,
            pts,
            data: Bytes::copy_from_slice(planes),
        })
    }
}

impl Drop for Htj2kDecoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `htj2k_decoder_new` and is freed only here.
        unsafe { htj2k_decoder_free(self.raw.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::htj2k::{Htj2kEncoder, Htj2kEncoderConfig};

    fn gradient(format: RawVideoFormat) -> RawVideoFrame {
        let width = format.width as usize;
        let data: Vec<u8> = (0..format.frame_len())
            .map(|index| ((index % width) * 255 / width) as u8)
            .collect();
        RawVideoFrame {
            format,
            pts: Timestamp::ZERO,
            data: Bytes::from(data),
        }
    }

    fn encode(frame: &RawVideoFrame) -> Bytes {
        Htj2kEncoder::new(Htj2kEncoderConfig {
            format: frame.format,
            qstep: 0.004,
            decompositions: 5,
        })
        .unwrap()
        .encode(frame)
        .unwrap()
    }

    #[test]
    fn decodes_what_the_encoder_wrote() {
        // Arrange
        let frame = gradient(RawVideoFormat::new(64, 32).unwrap());
        let codestream = encode(&frame);
        let mut decoder = Htj2kDecoder::new().unwrap();

        // Act
        let decoded = decoder
            .decode(&codestream, 0, Timestamp::from_millis(5))
            .unwrap();

        // Assert
        assert_eq!(decoded.format, frame.format);
        assert_eq!(decoded.pts, Timestamp::from_millis(5));
        let worst = decoded
            .data
            .iter()
            .zip(&frame.data)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap();
        assert!(worst <= 4, "largest sample error {worst}");
    }

    #[test]
    fn decodes_a_lower_resolution_when_skipping_levels() {
        // Arrange
        let codestream = encode(&gradient(RawVideoFormat::new(64, 32).unwrap()));
        let mut decoder = Htj2kDecoder::new().unwrap();

        // Act
        let decoded = decoder.decode(&codestream, 2, Timestamp::ZERO).unwrap();

        // Assert
        assert_eq!(decoded.format, RawVideoFormat::new(16, 8).unwrap());
    }

    #[test]
    fn rejects_data_that_is_not_a_codestream() {
        // Act / Assert
        assert!(
            Htj2kDecoder::new()
                .unwrap()
                .decode(&[0, 1, 2, 3], 0, Timestamp::ZERO)
                .is_err()
        );
    }
}
