use std::time::Duration;

/// A snapshot of the player's buffers, losses, and clock corrections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlayoutStats {
    /// The delay the clock holds beyond the fastest arrival; `None` before the
    /// clock opens or before any arrival.
    pub buffer: Option<Duration>,
    /// The jitter buffer's current target, including output latency while
    /// audio plays.
    pub target_buffer: Duration,
    /// Video position minus audio position, in microseconds. Positive means
    /// video is ahead of its sound.
    pub av_offset: Option<i64>,
    pub audio_breaks: u32,
    /// Audio replaced by concealment and counted when sound resumed.
    pub concealed: Duration,
    /// Frames that missed their time while audio played, shown at once or not.
    pub late_video: u32,
    /// Late frames not shown because a newer one had been.
    pub dropped_video: u32,
    pub shed: Duration,
}
