use anyhow::{Result, bail};
use bytes::Bytes;

use crate::{
    aac::AudioSpecificConfig,
    av1::Av1Config,
    h264::AvcDecoderConfigurationRecord,
    hevc::HevcDecoderConfigurationRecord,
    htj2k::{self, Htj2kConfig},
    vp8::Vp8Config,
    vp9::Vp9Config,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Timestamp {
    micros: u64,
}

impl Timestamp {
    pub const ZERO: Self = Self { micros: 0 };

    pub const fn from_micros(micros: u64) -> Self {
        Self { micros }
    }

    pub const fn from_millis(millis: u64) -> Self {
        Self {
            micros: millis * 1_000,
        }
    }

    pub fn from_ticks(ticks: u64, timescale: u32) -> Self {
        Self {
            micros: (ticks as u128 * 1_000_000 / timescale as u128) as u64,
        }
    }

    pub const fn micros(self) -> u64 {
        self.micros
    }

    pub const fn millis(self) -> u64 {
        self.micros / 1_000
    }

    /// Rounds to the nearest tick, so a timestamp made by `from_ticks` gives
    /// back the tick it came from although the microseconds were truncated.
    pub fn ticks(self, timescale: u32) -> u64 {
        ((self.micros as u128 * timescale as u128 + 500_000) / 1_000_000) as u64
    }

    pub fn saturating_add(self, other: Self) -> Self {
        Self {
            micros: self.micros.saturating_add(other.micros),
        }
    }

    pub fn saturating_sub(self, other: Self) -> Self {
        Self {
            micros: self.micros.saturating_sub(other.micros),
        }
    }
}

/// `data` is one access unit of the track's `VideoConfig` codec: an H.264 or
/// H.265 Annex-B access unit whose keyframes carry their parameter sets
/// in-band, a VP8 or VP9 frame, or an AV1 temporal unit in the low-overhead
/// bitstream format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSample {
    pub data: Bytes,
    pub is_keyframe: bool,
    pub pts: Timestamp,
    pub dts: Timestamp,
}

/// `data` is one encoded frame: a raw AAC access unit without an ADTS header,
/// A-law bytes, an Opus packet or an MP3 frame, as the `AudioConfig` says.
/// `audio_level` is known when the source measured the frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSample {
    pub data: Bytes,
    pub pts: Timestamp,
    pub audio_level: Option<AudioLevel>,
}

/// An RFC 6464 §3 audio level indication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioLevel {
    /// -dBov, from 0 (loudest) to 127 (silence).
    pub level: u8,
    pub voice_activity: bool,
}

impl AudioLevel {
    const MAX_LEVEL: u8 = 127;
    const VOICE_ACTIVITY_BIT: u8 = 0x80;

    /// A `level` above 127 is clamped to 127.
    pub fn to_byte(self) -> u8 {
        let flag = if self.voice_activity {
            Self::VOICE_ACTIVITY_BIT
        } else {
            0
        };
        flag | self.level.min(Self::MAX_LEVEL)
    }

