//! Audio subscription handling on the actor.

use std::sync::Arc;

use mediapack::loc::{LocObject, from_extension_headers};
use moq_wasm::{ReceivedObject, Subscription};

use crate::{
    player::{
        AudioStep,
        actor::{Actor, AudioSub},
        order::{AudioItem, AudioOrder},
        reader::Kind,
        track::{self, Track},
    },
    runtime::lock,
};

impl Actor {
    pub(crate) fn on_audio_started(&mut self, seq: u64, subscription: Arc<Subscription>) {
        let Some(sub) = self.audio_current.as_mut() else {
            return;
        };
        if sub.seq != seq {
            return;
        }
        let was_ended = sub.ended;
        sub.ended = false;
        sub.subscription = Some(subscription);
        if was_ended {
            self.audio_queue.drop_decodes();
            self.audio_queue.push_flush();
            self.last_audio_capture.reset();
            self.audio_started = true;
            self.clear_audio_dtx();
        }
        self.clear_media_error("audio");
    }

    pub(crate) fn on_audio_object(&mut self, seq: u64, object: ReceivedObject) {
        if self.paused || object.payload.is_empty() {
            return;
        }
        let arrival = self.now_micros();
        self.release_audio_with(seq, |order| order.push(object, arrival));
    }

    pub(crate) fn on_audio_end_of_group(&mut self, seq: u64, group_id: u64) {
        self.release_audio_with(seq, |order| order.end_group(group_id));
    }

    pub(crate) fn release_audio_due(&mut self) {
        let now = self.now_micros();
        let Some(seq) = self.audio_current.as_ref().map(|sub| sub.seq) else {
            return;
        };
        self.release_audio_with(seq, |order| order.release_due(now));
    }

    pub(crate) fn audio_deadline(&self) -> Option<i64> {
        self.audio_current
            .as_ref()
            .and_then(|sub| sub.order.deadline())
    }

    fn release_audio_with(
        &mut self,
        seq: u64,
        release: impl FnOnce(&mut AudioOrder) -> Vec<AudioItem>,
    ) {
        let Some(sub) = self.audio_current.as_mut() else {
            return;
        };
        if sub.seq != seq {
            return;
        }
        let released = release(&mut sub.order);
        for (object, arrival) in released {
            self.process_audio_object(seq, object, arrival);
        }
    }

    fn process_audio_object(&mut self, seq: u64, object: ReceivedObject, arrival: i64) {
        let Some(sub) = self.audio_current.as_ref() else {
            return;
        };
        if sub.seq != seq {
            return;
        }
        let track = sub.track.clone();
        let extensions = from_extension_headers(&object.extension_headers);
        let loc = LocObject {
            extensions,
            payload: object.payload.clone(),
        };
        let Some(capture_u64) = loc.timestamp().map(|timestamp| timestamp.micros()) else {
            return;
        };
        let capture = i64::try_from(capture_u64).unwrap_or(i64::MAX);
        if self.last_audio_capture.observe(capture, arrival) {
            self.handle_capture_jump(false, object.group_id);
        }
        if object.payload.len() <= 2 {
            lock(&self.shared).mark_dtx(capture);
        }
        self.record_audio_bytes(object.payload.len());
        let (sample_rate, channels) = track::audio_format(&track);
        let config = AudioStep::Configure {
            codec: track.codec.clone().unwrap_or_else(|| "opus".to_string()),
            sample_rate,
            channels,
        };
        if self.audio_configured.as_ref() != Some(&config) {
            self.audio_queue.push(config.clone());
            self.audio_configured = Some(config);
        }
        self.audio_queue.push(AudioStep::Decode {
            data: object.payload.to_vec(),
            capture_micros: capture,
        });
        self.audio_started = true;
    }

    pub(crate) fn on_audio_ended(&mut self, seq: u64, reason: Option<String>) {
        if let Some(sub) = self.audio_current.as_mut()
            && sub.seq == seq
        {
            tracing::debug!(seq, reason = ?reason, "current audio subscription ended");
            sub.ended = true;
            sub.subscription = None;
            self.reset_audio_order();
            if let Some(reason) = reason {
                self.report_media_error("audio", &reason);
            }
        }
    }

    /// Drops the audio that waits for a missing object and takes the next one
    /// as the first.
    pub(crate) fn reset_audio_order(&mut self) {
        if let Some(sub) = self.audio_current.as_mut() {
            sub.order = AudioOrder::new(sub.track.datagram);
        }
    }

    pub(crate) fn update_audio_track(&mut self, old: &Track, new: &Track) {
        let config_changed =
            old.codec != new.codec || track::audio_format(old) != track::audio_format(new);
        if let Some(sub) = self.audio_current.as_mut()
            && sub.track.name == new.name
        {
            sub.track = new.clone();
        }
        if !config_changed {
            return;
        }
        if self.audio_started {
            self.audio_queue.drop_decodes();
            self.audio_queue.push_flush();
            self.clear_audio_dtx();
        }
    }

    pub(crate) fn start_audio_fresh(&mut self, track: Track) {
        self.clear_audio_dtx();
        let sub = self.spawn_audio_sub(track);
        self.audio_current = Some(sub);
    }

    pub(crate) fn switch_audio_to(&mut self, track: Track) {
        self.clear_audio_dtx();
        if self.audio_started {
            self.audio_queue.drop_decodes();
            self.audio_queue.push_flush();
        }
        let sub = self.spawn_audio_sub(track);
        self.audio_current = Some(sub);
    }

    pub(crate) fn stop_audio(&mut self) {
        self.audio_current = None;
        self.audio_queue.drop_decodes();
        self.clear_audio_dtx();
        if self.audio_started {
            self.audio_queue.push_flush();
            self.audio_started = false;
        }
        self.audio_configured = None;
        self.last_audio_capture.reset();
    }

    fn spawn_audio_sub(&mut self, track: Track) -> AudioSub {
        self.audio_seq = self.audio_seq.wrapping_add(1).max(1);
        let seq = self.audio_seq;
        let namespace = track::subscribe_namespace(&track, &self.namespace);
        let abort = self.start_media_reader(namespace, track.name.clone(), Kind::Audio, seq);
        let order = AudioOrder::new(track.datagram);
        AudioSub {
            track,
            seq,
            subscription: None,
            abort,
            ended: false,
            order,
        }
    }
}
