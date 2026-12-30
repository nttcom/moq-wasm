//! Catalog following, track selection and broadcast-lifecycle transitions.

use moq_wasm::ReceivedObject;
use playout::AdaptiveBitrate;

use crate::{
    player::{
        PlayerStatus,
        actor::{Actor, NO_PLAYABLE_ERROR, UNDECRYPTABLE_ERROR},
        track::{self, Track},
    },
    runtime::lock,
};

impl Actor {
    pub(super) fn on_catalog_object(&mut self, object: ReceivedObject) {
        if object.payload.is_empty()
            || self
                .catalog_newest_group
                .is_some_and(|newest| object.group_id < newest)
        {
            return;
        }
        match moq_wasm::media::Catalog::parse(&object.payload) {
            Ok(catalog) => {
                self.catalog_newest_group = Some(object.group_id);
                let tracks = catalog.tracks().to_vec();
                self.apply_catalog(tracks);
            }
            Err(error) => {
                let message = format!("catalog: {error}");
                tracing::debug!(error = %message, "catalog could not be read");
                if self.state.error.as_deref() != Some(message.as_str()) {
                    self.state.error = Some(message);
                    self.publish_state();
                }
            }
        }
    }

    /// The current catalog waits for a key; what plays goes on.
    pub(super) fn on_catalog_undecryptable(&mut self) {
        self.state.error = Some(UNDECRYPTABLE_ERROR.to_string());
        self.publish_state();
    }

    pub(super) fn on_catalog_ended(&mut self, reason: Option<String>) {
        self.catalog_newest_group = None;
        self.tracks.clear();
        let had_media = self.state.status != PlayerStatus::Waiting
            || self.video.playing().is_some()
            || self.audio_current.is_some();
        if had_media {
            self.selected_video = None;
            self.stop_media(PlayerStatus::Waiting, reason);
        } else if let Some(reason) = reason {
            if self.state.error.as_deref() != Some(reason.as_str()) {
                self.state.error = Some(reason);
                self.publish_state();
            }
        } else if self.state.error.is_some() {
            self.state.error = None;
            self.publish_state();
        }
    }

    fn apply_catalog(&mut self, tracks: Vec<Track>) {
        self.tracks = tracks;
        let old_video = self.selected_video.clone();
        let old_audio = self.audio_current.as_ref().map(|sub| sub.track.clone());
        let video = old_video
            .as_ref()
            .and_then(|track| track::video_named(&self.tracks, &track.name))
            .or_else(|| {
                track::select_video(
                    &self.tracks,
                    self.options.video.as_deref(),
                    self.options.max_video_height,
                )
            });
        let video_group_changed = old_video.as_ref().map(|track| track.render_group)
            != video.as_ref().map(|track| track.render_group);
        let keep_audio = if self.options.audio.is_none() && video_group_changed {
            None
        } else {
            old_audio
                .as_ref()
                .and_then(|track| track::audio_named(&self.tracks, &track.name))
        };
        let audio = keep_audio.or_else(|| {
            track::select_audio(&self.tracks, video.as_ref(), self.options.audio.as_deref())
        });
        if video.is_none() && audio.is_none() {
            self.selected_video = None;
            self.state.error = Some(NO_PLAYABLE_ERROR.to_string());
            self.stop_media(PlayerStatus::Waiting, Some(NO_PLAYABLE_ERROR.to_string()));
            return;
        }
        let was_waiting = self.state.status == PlayerStatus::Waiting;
        self.state.error = None;

        match (old_video.as_ref(), video.as_ref()) {
            (Some(old), Some(new)) if old.name == new.name => {
                self.selected_video = Some(new.clone());
                self.update_video_track(old, new);
                if self.video_enabled && self.video.playing().is_none() {
                    self.start_video_fresh(new.clone());
                }
                // During a switch the selection is the rendition that waits.
                let playing = self.video.playing().map(|sub| sub.track.clone());
                self.set_state_video(Some(playing.as_ref().unwrap_or(new)));
            }
            (Some(_), Some(new)) => {
                self.selected_video = Some(new.clone());
                self.switch_video_fresh(new.clone());
                self.set_state_video(Some(new));
            }
            (None, Some(new)) => {
                self.selected_video = Some(new.clone());
                self.start_video_fresh(new.clone());
                self.set_state_video(Some(new));
            }
            (_, None) => {
                self.selected_video = None;
                self.stop_video();
                self.set_state_video(None);
            }
        }

        match (old_audio.as_ref(), audio.as_ref()) {
            (Some(old), Some(new)) if old.name == new.name => {
                self.update_audio_track(old, new);
                self.set_state_audio(Some(new));
            }
            (_, Some(new)) => {
                if was_waiting {
                    self.start_audio_fresh(new.clone());
                } else {
                    self.switch_audio_to(new.clone());
                }
                self.set_state_audio(Some(new));
            }
            (_, None) => {
                self.stop_audio();
                self.set_state_audio(None);
            }
        }

        if was_waiting {
            self.state.status = PlayerStatus::Playing;
        }
        self.publish_state();
    }

    pub(super) fn stop_media(&mut self, status: PlayerStatus, error: Option<String>) {
        self.clear_video_subs();
        self.clear_audio_subs();
        let had_output = self.video_sequence.has_started()
            || self.audio_started
            || self.state.status == PlayerStatus::Playing;
        let dropped = self.video_queue.drop_decodes();
        self.record_dropped(dropped);
        self.audio_queue.drop_decodes();
        if had_output {
            self.video_queue.push_flush();
            self.audio_queue.push_flush();
        }
        {
            let mut shared = lock(&self.shared);
            shared.playout.reset();
            shared.clear_dtx();
        }
        if had_output {
            self.video_sequence.reset_after_flush();
        } else {
            self.video_sequence.reset();
        }
        self.video_configured = None;
        self.audio_configured = None;
        self.audio_started = false;
        self.newest_video_group = None;
        self.adaptive = AdaptiveBitrate::new();
        self.next_adapt_at_ms = 0.0;
        self.last_video_capture.reset();
        self.last_audio_capture.reset();
        self.set_state_video(None);
        self.set_state_audio(None);
        self.state.status = status;
        self.state.error = error;
        self.publish_state();
    }
}
