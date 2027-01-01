mod driver_track_task;
mod record_task;
mod robot_task;
#[cfg(test)]
mod test_support;

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, ensure};
use broadcast::Broadcast;
use moqt::{
    TrackNamespace, client,
    publish::{GroupBoundary, OutgoingObject},
};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use crate::{
    arbiter::{ArbiterConfig, HoldReason},
    record::State,
    tracks::{RETENTION, TrackKind, record_object},
};
use robot_task::{Request, RobotLoop, RobotTask};

const ROBOT: &str = "robot";

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Execute `values` at robot time `at_ms`, never before the moment the
    /// command was issued; `driver` is the namespace that sent them,
    /// relative to the room.
    Apply {
        at_ms: u64,
        values: Vec<f64>,
        driver: String,
    },
    /// Hold still (hold position, stop motors: the application's choice)
    /// until the next `Apply`.
    Hold(HoldReason),
}

/// The robot side of a robot room
/// (`docs/architecture/robotics/architecture.md`): it publishes `state`,
/// `control` and `episode` on the robot's broadcast, reads `action` from every
/// broadcast in the room that may drive, and turns them into `Command`s
/// through an `Arbiter` on the robot's wall clock. The application runs the
/// control loop and calls it.
pub struct Robot {
    broadcast: Broadcast,
    state_seq: AtomicU64,
    state_sender: mpsc::Sender<OutgoingObject>,
    request_sender: mpsc::UnboundedSender<Request>,
    command_receiver: mpsc::UnboundedReceiver<Command>,
    _task: RobotTask,
}

impl Robot {
    /// Offers `state`, `control` and `episode` on `broadcast`, the
    /// broadcast `<room>/robot` on `session` (`Broadcast::new`), and watches
    /// the namespaces and tracks under `room` (`Session::watch_tracks`).
    /// Fails when `broadcast` is not `<room>/robot`, when the tracks cannot
    /// be offered, and when the relay rejects the SUBSCRIBE_NAMESPACE, as it
    /// does when `session` already watches a prefix overlapping `room`.
    pub async fn run(
        session: Arc<client::Session>,
        broadcast: &Broadcast,
        room: Vec<String>,
        config: ArbiterConfig,
    ) -> Result<Self> {
        let expected: Vec<String> = room.iter().cloned().chain([ROBOT.to_string()]).collect();
        ensure!(
            broadcast.namespace() == expected,
            "the robot's broadcast is {}, not {}",
            broadcast.namespace().join("/"),
            expected.join("/")
        );
        let namespace_path = broadcast.namespace().join("/");
        for kind in [TrackKind::State, TrackKind::Control, TrackKind::Episode] {
            broadcast
                .offer_event_timeline(
                    kind.catalog_track(Some(namespace_path.clone())),
                    kind.priority(),
                    RETENTION,
                )
                .await
                .with_context(|| format!("offer {}", kind.name()))?;
        }
        let watch = session.watch_tracks(&room).await?;
        let (request_sender, request_receiver) = mpsc::unbounded_channel();
        let (command_sender, command_receiver) = mpsc::unbounded_channel();
        let robot_loop = RobotLoop::new(
            session,
            broadcast.clone(),
            room,
            config,
            watch,
            request_receiver,
            command_sender,
        );
        let state_sender = robot_loop.state_sender();
        Ok(Self {
            broadcast: broadcast.clone(),
            state_seq: AtomicU64::new(0),
            state_sender,
            request_sender,
            command_receiver,
            _task: RobotTask::run(robot_loop),
        })
    }

    /// Publishes a `state` record of `fields`, with the next `seq` and `T`
    /// now, as a group of its own. `fields` must not hold `seq`. Fails when
    /// the relay session has ended.
    ///
    /// It never waits on the relay, so the loop that calls it still reads
    /// `next_command`: while too many records wait for the relay, a new one is
    /// dropped, which leaves a gap in `seq`.
    pub async fn publish_state(&self, fields: Map<String, Value>) -> Result<()> {
        ensure!(!fields.contains_key("seq"), "state fields hold seq");
        ensure!(
            !self.request_sender.is_closed(),
            "the robot's relay session has ended"
        );
        let seq = self.state_seq.fetch_add(1, Ordering::Relaxed);
        let object = record_object(GroupBoundary::Next, State { seq, fields })?;
        if self.state_sender.try_send(object).is_err() {
            tracing::debug!(track_namespace = %TrackNamespace::from(self.broadcast.namespace()), "state record dropped: too many wait for the relay");
        }
        Ok(())
    }

