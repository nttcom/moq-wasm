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
    room_recording::{RoomStatus, lock, stopping},
    room_state::{RoomRecord, RoomState},
    store::RecordingStore,
};

const POLL_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) struct StateSyncTask {
    handle: JoinHandle<()>,
    finish_sender: Option<oneshot::Sender<()>>,
}

impl StateSyncTask {
    pub(crate) fn run(
        store: RecordingStore,
        record: RoomRecord,
        status: Arc<Mutex<RoomStatus>>,
        stop_sender: watch::Sender<bool>,
        dispatcher: Arc<BotDispatcherClient>,
    ) -> Result<Self> {
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let (finish_sender, mut finish_receiver) = oneshot::channel();
        let handle = tokio::spawn(async move {
            let mut poll = tokio::time::interval(POLL_INTERVAL);
            poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut written: Option<(RoomRecord, Instant)> = None;
            loop {
                tokio::select! {
                    _ = &mut finish_receiver => break,
                    _ = poll.tick() => {}
                    _ = terminate.recv() => request_stop(&status, &stop_sender, "SIGTERM"),
                    _ = interrupt.recv() => request_stop(&status, &stop_sender, "SIGINT"),
                }
                let state = bot_state(&lock(&status).state);
                match dispatcher.heartbeat(state, None).await {
                    Ok(true) => request_stop(&status, &stop_sender, "bot-dispatcher"),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            error = format!("{error:#}"),
                            "cannot report to bot-dispatcher"
                        )
                    }
                }
                let current = with_status(&record, &lock(&status));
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
        })
    }

    pub(crate) async fn finish(mut self) {
        if let Some(sender) = self.finish_sender.take() {
            let _ = sender.send(());
        }
        if let Err(error) = (&mut self.handle).await {
            tracing::error!(%error, "state sync task failed");
        }
    }
}

impl Drop for StateSyncTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub(crate) fn with_status(record: &RoomRecord, status: &RoomStatus) -> RoomRecord {
    RoomRecord {
        state: status.state.clone(),
        members: status.members.clone(),
        ..record.clone()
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

fn request_stop(status: &Mutex<RoomStatus>, stop_sender: &watch::Sender<bool>, by: &str) {
    if !*stop_sender.borrow() {
        tracing::info!(stop_reason = by, "stopping the room recording");
        stopping(status);
        let _ = stop_sender.send(true);
    }
}
