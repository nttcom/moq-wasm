//! Rendition switches, video enable/disable, pause and adaptive quality.

use playout::LocalTime;

use crate::{
    player::{
        PlayerStatus,
        actor::{ADAPT_INTERVAL_MS, Actor, VideoState, VideoSub},
        reader::Kind,
        splice::{RenditionSplice, SpliceStart},
        track::{self, Track},
        video_payload::VideoPayload,
    },
    runtime::lock,
};

impl Actor {
    pub(super) fn start_incoming(&mut self, seq: u64, start: SpliceStart) {
        let state = self.video.take();
        let (playing, incoming, splice) = match state {
            VideoState::Waiting {
                playing,
                incoming,
                splice,
            } => (playing, incoming, splice),
            other => {
                self.video = other;
                return;
            }
        };
        if incoming.seq != seq {
            self.video = VideoState::Waiting {
                playing,
                incoming,
                splice,
            };
            return;
        }
        if !start.aligned {
            self.cut_video();
            self.newest_video_group = None;
            self.video = VideoState::Single(incoming);
        } else if !playing.ended {
            let subscription = playing.subscription.clone();
            self.end_before_group(subscription.as_ref(), playing.seq, start.group_id);
            self.video = VideoState::HandingOver {
                playing: incoming,
                retiring: playing,
                splice,
            };
        } else {
            self.video = VideoState::Single(incoming);
        }
        self.restart_adaptation();
        // The rendition that now plays started while it was waited for.
        if self
            .video
            .playing()
            .is_some_and(|sub| sub.subscription.is_some())
        {
            self.clear_media_error("video");
        }
        let track = self.video.playing().map(|sub| sub.track.clone());
        self.set_state_video(track.as_ref());
        self.publish_state();
    }

    fn restart_adaptation(&mut self) {
        let now = LocalTime::from_micros(self.now_micros());
        self.adaptive.restart(now);
        self.next_adapt_at_ms = 0.0;
    }

    pub(super) fn retire_outgoing(&mut self, seq: u64) {
        let state = self.video.take();
        self.video = match state {
            VideoState::HandingOver {
                playing, retiring, ..
            } if retiring.seq == seq => VideoState::Single(playing),
            other => other,
        };
    }

    pub(crate) fn start_video_fresh(&mut self, track: Track) {
        if !self.video_enabled {
            return;
        }
        let sub = self.spawn_video_sub(track.clone());
        self.video = VideoState::Single(Box::new(sub));
        self.restart_adaptation();
        self.selected_video = Some(track);
    }

    pub(crate) fn switch_video_to(&mut self, track: Track) {
        if !self.video_enabled {
            self.selected_video = Some(track.clone());
            self.set_state_video(Some(&track));
            return;
        }
        if !matches!(self.video, VideoState::Single(_)) {
            self.abandon_switch();
        }
        if let Some(current) = self.video.playing() {
            if current.track.name == track.name {
                self.selected_video = Some(track);
                return;
            }
            if current.track.alt_group.is_some() && current.track.alt_group == track.alt_group {
                self.begin_video_splice(track);
                return;
            }
        }
        self.switch_video_fresh(track);
    }

    /// Replaces the playing track with a fresh subscription, as a catalog
    /// change does.
    pub(crate) fn switch_video_fresh(&mut self, track: Track) {
        if !self.video_enabled {
            self.selected_video = Some(track.clone());
            self.set_state_video(Some(&track));
            return;
        }
        let had_current = !matches!(self.video, VideoState::None);
        self.clear_video_subs();
        if had_current {
            self.cut_video();
            self.restart_adaptation();
        }
        self.selected_video = Some(track.clone());
        let sub = self.spawn_video_sub(track.clone());
        self.video = VideoState::Single(Box::new(sub));
        self.set_state_video(Some(&track));
    }

    fn begin_video_splice(&mut self, track: Track) {
        let playing = match self.video.take() {
            VideoState::Single(playing) => playing,
            other => {
                self.video = other;
                return;
            }
        };
        let splice = RenditionSplice::new(self.newest_video_group);
        let incoming = self.spawn_video_sub(track.clone());
        self.video = VideoState::Waiting {
            playing,
            incoming: Box::new(incoming),
            splice,
        };
        self.selected_video = Some(track);
    }

    fn spawn_video_sub(&mut self, track: Track) -> VideoSub {
        self.video_seq = self.video_seq.wrapping_add(1).max(1);
        let seq = self.video_seq;
        let namespace = track::subscribe_namespace(&track, &self.namespace);
        let abort = self.start_media_reader(namespace, track.name.clone(), Kind::Video, seq);
        VideoSub {
            track,
            seq,
            subscription: None,
            abort,
            ended: false,
            largest: None,
            payload: VideoPayload::default(),
        }
    }

