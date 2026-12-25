use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::oneshot;

use crate::modules::{
    domain::session_id::SessionId, session::session_repository::SessionRepository,
};

/// Jobs a client session may have waiting before it is closed for not keeping
/// up.
const MAX_WAITING: usize = 16 * 1024;

type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

/// What is waiting to be sent to each session, so that no caller waits for a
/// peer: each session's jobs run one at a time, in the order pushed, on a task
/// that lives while there are any.
#[derive(Clone, Default)]
pub(crate) struct SessionQueues {
    queues: Arc<Mutex<Queues>>,
}

type Queues = HashMap<SessionId, SessionQueue>;

struct SessionQueue {
    waiting: VecDeque<Job>,
    _drain: DrainTask,
}

struct DrainTask {
    join_handle: tokio::task::JoinHandle<()>,
}

impl DrainTask {
    fn run(queues: Arc<Mutex<Queues>>, session_id: SessionId) -> Self {
        let join_handle = tokio::spawn(async move {
            loop {
                let job = {
                    let mut queues = lock(&queues);
                    let Some(queue) = queues.get_mut(&session_id) else {
                        return;
                    };
                    let Some(job) = queue.waiting.pop_front() else {
                        queues.remove(&session_id);
                        return;
                    };
                    job
                };
                job.await;
            }
        });
        Self { join_handle }
    }
}

impl Drop for DrainTask {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

fn lock(queues: &Mutex<Queues>) -> MutexGuard<'_, Queues> {
    queues.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SessionQueues {
    /// Queues `job` behind those already waiting for the session. A client
    /// session with too many of them is closed.
    pub(crate) async fn push(
        &self,
        sessions: &tokio::sync::Mutex<SessionRepository>,
        session_id: SessionId,
        job: impl Future<Output = ()> + Send + 'static,
    ) {
        if self.add(session_id, job) <= MAX_WAITING {
            return;
        }
        let sessions = sessions.lock().await;
        if sessions.is_client_session(session_id) {
            tracing::warn!(session_id, "too many messages waiting; closing session");
            sessions.close(
                session_id,
                moqt::TerminationErrorCode::TooManyRequests,
                "too many messages waiting",
            );
            self.drop_session(session_id);
        }
    }

    /// Returns how many jobs of the session are waiting, this one included.
    fn add(&self, session_id: SessionId, job: impl Future<Output = ()> + Send + 'static) -> usize {
        let mut queues = lock(&self.queues);
        // The task started here reads the map only once this lock is released.
        let queue = queues.entry(session_id).or_insert_with(|| SessionQueue {
            waiting: VecDeque::new(),
            _drain: DrainTask::run(self.queues.clone(), session_id),
        });
        queue.waiting.push_back(Box::pin(job));
        queue.waiting.len()
    }

    /// Drops the session's waiting jobs and stops the one running.
    pub(crate) fn drop_session(&self, session_id: SessionId) {
        lock(&self.queues).remove(&session_id);
    }

    /// Returns once every job pushed for the session so far has ended or been
    /// dropped.
    pub(crate) async fn flushed(&self, session_id: SessionId) {
        if lock(&self.queues).contains_key(&session_id) {
            self.run_in_turn(session_id, async {}).await;
        }
    }

    /// Runs `job` behind those already waiting for the session and returns once
    /// it has ended or been dropped.
    pub(crate) async fn run_in_turn(
        &self,
        session_id: SessionId,
        job: impl Future<Output = ()> + Send + 'static,
    ) {
        let (done, ended) = oneshot::channel();
        self.add(session_id, async move {
            job.await;
            let _ = done.send(());
        });
        let _ = ended.await;
    }

    #[cfg(test)]
    pub(crate) async fn flushed_all(&self) {
        let session_ids = lock(&self.queues).keys().copied().collect::<Vec<_>>();
        for session_id in session_ids {
            self.flushed(session_id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        test_support::mock_session::{
            add_recorded_relay_session, detached_session_repository, mock_new_session,
        },
    };

    const CLIENT: SessionId = 1;
    const RELAY: SessionId = 2;

    #[tokio::test]
    async fn a_client_session_with_too_many_jobs_waiting_is_closed_and_a_relay_is_not() {
        // Arrange
        let mut repository = detached_session_repository();
        let (session, client) = mock_new_session(CLIENT, VerifiedToken::full_access());
        repository.add(session);
        let sessions = tokio::sync::Mutex::new(repository);
        let relay = add_recorded_relay_session(&sessions, RELAY).await;
        let queues = SessionQueues::default();
        for session_id in [CLIENT, RELAY] {
            for _ in 0..MAX_WAITING {
                queues.push(&sessions, session_id, async {}).await;
            }
        }
        let closes_at_the_bound = client.closes();

        // Act
        for session_id in [CLIENT, RELAY] {
            queues.push(&sessions, session_id, async {}).await;
        }

        // Assert
        assert!(closes_at_the_bound.is_empty());
        assert_eq!(
            client.closes(),
            [(
                moqt::TerminationErrorCode::TooManyRequests,
                "too many messages waiting".to_string()
            )]
        );
        assert!(relay.closes().is_empty());
    }
}
