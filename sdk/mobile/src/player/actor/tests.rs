//! Drives the actor's message handlers directly, so the arrival order is the
//! test's and not the network's.

use std::time::Duration;

use bytes::Bytes;
use mediapack::loc::{LocExtension, TIMESTAMP_ID, to_extension_headers};
use moq_wasm::{ReceivedObject, test_support::LocalRelay};
use playout::{AudioChunk, BufferPolicy, CaptureTime, LocalTime};

use super::*;
use crate::player::{AudioStep, VideoStep};
use crate::tests::support::{h264_delta, h264_keyframe};

const SECOND: u64 = 1_000_000;
const FRAME: u64 = 20_000;

struct Harness {
    actor: Actor,
    _events: mpsc::UnboundedReceiver<ReaderMessage>,
    relay: LocalRelay,
}

impl Harness {
    /// An actor whose subscriptions find no publisher; the tests hand it the
    /// objects themselves.
    async fn playing(name: &str, tracks: &[&str]) -> Self {
        Self::with_maximum_buffer(name, tracks, 500).await
    }

    async fn with_maximum_buffer(name: &str, tracks: &[&str], maximum_ms: u32) -> Self {
        let relay = LocalRelay::spawn(name).await;
        let session = Arc::new(relay.connect().await);
        let policy = BufferPolicy {
            minimum: Duration::from_millis(50),
            maximum: Duration::from_millis(u64::from(maximum_ms)),
        };
        let (actor, outputs) = Actor::new(
            session,
            vec!["anon".to_string(), name.to_string()],
            PlayerOptions {
                video: None,
                audio: None,
                minimum_buffer_ms: 50,
                maximum_buffer_ms: maximum_ms,
                max_video_height: None,
                keys: None,
            },
            Arc::new(Mutex::new(Shared::new(policy, 1_000_000_000))),
        );
        let mut harness = Self {
            actor,
            _events: outputs.events,
            relay,
        };
        harness.catalog(0, tracks);
        harness
    }

    fn catalog(&mut self, group_id: u64, tracks: &[&str]) {
        let payload = format!(
            r#"{{"version":"{}","tracks":[{}]}}"#,
            "draft-02",
            tracks.join(",")
        );
        let catalog = ReceivedObject {
            payload: Bytes::from(payload),
            ..object(group_id, 0, 0, &[])
        };
        self.actor.on_catalog_object(catalog);
        assert_eq!(self.actor.state.error, None);
    }

    fn pending_seq(&self) -> u64 {
        match &self.actor.video {
            VideoState::Waiting { incoming, .. } => incoming.seq,
            _ => panic!("expected a waiting switch"),
        }
    }

    fn video(&mut self, group_id: u64, object_id: u64, capture: u64) {
        let seq = self.actor.video.playing().expect("video").seq;
        self.video_of(seq, group_id, object_id, capture);
    }

    fn video_of(&mut self, seq: u64, group_id: u64, object_id: u64, capture: u64) {
        let payload = if object_id == 0 {
            h264_keyframe()
        } else {
            h264_delta()
        };
        self.actor
            .on_video_object(seq, object(group_id, object_id, capture, &payload));
    }

    fn audio(&mut self, group_id: u64, object_id: u64, capture: u64) {
        let seq = self.actor.audio_current.as_ref().expect("audio").seq;
        self.actor
            .on_audio_object(seq, object(group_id, object_id, capture, &[0xAA; 40]));
    }

    async fn video_steps(&self) -> Vec<VideoStep> {
        let mut steps = Vec::new();
        loop {
            tokio::select! {
                biased;
                Some(step) = self.actor.video_queue.next() => steps.push(step),
                () = std::future::ready(()) => return steps,
            }
        }
    }

    async fn audio_steps(&self) -> Vec<AudioStep> {
        let mut steps = Vec::new();
        loop {
            tokio::select! {
                biased;
                Some(step) = self.actor.audio_queue.next() => steps.push(step),
                () = std::future::ready(()) => return steps,
            }
        }
    }
}

fn object(group_id: u64, object_id: u64, capture: u64, payload: &[u8]) -> ReceivedObject {
    ReceivedObject {
        group_id,
        subgroup_id: 0,
        object_id,
        publisher_priority: 128,
        status: None,
        payload: Bytes::copy_from_slice(payload),
        extension_headers: to_extension_headers(&[LocExtension::varint(TIMESTAMP_ID, capture)]),
    }
}

