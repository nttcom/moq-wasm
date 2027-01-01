use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use broadcast::Broadcast;
use moqt::{
    TrackName, TrackNamespace,
    client::{self, GroupStartOptions, PublishRequest, TrackWatch, WatchEvent},
    namespace::NamespaceEvent,
    publish::{GroupBoundary, OutgoingObject},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::MissedTickBehavior,
};

use super::{
    Command,
    driver_track_task::{DriverRecord, DriverTrack, DriverTrackTask},
    record_task::RecordTask,
};
use crate::{
    arbiter::{Arbiter, ArbiterConfig, Output, is_candidate},
    record::{ControlReason, Episode},
    tracks::{TrackKind, now_ms, record_object},
};

const MAX_TICK_PERIOD_MS: u64 = 50;

pub(super) enum Request {
    StartEpisode {
        task: String,
        policy_enabled: bool,
        reply_sender: oneshot::Sender<Result<u64>>,
    },
    EndEpisode {
        success: bool,
        /// Answered with the receiver of the `end` record's write, so that the
        /// loop does not wait for it.
        reply_sender: oneshot::Sender<Result<oneshot::Receiver<Result<()>>>>,
    },
}

pub(super) struct RobotTask {
    handle: JoinHandle<()>,
}

impl RobotTask {
    pub(super) fn run(robot: RobotLoop) -> Self {
        Self {
            handle: tokio::spawn(robot.run()),
        }
    }
}

impl Drop for RobotTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub(super) struct RobotLoop {
    session: Arc<client::Session>,
    broadcast: Broadcast,
    record_task: RecordTask,
    room: Vec<String>,
    config: ArbiterConfig,
    watch: TrackWatch,
    request_receiver: mpsc::UnboundedReceiver<Request>,
    command_sender: mpsc::UnboundedSender<Command>,
    arbiter: Arbiter,
    candidates: HashSet<String>,
    driver_tracks: HashMap<String, DriverTrackTask>,
    record_sender: mpsc::UnboundedSender<DriverRecord>,
    record_receiver: mpsc::UnboundedReceiver<DriverRecord>,
    episode: Option<u64>,
    next_episode_id: u64,
}

impl RobotLoop {
    pub(super) fn new(
        session: Arc<client::Session>,
        broadcast: Broadcast,
        room: Vec<String>,
        config: ArbiterConfig,
        watch: TrackWatch,
        request_receiver: mpsc::UnboundedReceiver<Request>,
        command_sender: mpsc::UnboundedSender<Command>,
    ) -> Self {
        let (record_sender, record_receiver) = mpsc::unbounded_channel();
        Self {
            session,
            record_task: RecordTask::run(broadcast.clone()),
            broadcast,
            room,
            config,
            watch,
            request_receiver,
            command_sender,
            arbiter: Arbiter::new(config),
            candidates: HashSet::new(),
            driver_tracks: HashMap::new(),
            record_sender,
            record_receiver,
            episode: None,
            next_episode_id: 1,
        }
    }

    pub(super) fn state_sender(&self) -> mpsc::Sender<OutgoingObject> {
        self.record_task.state_sender()
    }

    /// No handler awaits, so nothing the relay does can delay the next tick.
    async fn run(mut self) {
        let mut ticks = tokio::time::interval(tick_period(self.config));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let session = self.session.clone();
        let closed = session.closed();
        tokio::pin!(closed);
        loop {
            tokio::select! {
                _ = &mut closed => break,
                event = self.watch.next() => match event {
                    Some(WatchEvent::Namespace(event)) => self.namespace(event),
                    Some(WatchEvent::Track(request)) => self.track(request),
                    None => break,
                },
                Some(record) = self.record_receiver.recv() => self.record(record),
                Some(request) = self.request_receiver.recv() => self.request(request),
                _ = ticks.tick() => {
                    let outputs = self.arbiter.tick(now_ms());
                    self.act(outputs);
                }
            }
        }
        self.driver_tracks.clear();
        self.candidates.clear();
        let outputs = self.arbiter.session_lost();
        self.act(outputs);
        self.episode = None;
    }

