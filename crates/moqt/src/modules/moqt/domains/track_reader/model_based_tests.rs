use std::time::Duration;

use bytes::Bytes;
use futures::FutureExt;
use serde_json::Value;

use super::NEW_GROUP_WAIT;
use crate::{
    RequestErrorCode, Session, SessionEvent, Subscription, TrackEvent, TrackReader,
    fetch::{FetchDataSender, FetchHandler},
    modules::test_support::{
        NEW_GROUP_AFTER, in_memory_draft18_sessions, largest, location,
        model_traces::{Trace, action, int, nondet, traces, uint, var},
        next_event, start_subscribe_group_start,
        track_reader_steps::{TrackReaderStep, TrackReaderSteps},
    },
    object::{
        DataStreamResetCode, ExtensionHeaders, ForwardingPreference, MalformedTrackError, Object,
        ObjectStatus, StreamPriority, SubgroupObjectSender, SubgroupStart,
    },
    publish::PublishDoneCode,
};

/// The group of the SUBSCRIBE_OK's Largest Object: the model's "old" events
/// are of this group, its "fresh" ones of the next.
const SNAPSHOT_GROUP: u64 = 3;
const FRESH_GROUP: u64 = SNAPSHOT_GROUP + 1;
const PUBLISHER_PRIORITY: u8 = 128;
const SETTLED: Duration = Duration::from_millis(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Wait,
    Live,
    Fetch,
    Drain,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Old,
    OldEnd,
    OldReset,
    Fresh,
    FreshEnd,
    FreshReset,
    Eof,
    Malformed,
}

impl Event {
    fn of_model(value: i64) -> Self {
        match value {
            1 => Self::Old,
            2 => Self::OldEnd,
            3 => Self::OldReset,
            4 => Self::Fresh,
            5 => Self::FreshEnd,
            6 => Self::FreshReset,
            7 => Self::Eof,
            8 => Self::Malformed,
            other => panic!("unknown event {other}"),
        }
    }

    fn of_code(event: &TrackEvent) -> Self {
        let old = event.group_id() <= SNAPSHOT_GROUP;
        match (event, old) {
            (TrackEvent::Object(_), true) => Self::Old,
            (TrackEvent::EndOfGroup { .. }, true) => Self::OldEnd,
            (TrackEvent::Reset { .. }, true) => Self::OldReset,
            (TrackEvent::Object(_), false) => Self::Fresh,
            (TrackEvent::EndOfGroup { .. }, false) => Self::FreshEnd,
            (TrackEvent::Reset { .. }, false) => Self::FreshReset,
        }
    }

