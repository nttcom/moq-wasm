use gstreamer as gst;
use mediapack::{VideoConfig, htj2k::Htj2kSampling};

/// H.264 and H.265 samples are Annex-B with in-band parameter sets, so a
/// resolution change keeps the same caps.
pub(crate) fn video_caps(config: &VideoConfig) -> gst::Caps {
    match config {
        VideoConfig::Avc(_) => gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build(),
        VideoConfig::Hevc(_) => gst::Caps::builder("video/x-h265")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build(),
        VideoConfig::Vp8(_) => gst::Caps::new_empty_simple("video/x-vp8"),
        VideoConfig::Vp9(_) => gst::Caps::new_empty_simple("video/x-vp9"),
        VideoConfig::Av1(_) => gst::Caps::builder("video/x-av1")
            .field("stream-format", "obu-stream")
            .field("alignment", "tu")
            .build(),
        // A bare codestream per frame, which OpenJPEG 2.5 decodes in HT mode;
        // without `sampling` openjpegdec takes three components for RGB.
        VideoConfig::Htj2k(config) => gst::Caps::builder("image/x-jpc")
            .field("alignment", "frame")
            .field(
                "sampling",
                match config.sampling {
                    Htj2kSampling::Grayscale => "GRAYSCALE",
                    Htj2kSampling::YCbCr444 => "YCbCr-4:4:4",
                    Htj2kSampling::YCbCr422 => "YCbCr-4:2:2",
                    Htj2kSampling::YCbCr420 => "YCbCr-4:2:0",
                },
            )
            .build(),
    }
}