    fn namespace(&mut self, event: NamespaceEvent) {
        let Some(sender) = relative_to(&self.room, &event.namespace) else {
            return;
        };
        if !is_candidate(&sender) {
            return;
        }
        if event.active {
            if self.candidates.insert(sender) {
                tracing::debug!(track_namespace = %event.namespace, "driver candidate joined");
            }
        } else if self.candidates.remove(&sender) {
            tracing::debug!(track_namespace = %event.namespace, "driver candidate left");
            self.driver_tracks.remove(&sender);
            let outputs = self.arbiter.left(now_ms(), &sender);
            self.act(outputs);
        }
    }

    fn track(&mut self, request: PublishRequest) {
        let namespace = request.namespace().clone();
        let sender = relative_to(&self.room, &namespace).filter(|sender| is_candidate(sender));
        let Some(sender) = sender.filter(|_| request.track() == TrackKind::Action.name()) else {
            reject(request);
            return;
        };
        let decryption = match self
            .broadcast
            .track_decryption(namespace.clone(), TrackName::from(TrackKind::Action.name()))
        {
            Ok(decryption) => decryption,
            Err(error) => {
                tracing::warn!(%error, track_namespace = %namespace, track_name = TrackKind::Action.name(), "driver track not decrypted");
                reject(request);
                return;
            }
        };
        let options = GroupStartOptions {
            priority: TrackKind::Action.priority(),
            delivery_timeout: Some(Duration::from_millis(self.config.max_action_age_ms)),
            ..GroupStartOptions::default()
        };
        let task = DriverTrackTask::run(DriverTrack {
            request,
            options,
            namespace,
            sender: sender.clone(),
            decryption,
            record_sender: self.record_sender.clone(),
        });
        self.driver_tracks.insert(sender, task);
    }

    fn record(&mut self, record: DriverRecord) {
        let outputs = self
            .arbiter
            .action(now_ms(), &record.sender, &record.action);
        if outputs.is_empty() {
            tracing::debug!(
                track_namespace = %TrackNamespace::from_fields(
                    self.room.iter().map(String::as_str).chain(record.sender.split('/'))
                ),
                "action dropped"
            );
        }
        self.act(outputs);
    }

    fn request(&mut self, request: Request) {
        match request {
            Request::StartEpisode {
                task,
                policy_enabled,
                reply_sender,
            } => {
                let started = self.start_episode(task, policy_enabled);
                let _ = reply_sender.send(started);
            }
            Request::EndEpisode {
                success,
                reply_sender,
            } => {
                let ended = self.end_episode(success);
                let _ = reply_sender.send(ended);
            }
        }
    }

    fn start_episode(&mut self, task: String, policy_enabled: bool) -> Result<u64> {
        if let Some(open) = self.episode {
            bail!("episode {open} is open");
        }
        let id = self.next_episode_id;
        self.record_task.episode(
            id,
            record_object(GroupBoundary::Next, Episode::Start { id, task })?,
            false,
        )?;
        self.next_episode_id += 1;
        self.episode = Some(id);
        tracing::info!(track_namespace = %self.track_namespace(), episode_id = id, "episode started");
        let outputs = self.arbiter.start_episode(now_ms(), policy_enabled);
        self.act(outputs);
        Ok(id)
    }

    fn end_episode(&mut self, success: bool) -> Result<oneshot::Receiver<Result<()>>> {
        let Some(id) = self.episode else {
            bail!("no episode is open");
        };
        let end = record_object(GroupBoundary::Within, Episode::End { id, success })?;
        // The episode ends even if its record is dropped: the policy must stop.
        let queued = self.record_task.episode(id, end, true);
        tracing::info!(track_namespace = %self.track_namespace(), episode_id = id, "episode ended");
        let outputs = self.arbiter.end_episode(now_ms());
        self.episode = None;
        self.act(outputs);
        queued.with_context(|| format!("episode {id} ended without its end record"))
    }

