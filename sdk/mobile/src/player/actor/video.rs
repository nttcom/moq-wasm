//! Video subscription events through the keyframe gate and decoder steps.

use std::sync::Arc;

use mediapack::loc::{LocObject, from_extension_headers};
use moq_wasm::{ReceivedObject, Subscription};
use playout::{CaptureTime, DeliverySample, LocalTime};

use crate::{
    player::{
        VideoStep,
        actor::{Actor, MAX_QUEUED_VIDEO_FRAMES, VideoState, VideoSub},
        splice::OutgoingVerdict,
        track::{self, Track},
        video_payload::VideoPayload,
    },
    runtime::lock,
};

impl Actor {
    pub(crate) fn on_video_started(&mut self, seq: u64, subscription: Arc<Subscription>) {
        let pending =
            matches!(&self.video, VideoState::Waiting { incoming, .. } if incoming.seq == seq);
        let retiring =
            matches!(&self.video, VideoState::HandingOver { retiring, .. } if retiring.seq == seq);
        let Some(sub) = self.video.sub_mut(seq) else {
            return;
        };
        let was_ended = sub.ended;
        sub.ended = false;
        sub.subscription = Some(subscription.clone());
        sub.largest = subscription.largest();
        let largest = sub.largest.map(|location| location.group_id);
        if pending {
            if let VideoState::Waiting { splice, .. } = &mut self.video {
                splice.requested_after = largest;
            }
            self.request_new_group(Some(&subscription), largest);
        } else if was_ended && !retiring {
            self.request_new_group(Some(&subscription), largest);
        }
        if self.video.playing().is_some_and(|sub| sub.seq == seq) {
            self.clear_media_error("video");
        }
    }

    pub(crate) fn on_video_undecryptable(&mut self, seq: u64) {
        if !self.paused && self.video.sub(seq).is_some() {
            self.record_dropped(1);
        }
    }

    pub(crate) fn on_video_object(&mut self, seq: u64, object: ReceivedObject) {
        if self.paused || object.payload.is_empty() {
            return;
        }
        let group_id = object.group_id;
        match &mut self.video {
            VideoState::Single(sub) if sub.seq == seq => {}
            VideoState::Waiting {
                playing: outgoing,
                splice,
                ..
            }
            | VideoState::HandingOver {
                retiring: outgoing,
                splice,
                ..
            } if outgoing.seq == seq => match splice.accept_outgoing(group_id) {
                OutgoingVerdict::Play => {}
                OutgoingVerdict::Drop => return,
                OutgoingVerdict::Overrun => return self.retire_outgoing(seq),
            },
            VideoState::Waiting {
                incoming, splice, ..
            } if incoming.seq == seq => {
                let verdict = splice.accept_incoming(group_id, object.object_id);
                if let Some(start) = verdict.start {
                    self.start_incoming(seq, start);
                    if !verdict.play {
                        let subscription =
                            self.video.sub(seq).and_then(|sub| sub.subscription.clone());
                        self.request_new_group(
                            subscription.as_ref(),
                            Some(start.group_id.saturating_sub(1)),
                        );
                        return;
                    }
                }
                if !verdict.play {
                    return;
                }
            }
            VideoState::HandingOver {
                playing, splice, ..
            } if playing.seq == seq => {
                if !splice.accept_incoming(group_id, object.object_id).play {
                    return;
                }
            }
            _ => return,
        }
        self.record_newest_video_group(group_id);
        self.process_video_object(seq, object);
    }

    fn record_newest_video_group(&mut self, group_id: u64) {
        self.newest_video_group = Some(
            self.newest_video_group
                .map_or(group_id, |newest| newest.max(group_id)),
        );
    }

    fn process_video_object(&mut self, seq: u64, object: ReceivedObject) {
        let Some(sub) = self.video.sub(seq) else {
            return;
        };
        let track = sub.track.clone();
        let largest = sub.largest;
        let subscription = sub.subscription.clone();
        let cached = largest.is_some_and(|largest| {
            object.group_id < largest.group_id
                || (object.group_id == largest.group_id && object.object_id <= largest.object_id)
        });
        self.record_video_bytes(object.payload.len());
        if !self
            .video_sequence
            .is_new_location(object.group_id, object.object_id)
        {
            self.record_dropped(1);
            return;
        }
        let extensions = from_extension_headers(&object.extension_headers);
        let loc = LocObject {
            extensions,
            payload: object.payload.clone(),
        };
        let Some(capture_u64) = loc.timestamp().map(|timestamp| timestamp.micros()) else {
            return;
        };
        let capture = i64::try_from(capture_u64).unwrap_or(i64::MAX);
        let frame = {
            let Some(sub) = self.video.sub_mut(seq) else {
                return;
            };
            sub.payload.read(&loc)
        };
        let Some(frame) = frame else {
            return;
        };
        let arrival = self.now_micros();
        if !cached && self.last_video_capture.observe(capture, arrival) {
            self.handle_capture_jump(true, object.group_id);
        }
        if !cached {
            let mut shared = lock(&self.shared);
            shared.playout.video_arrived(
                CaptureTime::from_micros(capture),
                LocalTime::from_micros(arrival),
            );
        }
        let action =
            self.video_sequence
                .on_object(object.group_id, object.object_id, frame.keyframe);
        if action.needs_keyframe {
            let largest = self.newest_video_group.or(Some(object.group_id));
            self.request_new_group(subscription.as_ref(), largest);
        }
        if action.decode {
            if !cached && self.video_queue.queued_decodes() >= MAX_QUEUED_VIDEO_FRAMES {
                let dropped = self.video_queue.drop_decodes();
                self.record_dropped(dropped.saturating_add(1));
                let largest = self.newest_video_group.or(Some(object.group_id));
                self.video_sequence.force_keyframe(largest);
                self.request_new_group(subscription.as_ref(), largest);
            } else {
                if let Some(config) = track::video_configure(&track)
                    && self.video_configured.as_ref() != Some(&config)
                {
                    self.video_queue.push(config.clone(), cached);
                    self.video_configured = Some(config);
                }
                self.video_queue.push(
                    VideoStep::Decode {
                        data: frame.data.to_vec(),
                        capture_micros: capture,
                        keyframe: frame.keyframe,
                    },
                    cached,
                );
            }
        } else {
            self.record_dropped(1);
        }
        if !cached {
            let now = self.now_micros();
            let lag_ms = now as f64 / 1_000.0 - capture as f64 / 1_000.0;
            self.adaptive.observe(DeliverySample {
                arrived_at: LocalTime::from_micros(now),
                bytes: object.payload.len() as u64,
                lag_ms: Some(lag_ms),
            });
        }
        self.maybe_adapt_video(false);
    }