fn video_track(name: &str, height: u32) -> String {
    format!(
        r#"{{"name":"{name}","packaging":"loc","isLive":true,"role":"video","codec":"avc1.42D00B","width":{},"height":{height},"bitrate":{},"framerate":30,"altGroup":1}}"#,
        height * 2,
        height * 1_000
    )
}

const AUDIO: &str = r#"{"name":"audio","packaging":"loc","isLive":true,"role":"audio","codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"mono"}"#;

fn decoded(steps: &[VideoStep]) -> Vec<i64> {
    steps
        .iter()
        .filter_map(|step| match step {
            VideoStep::Decode { capture_micros, .. } => Some(*capture_micros),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_audio_object_that_arrives_after_the_next_groups_does_not_restart_playback() {
    // Arrange: audio group 2 overtakes the last object of group 1, as two QUIC streams may
    let video = video_track("video", 720);
    let mut harness = Harness::playing("late-audio", &[&video, AUDIO]).await;
    harness.video(1, 0, SECOND);
    harness.audio(1, 0, SECOND);
    harness.audio(2, 0, SECOND + 2 * FRAME);
    harness.video_steps().await;

    // Act
    harness.audio(1, 1, SECOND + FRAME);
    harness.video(1, 1, SECOND + FRAME);

    // Assert
    let steps = harness.video_steps().await;
    assert!(!steps.contains(&VideoStep::Flush), "{steps:?}");
    assert_eq!(decoded(&steps), [(SECOND + FRAME) as i64]);
}

#[tokio::test(flavor = "multi_thread")]
async fn sound_that_returns_after_more_than_10_s_does_not_interrupt_the_video() {
    // Arrange: the microphone is muted at 1 s and sends nothing; video goes on
    let video = video_track("video", 720);
    let mut harness = Harness::playing("muted-audio", &[&video, AUDIO]).await;
    harness.audio(1, 0, SECOND);
    for second in 0..12 {
        harness.video(1, second, (second + 1) * SECOND);
    }
    harness.video_steps().await;

    // Act
    harness.audio(2, 0, 12 * SECOND);
    harness.video(1, 12, 13 * SECOND);

    // Assert
    let steps = harness.video_steps().await;
    assert!(!steps.contains(&VideoStep::Flush), "{steps:?}");
    assert_eq!(decoded(&steps), [13 * SECOND as i64]);
}

#[tokio::test(flavor = "multi_thread")]
async fn video_enabled_again_after_more_than_10_s_does_not_cut_the_audio() {
    // Arrange: the app is in the background from 1 s to 13 s
    let video = video_track("video", 720);
    let mut harness = Harness::playing("background", &[&video, AUDIO]).await;
    harness.video(1, 0, SECOND);
    harness.audio(1, 0, SECOND);
    harness.actor.on_set_video_enabled(false);
    for second in 1..13 {
        harness.audio(1, second, (second + 1) * SECOND);
    }
    harness.audio_steps().await;

    // Act
    harness.actor.on_set_video_enabled(true);
    harness.video(7, 0, 13 * SECOND);

    // Assert
    let steps = harness.audio_steps().await;
    assert!(!steps.contains(&AudioStep::Flush), "{steps:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_of_an_older_group_does_not_stop_the_group_that_plays() {
    // Arrange
    let video = video_track("video", 720);
    let mut harness = Harness::playing("old-reset", &[&video]).await;
    let seq = harness.actor.video.playing().unwrap().seq;
    harness.video(1, 0, SECOND);
    harness.video(2, 0, 2 * SECOND);
    harness.video_steps().await;

    // Act: the rest of group 1 passed its DELIVERY TIMEOUT
    harness.actor.on_video_reset(seq, 1);
    harness.video(2, 1, 2 * SECOND + FRAME);

    // Assert
    let steps = harness.video_steps().await;
    assert_eq!(decoded(&steps), [(2 * SECOND + FRAME) as i64], "{steps:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_catalog_does_not_subscribe_video_while_it_is_disabled() {
    // Arrange
    let (video, screen) = (video_track("video", 720), video_track("screen", 720));
    let mut harness = Harness::playing("disabled-catalog", &[&video, AUDIO]).await;
    harness.actor.on_set_video_enabled(false);

    // Act: the publisher replaces the camera by the screen
    harness.catalog(1, &[&screen, AUDIO]);

    // Assert
    assert!(matches!(harness.actor.video, VideoState::None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_during_a_switch_keeps_following_the_track_that_plays() {
    // Arrange: a switch to `low` waits for its first group when the viewer pauses
    let (video, low) = (video_track("video", 720), video_track("low", 180));
    let mut harness = Harness::playing("pause-switch", &[&video, &low]).await;
    harness.video(1, 0, SECOND);
    harness.actor.on_set_max_video_height(Some(180));
    assert!(matches!(harness.actor.video, VideoState::Waiting { .. }));
    harness.actor.on_paused(true);
    harness.actor.on_paused(false);

    // Act: the publisher drops the rendition that still plays
    harness.catalog(1, &[&low]);

    // Assert
    let current = harness.actor.video.playing().expect("video");
    assert_eq!(current.track.name, "low");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switch_whose_rendition_is_refused_does_not_block_later_choices() {
    // Arrange: `mid` is chosen and its SUBSCRIBE fails
    let tracks = [
        video_track("video", 720),
        video_track("mid", 360),
        video_track("low", 180),
    ];
    let tracks: Vec<&str> = tracks.iter().map(String::as_str).collect();
    let mut harness = Harness::playing("refused-switch", &tracks).await;
    harness.video(1, 0, SECOND);
    harness.actor.on_set_max_video_height(Some(360));
    let pending = harness.pending_seq();
    harness
        .actor
        .on_video_ended(pending, Some("SUBSCRIBE failed".to_string()));

    // Act
    harness.actor.on_set_max_video_height(Some(180));
    harness.video(1, 1, SECOND + FRAME);

    // Assert
    let selected = harness.actor.selected_video.as_ref().expect("video");
    assert_eq!(selected.name, "low");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rendition_whose_fetch_is_a_group_behind_does_not_replay_it() {
    // Arrange: the old rendition already plays group 6
    let (video, low) = (video_track("video", 720), video_track("low", 180));
    let mut harness = Harness::playing("behind-switch", &[&video, &low, AUDIO]).await;
    harness.video(5, 0, 5 * SECOND);
    harness.audio(1, 0, 6 * SECOND);
    harness.actor.on_set_max_video_height(Some(180));
    let incoming = harness.pending_seq();
    harness.video(6, 0, 6 * SECOND);
    harness.video_steps().await;
    harness.audio_steps().await;

    // Act: the joining FETCH of the new rendition answers with group 5
    harness.video_of(incoming, 5, 0, 5 * SECOND);

    // Assert
    let audio = harness.audio_steps().await;
    let video = decoded(&harness.video_steps().await);
    assert!(
        !audio.contains(&AudioStep::Flush) && video.is_empty(),
        "audio {audio:?}, video decoded again {video:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_track_that_restarts_its_group_ids_plays_again_after_a_switch() {
    // Arrange: a switch started at group 101
    let (video, low) = (video_track("video", 720), video_track("low", 180));
    let mut harness = Harness::playing("restarted-ids", &[&video, &low]).await;
    harness.video(100, 0, SECOND);
    harness.actor.on_set_max_video_height(Some(180));
    let low = harness.pending_seq();
    harness.video_of(low, 101, 0, 2 * SECOND);

    // Act: the track ends and starts again from group 0
    harness.actor.on_video_ended(low, None);
    harness.video_steps().await;
    harness.video_of(low, 0, 0, 3 * SECOND);

    // Assert
    let steps = harness.video_steps().await;
    assert_eq!(decoded(&steps), [3 * SECOND as i64]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_after_a_restart_from_group_0_is_not_taken_for_an_old_group() {
    // Arrange: the track ended at group 100 and plays again from group 0
    let video = video_track("video", 720);
    let mut harness = Harness::playing("restarted-reset", &[&video]).await;
    let seq = harness.actor.video.playing().expect("video").seq;
    harness.video(100, 0, SECOND);
    harness.actor.on_video_ended(seq, None);
    harness.video(0, 0, 2 * SECOND);
    harness.video_steps().await;

    // Act
    harness.actor.on_video_reset(seq, 0);
    harness.video(0, 1, 2 * SECOND + FRAME);

    // Assert: the rest of group 0 is lost, so its frames wait for a keyframe
    let steps = harness.video_steps().await;
    assert_eq!(steps, []);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_object_does_not_discard_the_frames_before_it() {
    // Arrange
    let video = video_track("video", 720);
    let mut harness = Harness::playing("gap", &[&video]).await;

    // Act: object 2 of group 1 is lost
    harness.video(1, 0, SECOND);
    harness.video(1, 1, SECOND + FRAME);
    harness.video(1, 3, SECOND + 3 * FRAME);
    harness.video(2, 0, 2 * SECOND);

    // Assert
    let steps = harness.video_steps().await;
    assert!(!steps.contains(&VideoStep::Flush), "{steps:?}");
    assert_eq!(
        decoded(&steps),
        [SECOND, SECOND + FRAME, 2 * SECOND].map(|capture| capture as i64)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_queue_does_not_discard_the_frames_the_app_took() {
    // Arrange: the app took the keyframe, then stopped reading
    let video = video_track("video", 720);
    let mut harness = Harness::playing("full-queue", &[&video]).await;
    harness.video(1, 0, SECOND);
    harness.video_steps().await;

    // Act
    let full = MAX_QUEUED_VIDEO_FRAMES as u64 + 1;
    for frame in 1..=full {
        harness.video(1, frame, SECOND + frame * FRAME);
    }
    harness.video(2, 0, 10 * SECOND);

    // Assert
    let steps = harness.video_steps().await;
    assert!(!steps.contains(&VideoStep::Flush), "{steps:?}");
    assert_eq!(decoded(&steps), [10 * SECOND as i64]);
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_held_for_a_missing_group_does_not_play_after_a_pause() {
    // Arrange: group 2 waits for the end of group 1
    let video = video_track("video", 720);
    let mut harness = Harness::playing("held-pause", &[&video, AUDIO]).await;
    harness.audio(1, 0, SECOND);
    harness.audio(2, 0, SECOND + FRAME);
    harness.audio_steps().await;

    // Act
    harness.actor.on_paused(true);
    let deadline = harness.actor.audio_deadline();
    harness.actor.on_paused(false);
    harness.audio_steps().await;
    harness.audio(9, 0, 9 * SECOND);

    // Assert: nothing waits while paused, and live audio plays at once on resume
    assert_eq!(deadline, None);
    let steps = harness.audio_steps().await;
    assert!(
        matches!(steps[..], [AudioStep::Decode { capture_micros, .. }] if capture_micros == 9 * SECOND as i64),
        "{steps:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cached_frames_of_a_join_do_not_grow_the_buffer() {
    // Arrange: audio plays with an even arrival, then video is subscribed in the middle of a group
    let video = video_track("video", 720);
    let mut harness = Harness::with_maximum_buffer("cached-join", &[&video, AUDIO], 3_000).await;
    let now = harness.actor.now_micros();
    for at in [now - FRAME as i64, now] {
        lock(&harness.actor.shared).playout.push_audio(
            CaptureTime::from_micros(at),
            AudioChunk::new(vec![0.1; 960], 48_000, 1),
            LocalTime::from_micros(at),
        );
    }
    let target = |actor: &Actor| lock(&actor.shared).playout.stats().target_buffer;
    let before = target(&harness.actor);
    let VideoState::Single(sub) = &mut harness.actor.video else {
        panic!("expected one video subscription");
    };
    sub.largest = Some(Location {
        group_id: 1,
        object_id: 1,
    });

    // Act: the joining FETCH delivers frames captured 5 s ago
    let old = now as u64 - 5 * SECOND;
    harness.video(1, 0, old);
    harness.video(1, 1, old + FRAME);

    // Assert
    let after = target(&harness.actor);
    assert!(
        after < before + Duration::from_millis(100),
        "target buffer went from {before:?} to {after:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_player_of_the_screen_does_not_show_the_camera_once_the_screen_stops() {
    // Arrange
    let (screen, camera) = (video_track("screen", 720), video_track("camera", 720));
    let mut harness = Harness::playing("requested-source", &[&screen]).await;
    harness.actor.options.video = Some("screen".to_string());

    // Act
    harness.catalog(1, &[&camera, AUDIO]);

    // Assert
    let shown = harness.actor.selected_video.as_ref();
    assert_eq!(shown.map(|track| track.name.as_str()), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_the_app_does_not_read_is_bounded() {
    // Arrange
    let mut harness = Harness::playing("unread-audio", &[AUDIO]).await;

    // Act: one minute of 20 ms packets
    for packet in 0..3_000 {
        harness.audio(1, packet, SECOND + packet * FRAME);
    }

    // Assert: at most 10 s of them wait
    let waiting = harness.audio_steps().await.len();
    assert!(waiting <= 500, "{waiting} steps wait");
}

/// Plays 200 ms of sound and 2 s of an Opus DTX silence (one packet every
/// 400 ms), and returns the audio breaks counted. With `engine_builds` the
/// DTX packets are marked and the chunk is built as `PlayerEngine::push_audio`
/// builds it; otherwise every DTX tick is pushed as `AudioChunk::silent`.
fn breaks_over_dtx(engine_builds: bool) -> u32 {
    // Arrange
    let mut shared = Shared::new(
        BufferPolicy {
            minimum: Duration::from_millis(100),
            maximum: Duration::from_millis(500),
        },
        0,
    );
    let mut out = vec![0.0; 960];
    for tick in 0..120i64 {
        let now = tick * FRAME as i64;
        let packet = match tick {
            0..10 => Some((vec![0.1; 960], false)),
            _ if tick % 20 == 10 => Some((vec![0.0; 960], true)),
            _ => None,
        };
        if let Some((pcm, dtx)) = packet {
            let chunk = if engine_builds {
                if dtx {
                    shared.mark_dtx(now);
                }
                shared.audio_chunk(now, pcm, 48_000, 1)
            } else if dtx {
                AudioChunk::silent(48_000, 1, 960)
            } else {
                AudioChunk::new(pcm, 48_000, 1)
            };
            shared.playout.push_audio(
                CaptureTime::from_micros(now),
                chunk,
                LocalTime::from_micros(now),
            );
        }
        shared
            .playout
            .render_audio(&mut out, LocalTime::from_micros(now));
    }
    shared.playout.stats().audio_breaks
}

#[test]
fn an_opus_dtx_silence_is_not_a_break() {
    // Act: once as `PlayerEngine::push_audio` builds every chunk, once marked silent
    let pushed = breaks_over_dtx(true);
    let marked = breaks_over_dtx(false);

    // Assert
    assert_eq!((pushed, marked), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_one_byte_audio_packet_is_remembered_as_dtx() {
    // Arrange
    let video = video_track("video", 720);
    let mut harness = Harness::playing("dtx-mark", &[&video, AUDIO]).await;
    let seq = harness.actor.audio_current.as_ref().expect("audio").seq;

    // Act: a publisher sends a 1-byte Opus DTX packet
    harness
        .actor
        .on_audio_object(seq, object(1, 0, SECOND, &[0x00]));

    // Assert
    let mut shared = lock(&harness.actor.shared);
    let chunk = shared.audio_chunk(SECOND as i64, vec![0.0; 960], 48_000, 1);
    assert!(chunk.silent);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switch_keeps_the_old_rendition_until_the_new_one_plays() {
    // Arrange: the player is asked for the lower rendition in the middle of group 10
    let (video, low) = (video_track("video", 720), video_track("low", 180));
    let mut harness = Harness::playing("splice-until-played", &[&video, &low]).await;
    harness.video(10, 0, SECOND);
    let old = harness.actor.video.playing().expect("video").seq;
    harness.actor.on_set_max_video_height(Some(180));
    let incoming = harness.pending_seq();
    harness.video_steps().await;
    harness.video_of(incoming, 10, 0, SECOND);

    // Act: the old group goes on while the new rendition waits for group 11
    for object_id in 1..5 {
        harness.video_of(old, 10, object_id, SECOND + object_id * FRAME);
    }

    // Assert: every frame of the old group is decoded
    let expected: Vec<i64> = (1..5).map(|i| (SECOND + i * FRAME) as i64).collect();
    assert_eq!(decoded(&harness.video_steps().await), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_with_b_frames_is_decoded_whole() {
    // Arrange: I P B B P B B in decode order, with their presentation times
    let video = video_track("video", 720);
    let mut harness = Harness::playing("b-frames", &[&video]).await;
    let presentation = [0, 3, 1, 2, 6, 4, 5].map(|frame| SECOND + frame * FRAME);

    // Act
    for (object_id, capture) in (0..).zip(presentation) {
        harness.video(10, object_id, capture);
    }

    // Assert
    let steps = harness.video_steps().await;
    assert!(!steps.contains(&VideoStep::Flush), "{steps:?}");
    assert_eq!(decoded(&steps), presentation.map(|capture| capture as i64));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_update_during_a_switch_names_the_rendition_that_plays() {
    // Arrange: a switch to the lower rendition waits for its start group
    let (video, low) = (video_track("video", 720), video_track("low", 180));
    let mut harness = Harness::playing("catalog-in-switch", &[&video, &low]).await;
    harness.video(10, 0, SECOND);
    harness.actor.on_set_max_video_height(Some(180));
    harness.pending_seq();

    // Act
    harness.catalog(1, &[&video, &low]);

    // Assert
    assert_eq!(harness.actor.state.video_track.as_deref(), Some("video"));
    assert_eq!(harness.actor.state.height, Some(720));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_video_or_audio_subscription_is_reported_until_it_starts() {
    // Arrange
    let video = video_track("video", 720);
    let mut harness = Harness::playing("refused-media", &[&video, AUDIO]).await;
    let publisher = harness.relay.connect().await;
    let room = ["anon", "published"];
    let broadcast = moq_wasm::media::create_broadcast(&publisher, &room)
        .announce()
        .await
        .unwrap();
    let _writer = broadcast
        .publish_track("any", Default::default())
        .await
        .unwrap();
    // A subscription to hand the actor as the one its reader started.
    let subscription = Arc::new(
        harness
            .actor
            .session
            .subscribe(&room, "any", Default::default())
            .await
            .unwrap(),
    );
    let video = harness.actor.video.playing().expect("video").seq;
    let audio = harness.actor.audio_current.as_ref().expect("audio").seq;
    let refused = || Some("SUBSCRIBE failed: no".to_string());

    // Act / Assert: each kind shows its own refusal, and only it clears it
    harness.actor.on_video_ended(video, refused());
    harness.actor.on_audio_started(audio, subscription.clone());
    assert_eq!(
        harness.actor.state.error.as_deref(),
        Some("video: SUBSCRIBE failed: no")
    );
    harness.actor.on_video_started(video, subscription.clone());
    assert_eq!(harness.actor.state.error, None);
    harness.actor.on_audio_ended(audio, refused());
    harness.actor.on_video_started(video, subscription.clone());
    assert_eq!(
        harness.actor.state.error.as_deref(),
        Some("audio: SUBSCRIBE failed: no")
    );
    harness.actor.on_audio_started(audio, subscription);
    assert_eq!(harness.actor.state.error, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_rendition_of_a_switch_is_not_reported() {
    // Arrange
    let (video, low) = (video_track("video", 720), video_track("low", 180));
    let mut harness = Harness::playing("refused-rendition", &[&video, &low]).await;
    harness.video(1, 0, SECOND);
    harness.actor.on_set_max_video_height(Some(180));
    let pending = harness.pending_seq();

    // Act
    harness
        .actor
        .on_video_ended(pending, Some("SUBSCRIBE failed: no".to_string()));

    // Assert
    assert_eq!(harness.actor.state.error, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_of_a_group_not_seen_yet_does_not_stop_the_group_that_plays() {
    // Arrange
    let video = video_track("video", 720);
    let mut harness = Harness::playing("unseen-reset", &[&video]).await;
    let seq = harness.actor.video.playing().expect("video").seq;
    harness.video(1, 0, SECOND);
    harness.video_steps().await;

    // Act: group 2 is reset before an object of it arrived
    harness.actor.on_video_reset(seq, 2);
    harness.video(1, 1, SECOND + FRAME);

    // Assert
    let steps = harness.video_steps().await;
    assert_eq!(decoded(&steps), [(SECOND + FRAME) as i64], "{steps:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_before_the_splice_start_does_not_stop_the_old_rendition() {
    // Arrange: the switch starts at group 11, so the old rendition plays group 10 out
    let (video, low) = (video_track("video", 720), video_track("low", 180));
    let mut harness = Harness::playing("handover-reset", &[&video, &low]).await;
    harness.video(10, 0, SECOND);
    let old = harness.actor.video.playing().expect("video").seq;
    harness.actor.on_set_max_video_height(Some(180));
    let incoming = harness.pending_seq();
    harness.video_of(incoming, 10, 0, SECOND);
    assert!(matches!(
        harness.actor.video,
        VideoState::HandingOver { .. }
    ));
    harness.video_steps().await;

    // Act: the new rendition's group 10 is reset
    harness.actor.on_video_reset(incoming, 10);
    harness.video_of(old, 10, 1, SECOND + FRAME);

    // Assert
    let steps = harness.video_steps().await;
    assert_eq!(decoded(&steps), [(SECOND + FRAME) as i64], "{steps:?}");
}