    fn group_id(self) -> u64 {
        match self {
            Self::Old | Self::OldEnd | Self::OldReset => SNAPSHOT_GROUP,
            _ => FRESH_GROUP,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observed {
    phase: Phase,
    held: Vec<Event>,
    output: Vec<Event>,
    /// The deadlines that fired: the joining FETCHes the peer got.
    timers: u64,
}

struct ModelState {
    action: String,
    event: Option<i64>,
    observed: Observed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchEnd {
    Complete,
    Fail,
}

struct Driver {
    client: Session,
    server: Session,
    served: Subscription,
    reader: TrackReader,
    open_subgroups: Vec<SubgroupObjectSender>,
    subgroups_opened: u64,
    next_object_id: u64,
    fetch: Option<FetchHandler>,
    fetch_stream: Option<FetchDataSender>,
    fetched: u64,
    fetches: u64,
    fetch_end: FetchEnd,
    output: Vec<Event>,
    closed: bool,
}

impl Driver {
    async fn new(fetch_end: FetchEnd) -> Self {
        let (client, server) = in_memory_draft18_sessions().await;
        client.context().track_reader_steps.hold();
        let (reader, served) = start_subscribe_group_start(
            &client,
            &server,
            largest(SNAPSHOT_GROUP, NEW_GROUP_AFTER),
            true,
        )
        .await;
        let SessionEvent::SubscribeUpdate(update) = next_event(&server).await else {
            panic!("expected the NEW_GROUP_REQUEST");
        };
        assert_eq!(update.new_group_request(), Some(FRESH_GROUP));
        let mut driver = Self {
            client,
            server,
            served,
            reader,
            open_subgroups: Vec::new(),
            subgroups_opened: 0,
            next_object_id: NEW_GROUP_AFTER + 1,
            fetch: None,
            fetch_stream: None,
            fetched: 0,
            fetches: 0,
            fetch_end,
            output: Vec::new(),
            closed: false,
        };
        driver.settle().await;
        driver
    }

    fn steps(&self) -> &TrackReaderSteps {
        &self.client.context().track_reader_steps
    }

    async fn act(&mut self, state: &ModelState) {
        match state.action.as_str() {
            "live" => self.live(Event::of_model(state.event.unwrap())).await,
            "timeout" => tokio::time::sleep(NEW_GROUP_WAIT).await,
            "fetch" => match state.event.unwrap() {
                0 => self.end_fetch().await,
                1 => self.send_fetched().await,
                other => panic!("a draft-18 FETCH carries no {:?}", Event::of_model(other)),
            },
            "replay" => self.steps().release_replay(),
            "finish" => match Event::of_model(state.event.unwrap()) {
                Event::Eof => self.end_track().await,
                Event::Malformed => self.send_malformed_datagram().await,
                other => panic!("finish with {other:?}"),
            },
            "ended" => {}
            other => panic!("unknown action {other}"),
        }
    }

    async fn open_subgroup(&mut self, group_id: u64) -> (u64, SubgroupObjectSender) {
        let subgroup_id = self.subgroups_opened;
        self.subgroups_opened += 1;
        let subgroup = self
            .server
            .publisher()
            .create_stream(&self.served)
            .next(StreamPriority::NEUTRAL)
            .await
            .unwrap()
            .start(SubgroupStart {
                group_id,
                subgroup_id,
                publisher_priority: PUBLISHER_PRIORITY,
                ends_group: false,
            })
            .await
            .unwrap();
        (subgroup_id, subgroup)
    }

    /// One subgroup stream per event, so that any order of the model's
    /// events is one the publisher can send.
    async fn live(&mut self, event: Event) {
        let group_id = event.group_id();
        let (subgroup_id, mut subgroup) = self.open_subgroup(group_id).await;
        let status = match event {
            Event::Old | Event::Fresh => ObjectStatus::Normal,
            Event::OldEnd | Event::FreshEnd => ObjectStatus::EndOfGroup,
            Event::OldReset | Event::FreshReset => {
                // Let the subscriber read the header before the reset discards it.
                self.settle().await;
                subgroup
                    .reset(DataStreamResetCode::Cancelled)
                    .await
                    .unwrap();
                return;
            }
            Event::Eof | Event::Malformed => panic!("{event:?} is no live event"),
        };
        let object = object(
            group_id,
            self.next_object_id,
            status,
            ForwardingPreference::Subgroup { subgroup_id },
        );
        self.next_object_id += 1;
        subgroup.send_object(&object).await.unwrap();
        self.open_subgroups.push(subgroup);
    }

    async fn answered_fetch(&mut self) -> &FetchDataSender {
        if self.fetch_stream.is_none() {
            let handler = self.fetch.as_ref().expect("the peer got the joining FETCH");
            handler
                .ok(false, location(SNAPSHOT_GROUP, NEW_GROUP_AFTER))
                .await
                .unwrap();
            let stream = self
                .server
                .publisher()
                .create_fetch_stream(handler.request_id)
                .await
                .unwrap();
            self.fetch_stream = Some(stream);
        }
        self.fetch_stream.as_ref().unwrap()
    }

    async fn send_fetched(&mut self) {
        let object = object(
            SNAPSHOT_GROUP,
            self.fetched,
            ObjectStatus::Normal,
            ForwardingPreference::Subgroup { subgroup_id: 0 },
        );
        self.fetched += 1;
        self.answered_fetch()
            .await
            .send_object(&object)
            .await
            .unwrap();
    }

    async fn end_fetch(&mut self) {
        match (self.fetch_end, self.fetch_stream.is_some()) {
            (FetchEnd::Complete, _) => self.answered_fetch().await.close().await.unwrap(),
            (FetchEnd::Fail, true) => self
                .answered_fetch()
                .await
                .reset(DataStreamResetCode::Cancelled)
                .await
                .unwrap(),
            (FetchEnd::Fail, false) => self
                .fetch
                .as_ref()
                .expect("the peer got the joining FETCH")
                .error(RequestErrorCode::InternalError, "refused".to_string())
                .await
                .unwrap(),
        }
    }

    /// The subscription's data ends once the streams PUBLISH_DONE counts
    /// arrived and are all finished. The extra empty stream keeps that Stream
    /// Count above 0: a count of 0 ends it only after
    /// `PUBLISH_DONE_GRACE_PERIOD`, long after `NEW_GROUP_WAIT`.
    async fn end_track(&mut self) {
        let (_, last) = self.open_subgroup(SNAPSHOT_GROUP).await;
        self.open_subgroups.push(last);
        for subgroup in &mut self.open_subgroups {
            subgroup.close().await.unwrap();
        }
        self.server
            .publisher()
            .publish_done(
                &self.served,
                PublishDoneCode::TrackEnded,
                self.subgroups_opened,
                String::new(),
            )
            .await
            .unwrap();
    }

    async fn send_malformed_datagram(&mut self) {
        let mut object = object(
            FRESH_GROUP + 1,
            0,
            ObjectStatus::Normal,
            ForwardingPreference::Datagram,
        );
        // Immutable Properties inside Immutable Properties (draft-18 §12.7).
        object
            .extension_headers
            .push_immutable_extension(Bytes::from_static(&[0x0B, 0x00]));
        self.server
            .publisher()
            .create_datagram(&self.served)
            .send_object(&object)
            .await
            .unwrap();
    }

    async fn settle(&mut self) {
        tokio::time::sleep(SETTLED).await;
        while let Some(event) = self.server.receive_event().now_or_never() {
            match event.unwrap() {
                SessionEvent::Fetch(handler) => {
                    self.fetch = Some(handler);
                    self.fetches += 1;
                }
                other => panic!("the peer got {other:?}"),
            }
        }
        while let Some(next) = self.reader.next_event().now_or_never() {
            match next {
                Ok(Some(event)) => self.output.push(Event::of_code(&event)),
                Ok(None) => {
                    self.closed = true;
                    break;
                }
                Err(error) => {
                    assert!(
                        error.downcast_ref::<MalformedTrackError>().is_some(),
                        "{error:#}"
                    );
                    self.output.push(Event::Malformed);
                }
            }
        }
    }

    fn observed(&self) -> Observed {
        let (step, held) = self.steps().observed().expect("the task started");
        let phase = match step {
            _ if self.closed => Phase::Done,
            TrackReaderStep::Select { waiting: true } => Phase::Wait,
            TrackReaderStep::Select { waiting: false } => Phase::Live,
            TrackReaderStep::Fetch => Phase::Fetch,
            TrackReaderStep::Replay => Phase::Drain,
        };
        Observed {
            phase,
            held: held.iter().map(Event::of_code).collect(),
            output: self.output.clone(),
            timers: self.fetches,
        }
    }

    fn check(&self, model: &ModelState) {
        assert_eq!(
            self.observed(),
            model.observed,
            "the code against the model"
        );
    }
}

fn object(
    group_id: u64,
    object_id: u64,
    status: ObjectStatus,
    forwarding: ForwardingPreference,
) -> Object {
    let payload = match status {
        ObjectStatus::Normal => Bytes::from_static(b"object"),
        _ => Bytes::new(),
    };
    Object {
        location: location(group_id, object_id),
        forwarding,
        publisher_priority: PUBLISHER_PRIORITY,
        status,
        extension_headers: ExtensionHeaders::default(),
        payload,
        ends_group: false,
    }
}

fn events(value: &Value) -> Vec<Event> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|event| Event::of_model(int(event)))
        .collect()
}

fn model_state(state: &Value) -> ModelState {
    let phase = match var(state, "phase").as_str().unwrap() {
        "wait" => Phase::Wait,
        "live" => Phase::Live,
        "fetch" => Phase::Fetch,
        "drain" => Phase::Drain,
        "done" => Phase::Done,
        other => panic!("unknown phase {other}"),
    };
    ModelState {
        action: action(state).to_string(),
        event: nondet(state, "e").map(int),
        observed: Observed {
            phase,
            held: events(var(state, "held")),
            output: events(var(state, "output")),
            timers: uint(var(state, "timers")),
        },
    }
}

async fn replay(trace: &Trace, fetch_end: FetchEnd) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new(fetch_end).await;
    driver.check(&states[0]);
    for (index, state) in states.iter().enumerate().skip(1) {
        eprintln!(
            "{} ({fetch_end:?}) step {index}: {} {:?} {:?}",
            trace.path.display(),
            state.action,
            state.event,
            state.observed
        );
        driver.act(state).await;
        driver.settle().await;
        driver.check(state);
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for (index, trace) in traces.iter().enumerate() {
        let fetch_end = if index % 2 == 0 {
            FetchEnd::Complete
        } else {
            FetchEnd::Fail
        };
        replay(trace, fetch_end).await;
    }
}