    /// Opens an episode with `task` as its instruction and returns its id:
    /// a new `episode` group starts with the record, and with
    /// `policy_enabled` the policy drives whenever no operator does.
    ///
    /// `Ok` means the record is queued, not that the relay has it: a send that
    /// fails later is only logged. Fails, opening no episode, while one is
    /// open, once the relay session has ended, and when too many episode
    /// records wait for the relay.
    pub async fn start_episode(&self, task: String, policy_enabled: bool) -> Result<u64> {
        self.request(|reply_sender| Request::StartEpisode {
            task,
            policy_enabled,
            reply_sender,
        })
        .await
    }

    /// Ends the open episode with an `end` record, the last of its group, and
    /// waits until that record is written and the group ended.
    ///
    /// The wait is on the relay: a caller that also reads `next_command` reads
    /// none during it, though the robot's loop keeps queuing them. The episode
    /// ends before the write, so it has ended even when this fails or is
    /// dropped. `Ok` does not mean the record was sent: with no subscriber, or
    /// while the session reconnects, it is only cached for `FETCH`.
    /// `Session::close` waits until the relay acknowledges what was sent.
    ///
    /// Fails when no episode is open, once the relay session has ended, when
    /// too many episode records wait for the relay, and when the write fails.
    pub async fn end_episode(&self, success: bool) -> Result<()> {
        let written = self
            .request(|reply_sender| Request::EndEpisode {
                success,
                reply_sender,
            })
            .await?;
        written
            .await
            .context("the robot's relay session has ended")?
    }

    /// The next command, in order; `None` once the relay session has ended
    /// and its `Hold(Session)` was returned.
    pub async fn next_command(&mut self) -> Option<Command> {
        self.command_receiver.recv().await
    }

    async fn request<T>(
        &self,
        request: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        let (reply_sender, reply_receiver) = oneshot::channel();
        self.request_sender
            .send(request(reply_sender))
            .map_err(|_| anyhow::anyhow!("the robot's relay session has ended"))?;
        reply_receiver
            .await
            .context("the robot's relay session has ended")?
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::ready,
        pin::pin,
        time::{Duration, Instant},
    };

    use moqt::client::SubscriptionEvent;
    use serde_json::json;

    use super::*;
    use crate::record::{Control, ControlReason, Episode, decode_object};
    use test_support::{
        KeyedTestDriver, TestDriver, TestRobot, TestRoom, exhaust_stream_credit, next_record,
        test_keys, within,
    };

    const ROOM: &str = "anon/lab";
    const ALICE: &str = "anon/lab/operators/alice";
    const BOB: &str = "anon/lab/operators/bob";
    const POLICY: &str = "anon/lab/bots/policy";

    const NEVER_STALE: ArbiterConfig = ArbiterConfig {
        max_action_age_ms: 300,
        hold_timeout_ms: 60_000,
    };

