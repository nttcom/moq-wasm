//! Pulled step queues for the platform's video and audio threads.

use std::{collections::VecDeque, sync::Mutex};

use tokio::sync::Notify;

use crate::{
    player::{AudioStep, VideoStep},
    runtime::lock,
};

struct State<T> {
    steps: VecDeque<T>,
    closed: bool,
}

/// A queue read with `next`, woken by the actor's pushes. Closing clears what
/// is queued so a closed stream returns `None` at once.
pub(crate) struct StepQueue<T> {
    state: Mutex<State<T>>,
    notify: Notify,
}

impl<T> StepQueue<T> {
    fn new() -> Self {
        Self {
            state: Mutex::new(State {
                steps: VecDeque::new(),
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    /// Changes the queued steps and wakes the reader; nothing once closed.
    fn update(&self, change: impl FnOnce(&mut VecDeque<T>)) {
        {
            let mut state = lock(&self.state);
            if state.closed {
                return;
            }
            change(&mut state.steps);
        }
        self.notify.notify_one();
    }

    fn remove(&self, predicate: impl Fn(&T) -> bool) -> usize {
        let mut state = lock(&self.state);
        let before = state.steps.len();
        state.steps.retain(|step| !predicate(step));
        before - state.steps.len()
    }

    fn count(&self, predicate: impl Fn(&T) -> bool) -> usize {
        let state = lock(&self.state);
        state.steps.iter().filter(|step| predicate(step)).count()
    }

    fn close(&self) {
        {
            let mut state = lock(&self.state);
            state.closed = true;
            state.steps.clear();
        }
        self.notify.notify_waiters();
    }

    pub(crate) async fn next(&self) -> Option<T> {
        loop {
            let notified = self.notify.notified();
            {
                let mut state = lock(&self.state);
                if let Some(step) = state.steps.pop_front() {
                    return Some(step);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

/// A video step and whether it belongs to the joined group (cached frames do
/// not count toward the queue limit).
pub(crate) struct VideoQueue(StepQueue<(VideoStep, bool)>);

impl VideoQueue {
    pub(crate) fn new() -> Self {
        Self(StepQueue::new())
    }

    pub(crate) fn push(&self, step: VideoStep, cached: bool) {
        self.0.update(|steps| steps.push_back((step, cached)));
    }

    pub(crate) async fn next(&self) -> Option<VideoStep> {
        self.0.next().await.map(|(step, _)| step)
    }

    pub(crate) fn close(&self) {
        self.0.close();
    }

    /// Queued frames that count toward the limit: the live ones.
    pub(crate) fn queued_decodes(&self) -> usize {
        self.0
            .count(|(step, cached)| !cached && matches!(step, VideoStep::Decode { .. }))
    }

    /// Drops queued `Decode` steps, keeping `Configure` and `Flush`.
    pub(crate) fn drop_decodes(&self) -> u32 {
        self.0
            .remove(|(step, _)| matches!(step, VideoStep::Decode { .. }))
            .try_into()
            .unwrap_or(u32::MAX)
    }

    /// Queues one `Flush`, unless the last step already is one.
    pub(crate) fn push_flush(&self) {
        self.0.update(|steps| {
            if !matches!(steps.back(), Some((VideoStep::Flush, _))) {
                steps.push_back((VideoStep::Flush, false));
            }
        });
    }
}

/// How much audio may wait for the platform to pull it.
const MAX_AUDIO_QUEUE_MICROS: i64 = 2_000_000;

pub(crate) struct AudioQueue(StepQueue<AudioStep>);

impl AudioQueue {
    pub(crate) fn new() -> Self {
        Self(StepQueue::new())
    }

    pub(crate) fn push(&self, step: AudioStep) {
        self.0.update(|steps| {
            if let AudioStep::Decode { capture_micros, .. } = &step {
                let oldest = capture_micros.saturating_sub(MAX_AUDIO_QUEUE_MICROS);
                steps.retain(|queued| match queued {
                    AudioStep::Decode { capture_micros, .. } => *capture_micros >= oldest,
                    _ => true,
                });
            }
            steps.push_back(step);
        });
    }

    pub(crate) fn next(&self) -> impl std::future::Future<Output = Option<AudioStep>> + '_ {
        self.0.next()
    }

    pub(crate) fn close(&self) {
        self.0.close();
    }

    pub(crate) fn drop_decodes(&self) -> u32 {
        self.0
            .remove(|step| matches!(step, AudioStep::Decode { .. }))
            .try_into()
            .unwrap_or(u32::MAX)
    }

    pub(crate) fn push_flush(&self) {
        self.0.update(|steps| {
            if !matches!(steps.back(), Some(AudioStep::Flush)) {
                steps.push_back(AudioStep::Flush);
            }
        });
    }
}
