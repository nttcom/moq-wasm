//! Catalog tracks and the player's pure track-selection decisions.

use moq_wasm::media::{KnownPackaging, KnownTrackRole, Packaging, channel_count};
use playout::{Rendition, Rung, bitrate_ladder, rendition_above_height};

use crate::player::VideoStep;

/// One MSF catalog track.
pub(crate) use moq_wasm::media::CatalogTrack as Track;

/// A LOC H.264 video track: packaging `loc`, role `video` (or absent), and
/// codec `avc1.*` or `avc3.*`.
fn is_playable_video(track: &Track) -> bool {
    track.packaging == Packaging::Known(KnownPackaging::Loc)
        && (track.role.is_none() || track.has_role(KnownTrackRole::Video))
        && track
            .codec
            .as_deref()
            .is_some_and(|codec| matches!(codec.split('.').next(), Some("avc1" | "avc3")))
}

/// A LOC Opus audio track: packaging `loc`, role `audio` (or the name
/// `audio`), and codec `opus`.
fn is_playable_audio(track: &Track) -> bool {
    track.packaging == Packaging::Known(KnownPackaging::Loc)
        && (track.has_role(KnownTrackRole::Audio) || track.name == "audio")
        && track.codec.as_deref() == Some("opus")
}

fn rendition(track: &Track) -> Rendition {
    Rendition {
        name: track.name.clone(),
        bitrate: track.bitrate,
        width: track.width,
        height: track.height,
        alt_group: track.alt_group,
    }
}

/// The namespace to subscribe under: the track's own `namespace` when the
/// catalog gives one, else the broadcast's.
pub(crate) fn subscribe_namespace(track: &Track, broadcast: &[String]) -> Vec<String> {
    match &track.namespace {
        Some(namespace) => namespace
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect(),
        None => broadcast.to_vec(),
    }
}

/// Audio sample rate and channel count for `AudioStep::Configure`.
pub(crate) fn audio_format(track: &Track) -> (u32, u16) {
    let sample_rate = track.sample_rate.filter(|rate| *rate > 0).unwrap_or(48_000);
    let channels = track
        .channel_config
        .as_deref()
        .and_then(channel_count)
        .map_or(2, u16::from);
    (sample_rate, channels)
}

/// The `VideoStep::Configure` of a track with a codec.
pub(crate) fn video_configure(track: &Track) -> Option<VideoStep> {
    Some(VideoStep::Configure {
        codec: track.codec.clone()?,
        width: track.width,
        height: track.height,
    })
}

pub(crate) fn playable_videos(tracks: &[Track]) -> Vec<&Track> {
    tracks
        .iter()
        .filter(|track| is_playable_video(track))
        .collect()
}

pub(crate) fn playable_audios(tracks: &[Track]) -> Vec<&Track> {
    tracks
        .iter()
        .filter(|track| is_playable_audio(track))
        .collect()
}

/// The bitrate ladder of `current`'s switching set among the playable videos.
pub(crate) fn video_ladder(tracks: &[Track], current: &Track) -> Vec<Rung> {
    let videos: Vec<Rendition> = playable_videos(tracks).into_iter().map(rendition).collect();
    bitrate_ladder(&videos, &rendition(current))
}

/// The video to play: `requested` when it is a playable video (waiting for
/// it when the catalog lacks it), else the first playable video, moved under
/// `max_height` when the first one is taller than the cap and the switching
/// set has a rendition that fits.
pub(crate) fn select_video(
    tracks: &[Track],
    requested: Option<&str>,
    max_height: Option<u32>,
) -> Option<Track> {
    let videos = playable_videos(tracks);
    if let Some(name) = requested {
        return videos.into_iter().find(|track| track.name == name).cloned();
    }
    let first = (*videos.first()?).clone();
    let Some(height) = max_height else {
        return Some(first);
    };
    let ladder = video_ladder(tracks, &first);
    let chosen = rendition_above_height(&ladder, &first.name, Some(height));
    match chosen {
        Some(name) => videos
            .into_iter()
            .find(|track| track.name == name)
            .cloned()
            .or(Some(first)),
        None => Some(first),
    }
}

/// The audio to play: `requested` when it is a playable audio (waiting for
/// it when the catalog lacks it), else the first playable audio of `video`'s
/// render group, else the first playable audio.
pub(crate) fn select_audio(
    tracks: &[Track],
    video: Option<&Track>,
    requested: Option<&str>,
) -> Option<Track> {
    let audios = playable_audios(tracks);
    if let Some(name) = requested {
        return audios.into_iter().find(|track| track.name == name).cloned();
    }
    if let Some(video) = video
        && let Some(track) = audios
            .iter()
            .find(|track| track.render_group == video.render_group)
    {
        return Some((*track).clone());
    }
    audios.first().map(|track| (*track).clone())
}

/// Whether the currently played track with `name` is still a playable video
/// in `tracks`.
pub(crate) fn video_named(tracks: &[Track], name: &str) -> Option<Track> {
    playable_videos(tracks)
        .into_iter()
        .find(|track| track.name == name)
        .cloned()
}

