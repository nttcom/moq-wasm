use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::{oneshot, watch};

use crate::modules::{
    domain::{
        session_id::SessionId,
        track_key::{TrackKey, TrackNamespace},
    },
    session::session_repository::SessionRepository,
};

/// Jobs a client session may have waiting before it is closed for not keeping
/// up.
pub(crate) const MAX_WAITING: usize = 16 * 1024;

type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Names a job that reads what to send when its turn comes: one of each name
/// waits per session, as a second one would send the same.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum LatestJob {
    ForwardState(TrackKey),
    NewGroupRequest(TrackKey),
    Announcement(TrackNamespace),
    /// Keyed by the publisher that withdrew the namespace.
    Withdrawal(TrackNamespace, SessionId),
}

/// What is waiting to be sent to each session, so that no caller waits for a
/// peer: each session's jobs run one at a time, in the order pushed, on a task
/// that lives while there are any.
#[derive(Clone, Default)]
pub(crate) struct SessionQueues {
    queues: Arc<Mutex<Queues>>,
}

type Queues = HashMap<SessionId, SessionQueue>;

struct SessionQueue {
    waiting: VecDeque<(Option<LatestJob>, Job)>,
    /// The names of the jobs in `waiting`.
    latest_waiting: HashSet<LatestJob>,
    pushed: u64,
    ended: watch::Sender<u64>,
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
                    let Some((latest, job)) = queue.waiting.pop_front() else {
                        queues.remove(&session_id);
                        return;
                    };
                    // A change made while the job runs queues another one.
                    if let Some(latest) = latest {
                        queue.latest_waiting.remove(&latest);
                    }
                    job
                };
                job.await;
                if let Some(queue) = lock(&queues).get(&session_id) {
                    queue.ended.send_modify(|ended| *ended += 1);
                }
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
    /// Queues `job` behind those already waiting for the session, or drops it
    /// while one named `latest` waits. A client session with too many of them
    /// is closed.
    pub(crate) async fn push_latest(
        &self,
        sessions: &tokio::sync::Mutex<SessionRepository>,
        session_id: SessionId,
        latest: Option<LatestJob>,
        job: impl Future<Output = ()> + Send + 'static,
    ) {
        if self.add(session_id, latest, job) <= MAX_WAITING {
            return;
        }
        let sessions = sessions.lock().await;
        if sessions.is_client_session(session_id) {
            tracing::warn!(
                session_id = session_id.as_u64(),
                "too many messages waiting; closing session"
            );
            sessions.close(
                session_id,
                moqt::TerminationErrorCode::TooManyRequests,
                "too many messages waiting",
            );
            self.drop_session(session_id);
        }
    }

    /// Returns how many jobs of the session are waiting, this one included.
    fn add(
        &self,
        session_id: SessionId,
        latest: Option<LatestJob>,
        job: impl Future<Output = ()> + Send + 'static,
    ) -> usize {
        let mut queues = lock(&self.queues);
        // The task started here reads the map only once this lock is released.
        let queue = queues.entry(session_id).or_insert_with(|| SessionQueue {
            waiting: VecDeque::new(),
            latest_waiting: HashSet::new(),
            pushed: 0,
            ended: watch::channel(0).0,
            _drain: DrainTask::run(self.queues.clone(), session_id),
        });
        if latest
            .as_ref()
            .is_none_or(|latest| queue.latest_waiting.insert(latest.clone()))
        {
            queue.pushed += 1;
            queue.waiting.push_back((latest, Box::pin(job)));
        }
        queue.waiting.len()
    }

    /// Drops the session's waiting jobs and stops the one running.
    pub(crate) fn drop_session(&self, session_id: SessionId) {
        lock(&self.queues).remove(&session_id);
    }

    /// Returns once every job pushed for the session so far has ended or been
    /// dropped.
    pub(crate) async fn flushed(&self, session_id: SessionId) {
        // No job marks the place: callers may be many, and may give up.
        let Some((pushed, mut ended)) = lock(&self.queues)
            .get(&session_id)
            .map(|queue| (queue.pushed, queue.ended.subscribe()))
        else {
            return;
        };
        // An error means the queue is gone, its jobs ended or dropped.
        let _ = ended.wait_for(|ended| *ended >= pushed).await;
    }

    /// Runs `job` behind those already waiting for the session and returns once
    /// it has ended or been dropped. Jobs pushed after it are not dropped for
    /// ones waiting before it, which would run too early to see its effect.
    pub(crate) async fn run_in_turn(
        &self,
        session_id: SessionId,
        job: impl Future<Output = ()> + Send + 'static,
    ) {
        let (done, ended) = oneshot::channel();
        if let Some(queue) = lock(&self.queues).get_mut(&session_id) {
            queue.latest_waiting.clear();
        }
        self.add(session_id, None, async move {
            job.await;
            let _ = done.send(());
        });
        let _ = ended.await;
    }

    #[cfg(test)]
    pub(crate) fn waiting(&self, session_id: SessionId) -> usize {
        lock(&self.queues)
            .get(&session_id)
            .map_or(0, |queue| queue.waiting.len())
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
        test_support::{
            mock_session::{
                add_recorded_relay_session, detached_session_repository, mock_new_session,
            },
            within,
        },
    };

    const CLIENT: SessionId = SessionId::new(1);
    const RELAY: SessionId = SessionId::new(2);

    #[tokio::test]
    async fn waiting_for_the_queue_to_drain_adds_nothing_to_it() {
        // Arrange: a job that does not end, with one behind it
        let sessions = tokio::sync::Mutex::new(detached_session_repository());
        let queues = SessionQueues::default();
        let (release, released) = oneshot::channel::<()>();
        queues
            .push_latest(&sessions, CLIENT, None, async {
                let _ = released.await;
            })
            .await;
        queues.push_latest(&sessions, CLIENT, None, async {}).await;
        tokio::task::yield_now().await;

        // Act
        let flushes: Vec<_> = (0..100)
            .map(|_| {
                let queues = queues.clone();
                tokio::spawn(async move { queues.flushed(CLIENT).await })
            })
            .collect();
        tokio::task::yield_now().await;
        let waiting = queues.waiting(CLIENT);
        let returned_early = flushes.iter().any(|flush| flush.is_finished());
        release.send(()).unwrap();

        // Assert: every caller returns once both jobs ended
        for flush in flushes {
            within(flush).await.unwrap();
        }
        assert_eq!(waiting, 1);
        assert!(!returned_early);
    }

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
                queues
                    .push_latest(&sessions, session_id, None, async {})
                    .await;
            }
        }
        let closes_at_the_bound = client.closes();

        // Act
        for session_id in [CLIENT, RELAY] {
            queues
                .push_latest(&sessions, session_id, None, async {})
                .await;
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