    /// Abandons a switch: a waiting one restores the playing track's
    /// selection, a hand-over retires the old rendition.
    fn abandon_switch(&mut self) {
        let state = self.video.take();
        match state {
            VideoState::Waiting {
                playing, incoming, ..
            } => {
                drop(incoming);
                self.selected_video = Some(playing.track.clone());
                self.video = VideoState::Single(playing);
            }
            VideoState::HandingOver {
                playing, retiring, ..
            } => {
                drop(retiring);
                self.video = VideoState::Single(playing);
            }
            other => self.video = other,
        }
    }

    /// Drops queued decodes, queues one `Flush` and resets the keyframe gate.
    pub(crate) fn cut_video(&mut self) {
        let dropped = self.video_queue.drop_decodes();
        self.record_dropped(dropped);
        if self.video_sequence.has_started() {
            self.video_queue.push_flush();
            self.video_sequence.reset_after_flush();
        } else {
            self.video_sequence.reset();
        }
    }

    pub(crate) fn stop_video(&mut self) {
        self.clear_video_subs();
        self.cut_video();
        self.video_configured = None;
        self.newest_video_group = None;
        self.last_video_capture.reset();
    }

    pub(crate) fn on_set_video_enabled(&mut self, enabled: bool) {
        if enabled == self.video_enabled {
            return;
        }
        self.video_enabled = enabled;
        if enabled {
            if self.state.status == PlayerStatus::Playing
                && self.video.playing().is_none()
                && let Some(track) = self.selected_video.clone()
            {
                let sub = self.spawn_video_sub(track.clone());
                self.video = VideoState::Single(Box::new(sub));
                self.restart_adaptation();
                self.set_state_video(Some(&track));
                self.publish_state();
            }
        } else {
            self.stop_video();
        }
    }

    pub(crate) fn on_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        self.paused = paused;
        lock(&self.shared).playout.set_paused(paused);
        self.abandon_switch();
        self.cut_video();
        self.audio_queue.drop_decodes();
        self.reset_audio_order();
        self.clear_audio_dtx();
        self.video_queue.push_flush();
        self.audio_queue.push_flush();
        if paused {
            self.audio_started = false;
            return;
        }
        self.audio_started = true;
        self.last_video_capture.reset();
        self.last_audio_capture.reset();
        let subscription = self
            .video
            .playing()
            .and_then(|sub| sub.subscription.clone());
        self.request_new_group(subscription.as_ref(), self.newest_video_group);
        self.video_sequence
            .mark_keyframe_requested(self.newest_video_group);
    }

    pub(crate) fn on_set_max_video_height(&mut self, height: Option<u32>) {
        self.options.max_video_height = height;
        self.maybe_adapt_video(true);
    }

    pub(crate) fn maybe_adapt_video(&mut self, force: bool) {
        let now = LocalTime::from_micros(self.now_micros());
        let now_ms = now.micros() as f64 / 1_000.0;
        // As the browser player's `videoSwitcher.waiting`: no new choice before
        // the incoming rendition has played, or the old one would be dropped.
        match &self.video {
            VideoState::Waiting { .. } => return,
            VideoState::HandingOver { splice, .. } if !splice.incoming_playing => return,
            _ => {}
        }
        if !force && now_ms < self.next_adapt_at_ms {
            return;
        }
        let Some(current) = self.video.playing().map(|sub| sub.track.clone()) else {
            return;
        };
        if !self.video_enabled || self.state.status != PlayerStatus::Playing {
            return;
        }
        if matches!(self.video, VideoState::HandingOver { .. }) {
            self.abandon_switch();
        }
        self.next_adapt_at_ms = now_ms + ADAPT_INTERVAL_MS;
        let ladder = track::video_ladder(&self.tracks, &current);
        let choice = self.adaptive.decide_under_height(
            now,
            &ladder,
            &current.name,
            self.options.max_video_height,
        );
        let Some(choice) = choice else {
            return;
        };
        if choice.name == current.name {
            return;
        }
        let Some(next_track) = track::video_named(&self.tracks, &choice.name) else {
            return;
        };
        tracing::debug!(
            track = %current.name,
            next_track = %choice.name,
            reason = ?choice.reason,
            "adaptive video quality"
        );
        self.switch_video_to(next_track);
        self.publish_state();
    }
}