    pub fn from_byte(byte: u8) -> Self {
        Self {
            level: byte & Self::MAX_LEVEL,
            voice_activity: byte & Self::VOICE_ACTIVITY_BIT != 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoConfig {
    Avc(AvcDecoderConfigurationRecord),
    Hevc(HevcDecoderConfigurationRecord),
    Vp8(Vp8Config),
    Vp9(Vp9Config),
    Av1(Av1Config),
    Htj2k(Htj2kConfig),
}

impl VideoConfig {
    /// The WebCodecs codec string, the form a catalog's `codec` takes.
    pub fn codec_string(&self) -> String {
        match self {
            Self::Avc(record) => record.codec_string(),
            Self::Hevc(record) => record.codec_string(),
            Self::Vp8(_) => "vp8".to_string(),
            Self::Vp9(config) => config.codec_string(),
            Self::Av1(config) => config.codec_string(),
            Self::Htj2k(_) => htj2k::CODEC_STRING.to_string(),
        }
    }

    /// Fails unless the config is H.264.
    pub fn avc(&self) -> Result<&AvcDecoderConfigurationRecord> {
        let codec = match self {
            Self::Avc(record) => return Ok(record),
            Self::Hevc(_) => "H.265",
            Self::Vp8(_) => "VP8",
            Self::Vp9(_) => "VP9",
            Self::Av1(_) => "AV1",
            Self::Htj2k(_) => "HTJ2K",
        };
        bail!("{codec} video is not supported here")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioConfig {
    Aac(AudioSpecificConfig),
    /// G.711 A-law (RFC 3551 §4.5.14).
    Pcma {
        sample_rate: u32,
        channels: u8,
    },
    Opus {
        sample_rate: u32,
        channels: u8,
    },
    /// MPEG-1/2 Audio Layer III.
    Mp3 {
        sample_rate: u32,
        channels: u8,
    },
}

impl AudioConfig {
    /// Fails unless the config is AAC.
    pub fn aac(&self) -> Result<&AudioSpecificConfig> {
        match self {
            Self::Aac(config) => Ok(config),
            other => bail!("{} audio is not supported here", other.codec_string()),
        }
    }

    /// The WebCodecs codec string.
    pub fn codec_string(&self) -> String {
        match self {
            Self::Aac(config) => config.codec_string(),
            Self::Pcma { .. } => "pcma".to_string(),
            Self::Opus { .. } => "opus".to_string(),
            Self::Mp3 { .. } => "mp3".to_string(),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        match self {
            Self::Aac(config) => config.sample_rate,
            Self::Pcma { sample_rate, .. }
            | Self::Opus { sample_rate, .. }
            | Self::Mp3 { sample_rate, .. } => *sample_rate,
        }
    }

    pub fn channels(&self) -> u8 {
        match self {
            Self::Aac(config) => config.channel_count(),
            Self::Pcma { channels, .. }
            | Self::Opus { channels, .. }
            | Self::Mp3 { channels, .. } => *channels,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamSet {
    pub has_video: bool,
    pub has_audio: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    Streams(StreamSet),
    VideoConfig(VideoConfig),
    AudioConfig(AudioConfig),
    Video(VideoSample),
    Audio(AudioSample),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_audio_level_is_one_byte_with_voice_activity_in_the_top_bit() {
        // Arrange
        let level = AudioLevel {
            level: 33,
            voice_activity: true,
        };

        // Act
        let byte = level.to_byte();

        // Assert
        assert_eq!(byte, 0x80 | 33);
        assert_eq!(AudioLevel::from_byte(byte), level);
        assert_eq!(
            AudioLevel {
                level: 200,
                voice_activity: false
            }
            .to_byte(),
            127
        );
    }

    #[test]
    fn converts_between_ticks_and_micros() {
        // Arrange
        let pts_90khz = 127_920_u64;

        // Act
        let timestamp = Timestamp::from_ticks(pts_90khz, 90_000);

        // Assert
        assert_eq!(timestamp.micros(), 1_421_333);
        assert_eq!(timestamp.millis(), 1_421);
        assert_eq!(timestamp.ticks(90_000), 127_920);
        assert_eq!(Timestamp::from_millis(1_421).ticks(48_000), 68_208);
    }

    #[test]
    fn gives_back_the_tick_a_timestamp_was_made_from() {
        // Arrange: one AAC frame at 48 kHz and one 30 fps frame at 90 kHz
        let aac_frame = Timestamp::from_ticks(1_024, 48_000);
        let video_frame = Timestamp::from_ticks(3_000, 90_000);

        // Act / Assert
        assert_eq!(aac_frame.micros(), 21_333);
        assert_eq!(aac_frame.ticks(48_000), 1_024);
        assert_eq!(video_frame.ticks(90_000), 3_000);
    }

    #[test]
    fn names_each_audio_codec_by_its_webcodecs_string() {
        // Arrange
        let aac = AudioConfig::Aac(AudioSpecificConfig::new(2, 48_000, 2));
        let pcma = AudioConfig::Pcma {
            sample_rate: 8_000,
            channels: 1,
        };
        let opus = AudioConfig::Opus {
            sample_rate: 48_000,
            channels: 2,
        };

        // Act / Assert
        assert_eq!(aac.codec_string(), "mp4a.40.2");
        assert_eq!(pcma.codec_string(), "pcma");
        assert_eq!(opus.codec_string(), "opus");
        assert_eq!((pcma.sample_rate(), pcma.channels()), (8_000, 1));
        assert_eq!((aac.sample_rate(), aac.channels()), (48_000, 2));
    }

    #[test]
    fn only_h264_has_an_avc_record() {
        // Arrange
        let vp8 = VideoConfig::Vp8(Vp8Config {
            width: 64,
            height: 48,
        });

        // Act
        let error = vp8.avc().unwrap_err();

        // Assert
        assert_eq!(error.to_string(), "VP8 video is not supported here");
    }

    #[test]
    fn only_aac_has_an_audio_specific_config() {
        // Arrange
        let pcma = AudioConfig::Pcma {
            sample_rate: 8_000,
            channels: 1,
        };

        // Act
        let error = pcma.aac().unwrap_err();

        // Assert
        assert_eq!(error.to_string(), "pcma audio is not supported here");
    }
}