pub(crate) fn audio_named(tracks: &[Track], name: &str) -> Option<Track> {
    playable_audios(tracks)
        .into_iter()
        .find(|track| track.name == name)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str, role: Option<KnownTrackRole>, codec: &str) -> Track {
        let mut track = Track::new(name, KnownPackaging::Loc, true);
        track.role = role.map(Into::into);
        track.codec = Some(codec.to_string());
        track.bitrate = Some(1_000_000);
        track.width = Some(1280);
        track.height = Some(720);
        track
    }

    #[test]
    fn only_loc_h264_and_opus_tracks_are_playable() {
        // Arrange
        let video = track("video", Some(KnownTrackRole::Video), "avc1.42e01f");
        let avc3 = track("avc3_video", Some(KnownTrackRole::Video), "avc3.42e01f");
        let vp8 = track("camera", Some(KnownTrackRole::Video), "vp8");
        let audio = track("audio", Some(KnownTrackRole::Audio), "opus");
        let cmaf = Track {
            packaging: KnownPackaging::Cmaf.into(),
            ..video.clone()
        };
        let aac = track("audio_aac", Some(KnownTrackRole::Audio), "mp4a.40.2");

        // Act / Assert
        assert!(is_playable_video(&video));
        assert!(is_playable_video(&avc3));
        assert!(!is_playable_video(&vp8));
        assert!(!is_playable_video(&cmaf));
        assert!(is_playable_audio(&audio));
        assert!(!is_playable_audio(&aac));
        assert!(!is_playable_audio(&video));
    }

    #[test]
    fn audio_takes_its_videos_render_group_before_the_first_audio() {
        // Arrange
        let mut camera = track("camera", Some(KnownTrackRole::Video), "avc1.42e01f");
        camera.render_group = Some(2);
        let screen = Track {
            name: "screen".to_string(),
            render_group: Some(1),
            ..camera.clone()
        };
        let screen_audio = Track {
            name: "screen_audio".to_string(),
            role: Some(KnownTrackRole::Audio.into()),
            codec: Some("opus".to_string()),
            render_group: Some(1),
            ..track("screen_audio", Some(KnownTrackRole::Audio), "opus")
        };
        let camera_audio = Track {
            name: "camera_audio".to_string(),
            render_group: Some(2),
            ..track("camera_audio", Some(KnownTrackRole::Audio), "opus")
        };
        let tracks = vec![
            screen,
            screen_audio.clone(),
            camera.clone(),
            camera_audio.clone(),
        ];

        // Act
        let paired = select_audio(&tracks, Some(&camera), None);
        let requested = select_audio(&tracks, Some(&camera), Some("screen_audio"));
        let fallback = select_audio(&tracks, None, None);

        // Assert
        assert_eq!(paired, Some(camera_audio));
        assert_eq!(requested, Some(screen_audio.clone()));
        assert_eq!(fallback, Some(screen_audio));
    }

    #[test]
    fn a_height_cap_moves_the_initial_choice_down_the_ladder() {
        // Arrange
        let source = Track {
            alt_group: Some(7),
            bitrate: Some(2_000_000),
            height: Some(720),
            ..track("video", Some(KnownTrackRole::Video), "avc1.42e01f")
        };
        let low = Track {
            name: "video_low".to_string(),
            alt_group: Some(7),
            bitrate: Some(400_000),
            height: Some(360),
            ..track("video_low", Some(KnownTrackRole::Video), "avc1.42e01f")
        };
        let tracks = vec![source.clone(), low.clone()];

        // Act
        let uncapped = select_video(&tracks, None, None);
        let capped = select_video(&tracks, None, Some(360));
        let explicit = select_video(&tracks, Some("video"), Some(360));

        // Assert
        assert_eq!(uncapped, Some(source.clone()));
        assert_eq!(capped, Some(low));
        assert_eq!(explicit, Some(source));
    }

    #[test]
    fn a_named_track_that_is_missing_is_waited_for() {
        // Arrange
        let camera = track("camera", Some(KnownTrackRole::Video), "avc1.42e01f");
        let microphone = track("microphone", Some(KnownTrackRole::Audio), "opus");
        let tracks = vec![camera.clone(), microphone.clone()];

        // Act / Assert: no fallback to another track of the catalog
        assert_eq!(select_video(&tracks, Some("screen"), None), None);
        assert_eq!(select_audio(&tracks, Some(&camera), Some("speaker")), None);
        assert_eq!(select_video(&tracks, Some("camera"), None), Some(camera));
    }

    #[test]
    fn the_channel_config_gives_the_audio_format() {
        // Arrange
        let mono = Track {
            channel_config: Some("mono".to_string()),
            sample_rate: Some(48_000),
            ..track("audio", Some(KnownTrackRole::Audio), "opus")
        };
        let unknown = Track {
            channel_config: Some("unknown".to_string()),
            ..mono.clone()
        };

        // Act / Assert
        assert_eq!(audio_format(&mono), (48_000, 1));
        assert_eq!(audio_format(&unknown), (48_000, 2));
    }

    #[test]
    fn a_track_namespace_overrides_the_broadcast_namespace() {
        // Arrange
        let broadcast = vec!["anon".to_string(), "room".to_string()];
        let track = Track {
            namespace: Some("live/source".to_string()),
            ..track("video", Some(KnownTrackRole::Video), "avc1.42e01f")
        };

        // Act
        let namespace = subscribe_namespace(&track, &broadcast);

        // Assert
        assert_eq!(namespace, ["live", "source"]);
        let default = Track {
            namespace: None,
            ..track.clone()
        };
        assert_eq!(subscribe_namespace(&default, &broadcast), broadcast);
    }
}
