use std::{
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use tokio::sync::oneshot;

use crate::modules::{executor, extensions::mutex::lock_ignoring_poison};

enum AnswerSlot<T> {
    Waiting(oneshot::Sender<T>),
    Answered,
    TimedOut,
}

impl<T> std::fmt::Debug for AnswerSlot<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Waiting(_) => "Waiting",
            Self::Answered => "Answered",
            Self::TimedOut => "TimedOut",
        })
    }
}

#[derive(Debug)]
pub(crate) struct UpdateAnswerSlot<T>(Arc<Mutex<AnswerSlot<T>>>);

impl<T> Clone for UpdateAnswerSlot<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotOutcome {
    Delivered,
    AlreadyAnswered,
    Undelivered,
    TimedOut,
}

impl<T> UpdateAnswerSlot<T> {
    pub(crate) fn new() -> (Self, UpdateAnswerReceiver<T>) {
        let (sender, receiver) = oneshot::channel();
        let slot = Arc::new(Mutex::new(AnswerSlot::Waiting(sender)));
        let answer_receiver = UpdateAnswerReceiver {
            receiver,
            slot: Arc::downgrade(&slot),
        };
        (Self(slot), answer_receiver)
    }

    pub(crate) fn answer(&self, answer: T) -> SlotOutcome {
        let mut slot = lock_ignoring_poison(&self.0);
        if matches!(*slot, AnswerSlot::TimedOut) {
            return SlotOutcome::TimedOut;
        }
        let AnswerSlot::Waiting(sender) = std::mem::replace(&mut *slot, AnswerSlot::Answered)
        else {
            return SlotOutcome::AlreadyAnswered;
        };
        match sender.send(answer) {
            Ok(()) => SlotOutcome::Delivered,
            Err(_) => SlotOutcome::Undelivered,
        }
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> SlotState {
        match *lock_ignoring_poison(&self.0) {
            AnswerSlot::Waiting(_) => SlotState::Waiting,
            AnswerSlot::Answered => SlotState::Answered,
            AnswerSlot::TimedOut => SlotState::TimedOut,
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotState {
    Waiting,
    Answered,
    TimedOut,
}

#[derive(Debug)]
pub(crate) enum DueAnswer<T> {
    Answered(T),
    Dropped,
    TimedOut,
}

pub(crate) struct UpdateAnswerReceiver<T> {
    receiver: oneshot::Receiver<T>,
    slot: Weak<Mutex<AnswerSlot<T>>>,
}

impl<T> UpdateAnswerReceiver<T> {
    pub(crate) async fn within(mut self, timeout: Duration) -> DueAnswer<T> {
        if let Ok(answer) = executor::timeout(timeout, &mut self.receiver).await {
            return answer.map_or(DueAnswer::Dropped, DueAnswer::Answered);
        }
        if let Some(slot) = self.slot.upgrade() {
            let mut slot = lock_ignoring_poison(&slot);
            if matches!(*slot, AnswerSlot::Waiting(_)) {
                *slot = AnswerSlot::TimedOut;
                return DueAnswer::TimedOut;
            }
        }
        self.receiver
            .try_recv()
            .map_or(DueAnswer::Dropped, DueAnswer::Answered)
    }
}
