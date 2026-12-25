use std::{collections::VecDeque, sync::Arc};

use anyhow::bail;
use tokio::sync::oneshot;

use crate::modules::{
    executor,
    moqt::{
        control_plane::error_codes::RequestErrorCode, version::CONTROL_MESSAGE_RESPONSE_TIMEOUT,
    },
};

pub(crate) type UpdateOutcome = Result<(), (RequestErrorCode, String)>;

#[derive(Debug, Default)]
pub(crate) struct UpdateWaiters {
    pending: std::sync::Mutex<VecDeque<oneshot::Sender<UpdateOutcome>>>,
    admission: tokio::sync::Mutex<()>,
    answered: tokio::sync::Notify,
}

impl UpdateWaiters {
    /// Waits until fewer than `limit` updates are unanswered (draft-23
    /// MAX_REQUEST_UPDATES, 0 for no limit). Fails when none is answered in
    /// time.
    pub(crate) async fn admit(
        &self,
        limit: u64,
    ) -> anyhow::Result<tokio::sync::MutexGuard<'_, ()>> {
        let admission = self.admission.lock().await;
        while limit != 0 && self.lock().len() as u64 >= limit {
            executor::timeout(CONTROL_MESSAGE_RESPONSE_TIMEOUT, self.answered.notified())
                .await
                .map_err(|_| anyhow::anyhow!("no REQUEST_UPDATE credit"))?;
        }
        Ok(admission)
    }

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
            self.answered.notify_one();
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
        self.pending
            .lock()
            .expect("draft-18 update waiters poisoned")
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
    pub(crate) async fn wait(self) -> anyhow::Result<()> {
        let Some(receiver) = self.0 else {
            return Ok(());
        };
        match executor::timeout(CONTROL_MESSAGE_RESPONSE_TIMEOUT, receiver).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err((code, reason)))) => {
                bail!("the peer rejected the update with {code:?}: {reason}")
            }
            Ok(Err(_)) => bail!("the subscription ended before the peer answered the update"),
            Err(()) => bail!("the peer did not answer the update in time"),
        }
    }
}

#[cfg(test)]
mod tests {
    mod properties {
        use std::{collections::VecDeque, sync::Arc};

        use proptest::{collection::vec, prelude::*};
        use tokio::sync::oneshot::error::TryRecvError;

        use super::super::{QueuedUpdate, UpdateAnswer, UpdateWaiters};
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

        fn answer_to(update: usize) -> Result<(), (RequestErrorCode, String)> {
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
