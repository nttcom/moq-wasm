use std::{collections::VecDeque, sync::Arc};

use tokio::sync::oneshot;

use crate::{
    modules::{
        executor,
        moqt::{
            control_plane::error_codes::RequestErrorCode, version::CONTROL_MESSAGE_RESPONSE_TIMEOUT,
        },
    },
    object::Location,
};

/// REQUEST_OK with its LARGEST_OBJECT, or REQUEST_ERROR.
pub(crate) type UpdateOutcome = Result<Option<Location>, (RequestErrorCode, String)>;

/// Why an update got no REQUEST_OK.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UpdateFailure {
    #[error("the peer rejected the update with {0:?}: {1}")]
    Refused(RequestErrorCode, String),
    #[error("the subscription ended before the peer answered the update")]
    Ended,
    #[error("the peer did not answer the update in time")]
    TimedOut,
}

#[derive(Debug, Default)]
pub(crate) struct UpdateWaiters(std::sync::Mutex<VecDeque<oneshot::Sender<UpdateOutcome>>>);

impl UpdateWaiters {
    pub(crate) fn enqueue(self: &Arc<Self>) -> QueuedUpdate {
        let (answer_sender, answer) = oneshot::channel();
        self.lock().push_back(answer_sender);
        QueuedUpdate {
            waiters: self.clone(),
            answer,
        }
    }

    pub(crate) fn answer_front(&self, outcome: UpdateOutcome) {
        let waiter = self.lock().pop_front();
        if let Some(waiter) = waiter {
            let _ = waiter.send(outcome);
        }
    }

    fn withdraw_unwritten(&self) {
        self.lock().pop_back();
    }

    #[cfg(test)]
    pub(crate) fn receivers_held(&self) -> Vec<bool> {
        self.lock()
            .iter()
            .map(|waiter| !waiter.is_closed())
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<oneshot::Sender<UpdateOutcome>>> {
        self.0.lock().expect("draft-18 update waiters poisoned")
    }
}

#[must_use]
pub(crate) struct QueuedUpdate {
    waiters: Arc<UpdateWaiters>,
    answer: oneshot::Receiver<UpdateOutcome>,
}

impl QueuedUpdate {
    pub(crate) fn written(self) -> UpdateAnswer {
        UpdateAnswer(Some(self.answer))
    }

    pub(crate) fn withdraw_unwritten(self) {
        self.waiters.withdraw_unwritten();
    }
}

pub(crate) struct UpdateAnswer(pub(super) Option<oneshot::Receiver<UpdateOutcome>>);

impl UpdateAnswer {
    pub(crate) async fn wait(self) -> Result<Option<Location>, UpdateFailure> {
        let Some(receiver) = self.0 else {
            return Ok(None);
        };
        match executor::timeout(CONTROL_MESSAGE_RESPONSE_TIMEOUT, receiver).await {
            Ok(Ok(Ok(largest))) => Ok(largest),
            Ok(Ok(Err((code, reason)))) => Err(UpdateFailure::Refused(code, reason)),
            Ok(Err(_)) => Err(UpdateFailure::Ended),
            Err(()) => Err(UpdateFailure::TimedOut),
        }
    }
}

#[cfg(test)]
mod tests {
    mod properties {
        use std::{collections::VecDeque, sync::Arc};

        use proptest::{collection::vec, prelude::*};
        use tokio::sync::oneshot::error::TryRecvError;

        use super::super::{QueuedUpdate, UpdateAnswer, UpdateOutcome, UpdateWaiters};
        use crate::modules::moqt::control_plane::error_codes::RequestErrorCode;

        #[derive(Debug, Clone, Copy)]
        enum Op {
            Start,
            WriteDone,
            WriteFail,
            Timeout,
            PeerAnswer,
        }

        fn ops() -> impl Strategy<Value = Vec<Op>> {
            let op = prop_oneof![
                Just(Op::Start),
                Just(Op::WriteDone),
                Just(Op::WriteFail),
                Just(Op::Timeout),
                Just(Op::PeerAnswer),
            ];
            vec(op, 0..48)
        }

        fn answer_to(update: usize) -> UpdateOutcome {
            Err((RequestErrorCode::InternalError, update.to_string()))
        }

        proptest! {
            #[test]
            fn every_answer_reaches_the_update_it_answers(ops in ops()) {
                // Arrange
                let waiters = Arc::new(UpdateWaiters::default());
                let mut queued: Option<(usize, QueuedUpdate)> = None;
                let mut waiting: Vec<(usize, UpdateAnswer)> = Vec::new();
                let mut peer_unanswered = VecDeque::new();
                let mut next_update = 0;

                // Act
                for op in ops {
                    match op {
                        Op::Start if queued.is_none() => {
                            queued = Some((next_update, waiters.enqueue()));
                            next_update += 1;
                        }
                        Op::WriteDone => {
                            if let Some((update, queued)) = queued.take() {
                                waiting.push((update, queued.written()));
                                peer_unanswered.push_back(update);
                            }
                        }
                        Op::WriteFail => {
                            if let Some((_, queued)) = queued.take() {
                                queued.withdraw_unwritten();
                            }
                        }
                        Op::Timeout if !waiting.is_empty() => {
                            waiting.remove(0);
                        }
                        Op::PeerAnswer => {
                            if let Some(update) = peer_unanswered.pop_front() {
                                waiters.answer_front(answer_to(update));
                            }
                        }
                        _ => {}
                    }
                }

                // Assert
                for (update, UpdateAnswer(answer)) in waiting {
                    let mut answer = answer.expect("a draft-18 update has an answer");
                    match answer.try_recv() {
                        Ok(outcome) => prop_assert_eq!(outcome, answer_to(update)),
                        Err(TryRecvError::Empty) => {
                            prop_assert!(peer_unanswered.contains(&update));
                        }
                        Err(TryRecvError::Closed) => prop_assert!(false, "update {update} lost its waiter"),
                    }
                }
            }
        }
    }
}