    fn act(&mut self, outputs: Vec<Output>) {
        let has_hold = outputs
            .iter()
            .any(|output| matches!(output, Output::Hold(_)));
        for output in outputs {
            match output {
                Output::Apply(applied) => {
                    tracing::debug!(
                        track_namespace = %self.track_namespace(),
                        driver = %applied.driver,
                        loop_latency_ms = applied.loop_latency_ms,
                        "action applied"
                    );
                    let _ = self.command_sender.send(Command::Apply {
                        at_ms: applied.at_ms,
                        values: applied.values,
                        driver: applied.driver,
                    });
                }
                Output::Hold(reason) => {
                    tracing::info!(
                        track_namespace = %self.track_namespace(),
                        driver = self.arbiter.driver(),
                        hold_reason = reason.name(),
                        episode_id = self.episode,
                        "robot holds"
                    );
                    let _ = self.command_sender.send(Command::Hold(reason));
                }
                Output::Control(control) => {
                    if control_is_logged(control.reason, has_hold) {
                        if control.reason == ControlReason::Stale {
                            tracing::info!(
                                track_namespace = %self.track_namespace(),
                                driver = control.driver.as_deref(),
                                control_reason = control.reason.name(),
                                episode_id = self.episode,
                                "driver went stale"
                            );
                        } else {
                            tracing::info!(
                                track_namespace = %self.track_namespace(),
                                driver = control.driver.as_deref(),
                                control_reason = control.reason.name(),
                                episode_id = self.episode,
                                "driver changed"
                            );
                        }
                    }
                    match record_object(GroupBoundary::Next, control) {
                        Ok(object) => self.record_task.control(object),
                        Err(error) => {
                            tracing::warn!(%error, track_namespace = %self.track_namespace(), "control record not sent");
                        }
                    }
                }
            }
        }
    }

    fn track_namespace(&self) -> TrackNamespace {
        TrackNamespace::from(self.broadcast.namespace())
    }
}

/// Answered on its own task: the answer waits on the relay.
fn reject(request: PublishRequest) {
    tokio::spawn(async move {
        let namespace = request.namespace().clone();
        if let Err(error) = request.reject().await {
            tracing::debug!(%error, track_namespace = %namespace, "PUBLISH not rejected");
        }
    });
}

fn relative_to(room: &[String], namespace: &TrackNamespace) -> Option<String> {
    let fields = namespace.utf8_fields()?;
    let in_room =
        fields.len() > room.len() && fields.iter().zip(room).all(|(field, room)| field == room);
    in_room.then(|| fields[room.len()..].join("/"))
}

fn tick_period(config: ArbiterConfig) -> Duration {
    Duration::from_millis((config.hold_timeout_ms / 10).clamp(1, MAX_TICK_PERIOD_MS))
}

fn control_is_logged(reason: ControlReason, has_hold: bool) -> bool {
    reason != ControlReason::Stale || !has_hold
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::robot::test_support::elements;

    #[test]
    fn relative_to_strips_the_room_and_skips_other_namespaces() {
        // Arrange
        let room = elements("anon/lab");

        // Act
        let namespace = |path| TrackNamespace::from(elements(path));
        let operator = relative_to(&room, &namespace("anon/lab/operators/alice"));
        let room_itself = relative_to(&room, &namespace("anon/lab"));
        let other_room = relative_to(&room, &namespace("anon/kitchen/operators/alice"));
        let not_utf8 = relative_to(
            &room,
            &TrackNamespace::from_fields([&b"anon"[..], b"lab", b"operators", b"\xff"]),
        );

        // Assert
        assert_eq!(operator.as_deref(), Some("operators/alice"));
        assert_eq!(room_itself, None);
        assert_eq!(other_room, None);
        assert_eq!(not_utf8, None);
    }

    #[test]
    fn a_stale_control_is_logged_exactly_when_its_batch_has_no_hold() {
        // Act / Assert
        assert!(control_is_logged(ControlReason::Stale, false));
        assert!(!control_is_logged(ControlReason::Stale, true));
        for reason in [
            ControlReason::Action,
            ControlReason::Left,
            ControlReason::Episode,
        ] {
            assert!(control_is_logged(reason, false));
            assert!(control_is_logged(reason, true));
        }
    }

    #[test]
    fn tick_period_is_a_tenth_of_the_hold_timeout_within_its_bounds() {
        // Arrange
        let config = |hold_timeout_ms| ArbiterConfig {
            max_action_age_ms: 300,
            hold_timeout_ms,
        };

        // Act
        let periods = [0, 200, 500, 10_000].map(|hold| tick_period(config(hold)));

        // Assert
        assert_eq!(
            periods,
            [1, 20, 50, 50].map(Duration::from_millis),
            "the default 500 ms hold timeout is checked every 50 ms"
        );
    }
}