    async fn drive_until_applied(robot: &mut TestRobot, driver: &mut TestDriver) -> Command {
        within(async {
            loop {
                driver.send_fresh_action(vec![0.5, -0.25]).await;
                if let Ok(Some(command)) =
                    tokio::time::timeout(Duration::from_millis(20), robot.robot.next_command())
                        .await
                {
                    return command;
                }
            }
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_operator_s_fresh_action_is_applied_and_published_as_control() {
        // Arrange
        let mut room = TestRoom::spawn("drive", ROOM).await;
        let mut robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let mut alice = TestDriver::join(&room, ALICE).await;

        // Act
        let command = drive_until_applied(&mut robot, &mut alice).await;
        let control = room.robot_track(TrackKind::Control).await;

        // Assert
        let Command::Apply { values, driver, .. } = command else {
            panic!("expected an applied action, got {command:?}");
        };
        assert_eq!(
            (values, driver.as_str()),
            (vec![0.5, -0.25], "operators/alice")
        );
        assert_eq!(
            next_record::<Control>(&control).await,
            Control {
                driver: Some("operators/alice".to_string()),
                reason: ControlReason::Action,
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_candidate_s_tracks_published_after_its_namespace_are_read() {
        // Arrange: the namespace comes before its tracks
        let mut room = TestRoom::spawn("late-tracks", ROOM).await;
        let mut robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let mut alice = TestDriver::announce(&room, ALICE).await;

        // Act
        alice.publish_tracks().await;
        let command = drive_until_applied(&mut robot, &mut alice).await;

        // Assert
        assert!(
            matches!(&command, Command::Apply { driver, .. } if driver == "operators/alice"),
            "got {command:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_operator_whose_namespace_is_withdrawn_leaves_and_the_robot_holds() {
        // Arrange
        let mut room = TestRoom::spawn("left", ROOM).await;
        let mut robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let mut alice = TestDriver::join(&room, ALICE).await;
        drive_until_applied(&mut robot, &mut alice).await;
        let control = room.robot_track(TrackKind::Control).await;
        next_record::<Control>(&control).await;

        // Act
        alice.leave().await;

        // Assert: the actions applied before the namespace went are passed over
        let hold = within(async {
            loop {
                match robot.next_command().await {
                    Command::Apply { .. } => continue,
                    command => return command,
                }
            }
        })
        .await;
        assert_eq!(hold, Command::Hold(HoldReason::Stale));
        assert_eq!(
            next_record::<Control>(&control).await,
            Control {
                driver: None,
                reason: ControlReason::Left,
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_driver_without_fresh_actions_stops_driving_after_the_hold_timeout() {
        // Arrange
        let config = ArbiterConfig {
            max_action_age_ms: 300,
            hold_timeout_ms: 300,
        };
        let mut room = TestRoom::spawn("stale", ROOM).await;
        let mut robot = TestRobot::run(&mut room, config).await;
        let mut alice = TestDriver::join(&room, ALICE).await;
        let control = room.robot_track(TrackKind::Control).await;
        drive_until_applied(&mut robot, &mut alice).await;
        next_record::<Control>(&control).await;

        // Act: the actions sent while waiting may still apply
        let mut last_applied = Instant::now();
        let command = within(async {
            loop {
                match robot.next_command().await {
                    Command::Apply { .. } => last_applied = Instant::now(),
                    command => return command,
                }
            }
        })
        .await;

        // Assert
        assert_eq!(command, Command::Hold(HoldReason::Stale));
        assert!(
            last_applied.elapsed() >= Duration::from_millis(250),
            "held {:?} after the last action",
            last_applied.elapsed()
        );
        assert_eq!(
            next_record::<Control>(&control).await,
            Control {
                driver: None,
                reason: ControlReason::Stale,
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn published_states_arrive_with_seq_increasing_by_group() {
        // Arrange
        let mut room = TestRoom::spawn("state", ROOM).await;
        let robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let states = room.robot_track(TrackKind::State).await;

        // Act
        for gripper in [0.1, 0.2, 0.3] {
            let fields = json!({"gripper": gripper}).as_object().unwrap().clone();
            robot.robot.publish_state(fields).await.unwrap();
        }

        // Assert: each record is a group on its own stream, so they may arrive in any order
        let mut received = Vec::new();
        for _ in 0..3 {
            let object = within(states.next()).await.unwrap().unwrap();
            let state = decode_object::<State>(&object.payload)
                .unwrap()
                .remove(0)
                .data;
            received.push((object.group_id, state));
        }
        received.sort_by_key(|(group_id, _)| *group_id);
        let seqs: Vec<u64> = received.iter().map(|(_, state)| state.seq).collect();
        assert!(seqs.is_sorted_by(|a, b| a < b), "seqs by group {seqs:?}");
        let grippers: Vec<&Value> = received
            .iter()
            .map(|(_, state)| &state.fields["gripper"])
            .collect();
        assert_eq!(grippers, [&json!(0.1), &json!(0.2), &json!(0.3)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_episode_is_one_group_from_its_start_to_its_end() {
        // Arrange
        let mut room = TestRoom::spawn("episode", ROOM).await;
        let robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let episodes = room.robot_track(TrackKind::Episode).await;

        // Act
        let id = robot
            .robot
            .start_episode("put the cup on the tray".to_string(), false)
            .await
            .unwrap();
        let second_start = robot.robot.start_episode("again".to_string(), false).await;
        robot.robot.end_episode(true).await.unwrap();

        // Assert
        assert!(second_start.is_err(), "an episode was open");
        let start = within(episodes.next()).await.unwrap().unwrap();
        let end = within(episodes.next()).await.unwrap().unwrap();
        assert_eq!(
            (start.group_id, start.object_id + 1),
            (end.group_id, end.object_id)
        );
        assert_eq!(
            decode_object::<Episode>(&start.payload).unwrap()[0].data,
            Episode::Start {
                id,
                task: "put the cup on the tray".to_string()
            }
        );
        assert_eq!(
            decode_object::<Episode>(&end.payload).unwrap()[0].data,
            Episode::End { id, success: true }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_group_of_an_episode_ends_with_its_end_record() {
        // Arrange
        let mut room = TestRoom::spawn("episode-group-end", ROOM).await;
        let robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let episodes = room.robot_track(TrackKind::Episode).await;
        robot
            .robot
            .start_episode("put the cup on the tray".to_string(), false)
            .await
            .unwrap();

        // Act
        robot.robot.end_episode(true).await.unwrap();

        // Assert
        let mut events = Vec::new();
        for _ in 0..3 {
            events.push(within(episodes.next_event()).await.unwrap().unwrap());
        }
        let [
            SubscriptionEvent::Object(start),
            SubscriptionEvent::Object(end),
            SubscriptionEvent::EndOfGroup { group_id, .. },
        ] = &events[..]
        else {
            panic!("start, end and End of Group, got {events:?}");
        };
        assert_eq!((start.group_id, end.group_id), (*group_id, *group_id));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_keyed_driver_drives_a_keyed_robot() {
        // Arrange
        let mut room = TestRoom::spawn("keyed-drive", ROOM).await;
        let keys = test_keys();
        let mut robot = TestRobot::run_with_keys(&mut room, NEVER_STALE, keys.clone()).await;
        let bob = KeyedTestDriver::join(&room, BOB, keys).await;

        // Act
        let command = within(async {
            loop {
                bob.send_fresh_action(vec![0.5, -0.25]).await;
                if let Ok(Some(command)) =
                    tokio::time::timeout(Duration::from_millis(20), robot.robot.next_command())
                        .await
                {
                    return command;
                }
            }
        })
        .await;

        // Assert
        assert!(
            matches!(&command, Command::Apply { driver, .. } if driver == "operators/bob"),
            "got {command:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_keyed_robot_ignores_a_plaintext_driver() {
        // Arrange
        let mut room = TestRoom::spawn("keyed-plaintext", ROOM).await;
        let keys = test_keys();
        let mut robot = TestRobot::run_with_keys(&mut room, NEVER_STALE, keys.clone()).await;
        let mut alice = TestDriver::join(&room, ALICE).await;
        let bob = KeyedTestDriver::join(&room, BOB, keys).await;

        // Act: alice sends a plaintext action first, then bob keyed actions
        alice.send_fresh_action(vec![1.0]).await;
        let command = within(async {
            loop {
                bob.send_fresh_action(vec![0.5]).await;
                if let Ok(Some(command)) =
                    tokio::time::timeout(Duration::from_millis(20), robot.robot.next_command())
                        .await
                {
                    return command;
                }
            }
        })
        .await;

        // Assert: the first applied action is bob's, not alice's plaintext one
        assert!(
            matches!(&command, Command::Apply { driver, .. } if driver == "operators/bob"),
            "got {command:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_session_holds_and_ends_the_commands() {
        // Arrange
        let mut room = TestRoom::spawn("session", ROOM).await;
        let mut robot = TestRobot::run(&mut room, NEVER_STALE).await;

        // Act
        robot.session.close().await;

        // Assert
        assert_eq!(
            robot.next_command().await,
            Command::Hold(HoldReason::Session)
        );
        assert_eq!(within(robot.robot.next_command()).await, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_robot_holds_while_the_relay_grants_no_stream_for_its_records() {
        // Arrange: the policy drives, then the relay's stream credit runs out
        let config = ArbiterConfig {
            max_action_age_ms: 300,
            hold_timeout_ms: 2_000,
        };
        let mut room = TestRoom::spawn("no-credit", ROOM).await;
        let mut robot = TestRobot::run(&mut room, config).await;
        let mut policy = TestDriver::join(&room, POLICY).await;
        let mut alice = TestDriver::join(&room, ALICE).await;
        let _control = room.robot_track(TrackKind::Control).await;
        let _state = room.robot_track(TrackKind::State).await;
        robot
            .robot
            .start_episode("put the cup on the tray".to_string(), true)
            .await
            .unwrap();
        drive_until_applied(&mut robot, &mut policy).await;
        exhaust_stream_credit(&robot.robot).await;

        // Act: the operator takes over and sends nothing more
        alice.send_fresh_action(vec![1.0]).await;

        // Assert
        loop {
            let command = robot.next_command().await;
            if matches!(&command, Command::Apply { driver, .. } if driver == "operators/alice") {
                break;
            }
        }
        assert_eq!(robot.next_command().await, Command::Hold(HoldReason::Stale));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publishing_state_never_waits_for_the_relay() {
        // Arrange
        let mut room = TestRoom::spawn("state-queue", ROOM).await;
        let robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let _state = room.robot_track(TrackKind::State).await;
        exhaust_stream_credit(&robot.robot).await;

        // Act / Assert
        within(async {
            for _ in 0..1_000 {
                robot.robot.publish_state(Map::new()).await.unwrap();
            }
        })
        .await;
    }

    /// The output of `future` if it is ready now.
    async fn polled_once<T>(future: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            output = future => Some(output),
            () = ready(()) => None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ending_an_episode_waits_until_its_record_is_written() {
        // Arrange: the relay grants no stream for the records
        let mut room = TestRoom::spawn("episode-end", ROOM).await;
        let robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let _episodes = room.robot_track(TrackKind::Episode).await;
        let _state = room.robot_track(TrackKind::State).await;
        exhaust_stream_credit(&robot.robot).await;
        robot
            .robot
            .start_episode("pick".to_string(), false)
            .await
            .unwrap();

        // Act: the robot's loop takes the calls in order, so it has taken the end once the next start is answered
        let mut end = pin!(robot.robot.end_episode(true));
        let sent = polled_once(&mut end).await;
        assert!(sent.is_none(), "returned before the write: {sent:?}");
        within(robot.robot.start_episode("place".to_string(), false))
            .await
            .unwrap();
        let early = polled_once(&mut end).await;
        robot.session.close().await;

        // Assert
        assert!(early.is_none(), "returned before the write: {early:?}");
        let error = format!("{:#}", within(end).await.unwrap_err());
        assert!(error.contains("record not sent"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn episode_calls_report_the_record_dropped_when_too_many_wait_for_the_relay() {
        // Arrange
        let mut room = TestRoom::spawn("episode-queue", ROOM).await;
        let robot = TestRobot::run(&mut room, NEVER_STALE).await;
        let _episodes = room.robot_track(TrackKind::Episode).await;
        let _state = room.robot_track(TrackKind::State).await;
        exhaust_stream_credit(&robot.robot).await;

        // Act: an `end` that is queued waits for its write, so it is left waiting
        let (mut start_error, mut end_error, mut last_end) = (None, None, None);
        within(async {
            while start_error.is_none() || end_error.is_none() {
                match robot.robot.start_episode("pick".to_string(), false).await {
                    Ok(_) => last_end = Some(Box::pin(robot.robot.end_episode(true))),
                    Err(error) => start_error = Some(error),
                }
                if let Some(end) = &mut last_end
                    && let Some(answer) = polled_once(end).await
                {
                    end_error = answer.err();
                    last_end = None;
                }
            }
        })
        .await;
        let ended_again = within(robot.robot.end_episode(true)).await;

        // Assert: no episode stays open behind a dropped end record
        for error in [start_error, end_error] {
            let error = format!("{:#}", error.unwrap());
            assert!(error.contains("wait for the relay"), "{error}");
        }
        assert_eq!(ended_again.unwrap_err().to_string(), "no episode is open");
    }
}
