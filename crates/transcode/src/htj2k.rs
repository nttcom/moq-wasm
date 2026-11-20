//! An HTJ2K (ISO/IEC 15444-15) encoder for planar 8-bit YCbCr 4:2:2 frames,
//! over the system OpenJPH.
//!
//! Each codestream uses RPCL progression, one tile, one tile-part per
//! resolution and a TLM marker, so its first tile-parts are by themselves a
//! codestream of a lower resolution.

use std::{
    ffi::{CStr, c_char, c_int},
    ptr::NonNull,
};

use anyhow::{Result, bail, ensure};
use bytes::Bytes;
use mediapack::raw_video::{RawVideoFormat, RawVideoFrame};

#[repr(C)]
struct RawEncoder {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn htj2k_encoder_new(
        width: u32,
        height: u32,
        qstep: f32,
        decompositions: u32,
    ) -> *mut RawEncoder;
    fn htj2k_encoder_encode(
        encoder: *mut RawEncoder,
        luma: *const u8,
        cb: *const u8,
        cr: *const u8,
        data: *mut *const u8,
        length: *mut usize,
    ) -> c_int;
    fn htj2k_encoder_error(encoder: *const RawEncoder) -> *const c_char;
    fn htj2k_encoder_free(encoder: *mut RawEncoder);
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Htj2kEncoderConfig {
    pub format: RawVideoFormat,
    /// The quantization step of the irreversible 9/7 wavelet; the image is
    /// coarser the larger it is.
    pub qstep: f32,
    /// Wavelet levels, so `decompositions + 1` resolutions.
    pub decompositions: u8,
}

pub struct Htj2kEncoder {
    raw: NonNull<RawEncoder>,
    config: Htj2kEncoderConfig,
}

// SAFETY: the encoder owns its OpenJPH state and output buffer, and
// `&mut self` keeps any two calls on them from running at once.
unsafe impl Send for Htj2kEncoder {}

impl Htj2kEncoder {
    /// Fails on a non-positive quantization step, more than 32 wavelet
    /// levels (ISO/IEC 15444-1 §A.6.1), or a failed allocation.
    pub fn new(config: Htj2kEncoderConfig) -> Result<Self> {
        ensure!(
            config.qstep > 0.0 && config.decompositions <= 32,
            "invalid HTJ2K encoder configuration {config:?}"
        );
        // SAFETY: the arguments are plain values; a null result is handled.
        let raw = unsafe {
            htj2k_encoder_new(
                config.format.width,
                config.format.height,
                config.qstep,
                u32::from(config.decompositions),
            )
        };
        let Some(raw) = NonNull::new(raw) else {
            bail!("failed to allocate an HTJ2K encoder");
        };
        Ok(Self { raw, config })
    }

    pub fn config(&self) -> Htj2kEncoderConfig {
        self.config
    }

    /// Encodes one frame into a codestream. Fails when the frame has
    /// another format than the encoder or OpenJPH rejects it.
    pub fn encode(&mut self, frame: &RawVideoFrame) -> Result<Bytes> {
        ensure!(
            frame.format == self.config.format && frame.data.len() == frame.format.frame_len(),
            "frame of {:?} given to an encoder of {:?}",
            frame.format,
            self.config.format
        );
        let mut data = std::ptr::null();
        let mut length = 0;
        // SAFETY: the planes hold the sizes the shim reads for this format,
        // checked above, and `data` and `length` are valid for writes.
        let status = unsafe {
            htj2k_encoder_encode(
                self.raw.as_ptr(),
                frame.luma().as_ptr(),
                frame.cb().as_ptr(),
                frame.cr().as_ptr(),
                &mut data,
                &mut length,
            )
        };
        if status != 0 {
            // SAFETY: after a failure the shim holds a NUL-terminated
            // message that lives until the next call on this encoder.
            let message = unsafe { CStr::from_ptr(htj2k_encoder_error(self.raw.as_ptr())) };
            bail!("OpenJPH failed: {}", message.to_string_lossy());
        }
        // SAFETY: on success `data` points at `length` bytes the encoder
        // owns until its next call; they are copied out before returning.
        Ok(Bytes::copy_from_slice(unsafe {
            std::slice::from_raw_parts(data, length)
        }))
    }
}

impl Drop for Htj2kEncoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `htj2k_encoder_new` and is freed only here.
        unsafe { htj2k_encoder_free(self.raw.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use mediapack::{
        Timestamp,
        htj2k::{Htj2kConfig, Htj2kSampling},
    };

    use super::*;

    fn gradient(format: RawVideoFormat) -> RawVideoFrame {
        let data: Vec<u8> = (0..format.frame_len())
            .map(|index| (index % 251) as u8)
            .collect();
        RawVideoFrame {
            format,
            pts: Timestamp::ZERO,
            data: Bytes::from(data),
        }
    }

    fn encoder(format: RawVideoFormat) -> Htj2kEncoder {
        Htj2kEncoder::new(Htj2kEncoderConfig {
            format,
            qstep: 0.016,
            decompositions: 5,
        })
        .unwrap()
    }

    /// The tile-part lengths (Psot) after the main header.
    fn tile_parts(codestream: &[u8]) -> Vec<usize> {
        let mut position = codestream
            .windows(2)
            .position(|marker| marker == [0xFF, 0x90])
            .unwrap();
        let mut parts = Vec::new();
        while codestream[position..].starts_with(&[0xFF, 0x90]) {
            let length =
                u32::from_be_bytes(codestream[position + 6..position + 10].try_into().unwrap());
            parts.push(length as usize);
            position += length as usize;
        }
        parts
    }

    #[test]
    fn encodes_a_codestream_of_the_frame_size() {
        // Arrange
        let format = RawVideoFormat::new(320, 180).unwrap();
        let mut encoder = encoder(format);

        // Act
        let codestream = encoder.encode(&gradient(format)).unwrap();

        // Assert
        assert_eq!(
            Htj2kConfig::from_codestream(&codestream).unwrap(),
            Htj2kConfig {
                width: 320,
                height: 180,
                sampling: Htj2kSampling::YCbCr422,
            }
        );
        assert!(codestream.ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn writes_one_tile_part_per_resolution() {
        // Arrange
        let format = RawVideoFormat::new(320, 180).unwrap();
        let mut encoder = encoder(format);

        // Act
        let codestream = encoder.encode(&gradient(format)).unwrap();

        // Assert
        assert_eq!(tile_parts(&codestream).len(), 6);
    }

    #[test]
    fn encodes_frame_after_frame() {
        // Arrange
        let format = RawVideoFormat::new(64, 32).unwrap();
        let mut encoder = encoder(format);
        let first = encoder.encode(&gradient(format)).unwrap();

        // Act
        let second = encoder.encode(&gradient(format)).unwrap();

        // Assert
        assert_eq!(first, second);
    }

    #[test]
    fn rejects_a_frame_of_another_size() {
        // Arrange
        let mut encoder = encoder(RawVideoFormat::new(64, 32).unwrap());

        // Act / Assert
        assert!(
            encoder
                .encode(&gradient(RawVideoFormat::new(32, 32).unwrap()))
                .is_err()
        );
    }
}
