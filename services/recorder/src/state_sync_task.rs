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
    recording_api::{OwnRecording, StateReport},
    room_recording::{lock, stopping},
    room_state::{RoomRecord, RoomState},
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
        recording: Arc<OwnRecording>,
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
            let mut written: Option<(StateReport, Instant)> = None;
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
                let current = StateReport::from(&*lock(&record_state));
                let due = written.as_ref().is_none_or(|(last, at)| {
                    *last != current || at.elapsed() >= HEARTBEAT_INTERVAL
                });
                if !due {
                    continue;
                }
                match recording.write_state(&current).await {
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

fn request_stop(record_state: &Mutex<RoomRecord>, stop_sender: &watch::Sender<bool>, by: &str) {
    if !*stop_sender.borrow() {
        tracing::info!(stop_reason = by, "stopping the room recording");
        stopping(record_state);
        let _ = stop_sender.send(true);
    }
}

#[cfg(test)]
mod tests {
    use http_server::{HttpServer, empty_response, read_json};
    use hyper::StatusCode;
    use serde_json::{Value, json};
    use tokio::{net::TcpListener, sync::mpsc};

    use super::*;
    use crate::{
        recording_api::RecordingApiClient,
        room_state::MemberStatus,
        test_support::{ErrorLogs, room_record, room_record_key, unreachable_dispatcher},
    };

    fn recording(url: &str) -> Arc<OwnRecording> {
        Arc::new(OwnRecording::new(
            RecordingApiClient::new(url),
            room_record_key(),
            "key".to_string(),
        ))
    }

    #[tokio::test]
    async fn the_reported_state_is_the_shared_record() {
        // Arrange: a recording API handing over the bodies it takes
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (body_sender, mut body_receiver) = mpsc::unbounded_channel::<Value>();
        let _server = HttpServer::run(listener, move |request, _| {
            let body_sender = body_sender.clone();
            async move {
                let body = read_json(request.into_body()).await.unwrap_or_default();
                let _ = body_sender.send(body);
                empty_response(StatusCode::NO_CONTENT)
            }
        });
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

        // Act
        let sync = StateSyncTask::run(
            recording(&url),
            Arc::clone(&record_state),
            watch::channel(false).0,
            unreachable_dispatcher(),
        )
        .unwrap();
        let written = body_receiver.recv().await.unwrap();
        sync.finish().await;

        // Assert
        assert_eq!(
            written,
            json!({ "state": "recording", "error": null, "members": [{
                "namespace": "anon/room/alice",
                "started_at_ms": 1,
                "finished": false,
                "error": null,
            }] })
        );
    }

    #[tokio::test]
    async fn a_failed_state_sync_task_logs_the_recording_it_belongs_to() {
        // Arrange: a task that ends without returning
        let sync = StateSyncTask::run(
            recording("http://127.0.0.1:1"),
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
        assert_eq!(
            errors.take(),
            [("state sync task failed".to_string(), Some("id".to_string()))]
        );
    }
}
