//! An HTJ2K (ISO/IEC 15444-15) encoder and decoder for planar 8-bit YCbCr
//! 4:2:2 frames, over the system OpenJPH.
//!
//! Each codestream uses RPCL progression, one tile, one tile-part per
//! resolution and a TLM marker, so its first tile-parts are by themselves a
//! codestream of a lower resolution.

mod decoder;
mod encode_pipeline;
mod encoder;

pub use decoder::Htj2kDecoder;
pub use encode_pipeline::{EncodePipeline, EncodedFrame, PROXY_SCALE};
pub use encoder::{Htj2kEncoder, Htj2kEncoderConfig};
