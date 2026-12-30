//! Pure playback decisions shared by the iOS and Android SDKs.
//!
//! The crate does no I/O, spawns nothing, and never reads a clock: every time
//! is passed in. It decides when a sample plays, whether it is dropped or
//! concealed, and which rendition to take.

mod adaptive_bitrate;
mod audio_buffer;
mod clock;
mod jitter_buffer;
mod live_playout;
mod splice;
mod stats;
#[cfg(test)]
mod test_support;
mod time;

pub use adaptive_bitrate::{
    AdaptiveBitrate, DeliverySample, Rendition, RenditionChoice, Rung, SwitchReason,
    bitrate_ladder, cap_ladder_to_height, rendition_above_height,
};
pub use audio_buffer::{AudioChunk, AudioFormat};
pub use jitter_buffer::BufferPolicy;
pub use live_playout::{LivePlayout, VideoDue};
pub use stats::PlayoutStats;
pub use time::{CaptureTime, LocalTime};