    pub(crate) fn on_video_reset(&mut self, seq: u64, group_id: u64) {
        if self
            .newest_video_group
            .is_some_and(|newest| group_id < newest)
        {
            return;
        }
        // The new rendition of a hand-over does not play the groups before
        // the splice start: the old one does.
        if let VideoState::HandingOver {
            playing, splice, ..
        } = &self.video
            && playing.seq == seq
            && splice.start().is_some_and(|start| group_id < start)
        {
            return;
        }
        if self.video.playing().is_some_and(|sub| sub.seq == seq) {
            if self.video_sequence.begin_gap(group_id) {
                let subscription = self
                    .video
                    .playing()
                    .and_then(|sub| sub.subscription.clone());
                self.request_new_group(subscription.as_ref(), Some(group_id));
            }
            return;
        }
        let mut request = None;
        if let VideoState::Waiting {
            incoming, splice, ..
        } = &mut self.video
            && incoming.seq == seq
        {
            let ask = !splice.asked_again
                && splice.start().is_none()
                && splice.requested_after.is_none_or(|after| group_id > after);
            if ask {
                splice.asked_again = true;
                request = incoming.subscription.clone();
            }
        }
        if let Some(subscription) = request {
            self.request_new_group(Some(&subscription), Some(group_id));
        }
    }

    pub(crate) fn on_video_ended(&mut self, seq: u64, reason: Option<String>) {
        let state = self.video.take();
        self.video = match state {
            VideoState::Waiting {
                playing, incoming, ..
            } if incoming.seq == seq => {
                tracing::debug!(seq, reason = ?reason, "incoming video subscription ended");
                self.selected_video = Some(playing.track.clone());
                VideoState::Single(playing)
            }
            VideoState::HandingOver {
                playing, retiring, ..
            } if retiring.seq == seq => {
                tracing::debug!(
                    seq,
                    reason = ?reason,
                    "retiring video subscription ended"
                );
                VideoState::Single(playing)
            }
            other => other,
        };
        let Some(sub) = self.video.sub_mut(seq) else {
            return;
        };
        tracing::debug!(seq, reason = ?reason, "current video subscription ended");
        sub.ended = true;
        sub.subscription = None;
        if let VideoState::HandingOver { .. } = self.video
            && let VideoState::HandingOver { playing, .. } = self.video.take()
        {
            self.video = VideoState::Single(playing);
        }
        self.cut_video();
        // The track may start again from a lower group.
        self.newest_video_group = None;
        if let Some(reason) = reason {
            self.report_media_error("video", &reason);
        }
    }

    pub(crate) fn on_end_before_failed(&mut self, seq: u64) {
        self.retire_outgoing(seq);
    }

    pub(crate) fn update_video_track(&mut self, old: &Track, new: &Track) {
        let config_changed =
            old.codec != new.codec || old.width != new.width || old.height != new.height;
        let update = |sub: &mut VideoSub| {
            if sub.track.name == new.name {
                sub.track = new.clone();
                if config_changed {
                    sub.payload = VideoPayload::default();
                }
            }
        };
        match &mut self.video {
            VideoState::None => {}
            VideoState::Single(sub) => update(sub),
            VideoState::Waiting {
                playing, incoming, ..
            } => {
                update(playing);
                update(incoming);
            }
            VideoState::HandingOver {
                playing, retiring, ..
            } => {
                update(playing);
                update(retiring);
            }
        }
        if !config_changed {
            return;
        }
        let played = self.video_sequence.has_started();
        self.cut_video();
        if played {
            let subscription = self
                .video
                .playing()
                .and_then(|sub| sub.subscription.clone());
            self.request_new_group(subscription.as_ref(), self.newest_video_group);
        }
    }
}
