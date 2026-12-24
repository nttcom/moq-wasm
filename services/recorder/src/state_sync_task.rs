use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{oneshot, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};

use crate::{
    bot_dispatcher_client::{BotDispatcherClient, BotState},
    room_recording::{lock, stopping},
    room_state::{RoomRecord, RoomState},
    store::RecordingStore,
};

const POLL_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) struct StateSyncTask {
    handle: JoinHandle<()>,
    finish_sender: Option<oneshot::Sender<()>>,
    recording_id: String,
}

impl StateSyncTask {
    pub(crate) fn run(
        store: RecordingStore,
        record_state: Arc<Mutex<RoomRecord>>,
        stop_sender: watch::Sender<bool>,
        dispatcher: Arc<BotDispatcherClient>,
    ) -> Result<Self> {
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let (finish_sender, mut finish_receiver) = oneshot::channel();
        let recording_id = lock(&record_state).id.clone();
        let handle = tokio::spawn(async move {
            let mut poll = tokio::time::interval(POLL_INTERVAL);
            poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut written: Option<(RoomRecord, Instant)> = None;
            loop {
                tokio::select! {
                    _ = &mut finish_receiver => break,
                    _ = poll.tick() => {}
                    _ = terminate.recv() => request_stop(&record_state, &stop_sender, "SIGTERM"),
                    _ = interrupt.recv() => request_stop(&record_state, &stop_sender, "SIGINT"),
                }
                let state = bot_state(&lock(&record_state).state);
                match dispatcher.heartbeat(state, None).await {
                    Ok(true) => request_stop(&record_state, &stop_sender, "bot-dispatcher"),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            error = format!("{error:#}"),
                            "cannot report to bot-dispatcher"
                        )
                    }
                }
                let current = lock(&record_state).clone();
                let due = written.as_ref().is_none_or(|(last, at)| {
                    !same_progress(last, &current) || at.elapsed() >= HEARTBEAT_INTERVAL
                });
                if !due {
                    continue;
                }
                let current = RoomRecord {
                    updated_at_ms: now_ms(),
                    ..current
                };
                match store.write_state(&current).await {
                    Ok(()) => written = Some((current, Instant::now())),
                    Err(error) => tracing::warn!(
                        error = format!("{error:#}"),
                        "cannot write the recording state"
                    ),
                }
            }
        });
        Ok(Self {
            handle,
            finish_sender: Some(finish_sender),
            recording_id,
        })
    }

    pub(crate) async fn finish(mut self) {
        if let Some(sender) = self.finish_sender.take() {
            let _ = sender.send(());
        }
        if let Err(error) = (&mut self.handle).await {
            tracing::error!(recording_id = %self.recording_id, %error, "state sync task failed");
        }
    }
}

impl Drop for StateSyncTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub(crate) fn now_ms() -> u64 {
    moqt::executor::system_time().as_millis() as u64
}

pub(crate) fn bot_state(state: &RoomState) -> BotState {
    match state {
        RoomState::Starting | RoomState::Recording => BotState::Running,
        RoomState::Stopping => BotState::Stopping,
        RoomState::Finished => BotState::Finished,
        RoomState::Failed(_) => BotState::Failed,
    }
}

fn same_progress(a: &RoomRecord, b: &RoomRecord) -> bool {
    a.state == b.state && a.members == b.members
}

fn request_stop(record_state: &Mutex<RoomRecord>, stop_sender: &watch::Sender<bool>, by: &str) {
    if !*stop_sender.borrow() {
        tracing::info!(stop_reason = by, "stopping the room recording");
        stopping(record_state);
        let _ = stop_sender.send(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        room_state::MemberStatus,
        test_support::{
            ErrorLogs, room_record, room_record_key, scratch_dir, unreachable_dispatcher,
        },
    };

    #[tokio::test]
    async fn the_written_state_is_the_shared_record_with_the_time_of_the_write() {
        // Arrange
        let dir = scratch_dir();
        let store = RecordingStore::open(&url::Url::from_directory_path(&dir).unwrap()).unwrap();
        let record_state = Arc::new(Mutex::new(room_record(RoomState::Starting)));
        {
            let mut record_state = lock(&record_state);
            record_state.state = RoomState::Recording;
            record_state.members.push(MemberStatus {
                namespace: "anon/room/alice".to_string(),
                started_at_ms: 1,
                finished: false,
                error: None,
            });
        }
        let before = now_ms();

        // Act
        let sync = StateSyncTask::run(
            store.clone(),
            Arc::clone(&record_state),
            watch::channel(false).0,
            unreachable_dispatcher(),
        )
        .unwrap();
        let written = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(Some(written)) = store.read_state(&room_record_key()).await {
                    break written;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        sync.finish().await;

        // Assert
        std::fs::remove_dir_all(dir).unwrap();
        assert!((before..=now_ms()).contains(&written.updated_at_ms));
        let expected = RoomRecord {
            updated_at_ms: written.updated_at_ms,
            ..lock(&record_state).clone()
        };
        assert_eq!(written, expected);
    }

    #[tokio::test]
    async fn a_failed_state_sync_task_logs_the_recording_it_belongs_to() {
        // Arrange: a task that ends without returning
        let dir = scratch_dir();
        let store = RecordingStore::open(&url::Url::from_directory_path(&dir).unwrap()).unwrap();
        let sync = StateSyncTask::run(
            store,
            Arc::new(Mutex::new(room_record(RoomState::Starting))),
            watch::channel(false).0,
            unreachable_dispatcher(),
        )
        .unwrap();
        sync.handle.abort();
        let (errors, _guard) = ErrorLogs::capture();

        // Act
        sync.finish().await;

        // Assert
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(
            errors.take(),
            [("state sync task failed".to_string(), Some("id".to_string()))]
        );
    }
}
