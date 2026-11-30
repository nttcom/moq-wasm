//! Replays the traces of `object_sinks_current`
//! (docs/architecture/moqt/models/object_sinks.qnt) on `ObjectSinks` and
//! checks after every step that the code is in the state the model is in.
//! `docs/architecture/moqt/models/mbt.sh` generates the traces and runs this.
//!
//! The model counts time in units of half `UNKNOWN_TRACK_ALIAS_PERIOD` and
//! buffered objects up to 2 (`PER_ALIAS`), which stands for
//! `MAX_PENDING_OBJECTS_PER_TRACK_ALIAS`: an `arrive` that takes a buffer
//! from one object to two sends the code the other
//! `MAX_PENDING_OBJECTS_PER_TRACK_ALIAS - 1` at once. The model reaches
//! `TOTAL` (3) when one alias holds a full buffer and the other one object,
//! so the driver first buffers `FILLER_OBJECTS` on aliases from 100 up,
//! removed from `expiries`, for the code to reach `MAX_PENDING_OBJECTS` in
//! the same state.

use std::{collections::HashMap, time::Duration};

use serde_json::Value;
use tokio::sync::watch;

use super::*;
use crate::modules::{
    moqt::{
        data_plane::stream::open_subgroups::OpenSubgroups,
        runtime::dispatch::incoming_object::{
            IncomingDatagram, IncomingObjectReceiver, incoming_object_channel,
        },
        version::Version,
    },
    test_support::{
        datagram_object,
        model_traces::{Trace, action, boolean, int, map, nondet, tag, traces, var},
    },
};

const MODEL_PERIOD: u64 = 2;
const TIME_UNIT: Duration = UNKNOWN_TRACK_ALIAS_PERIOD
    .checked_div(MODEL_PERIOD as u32)
    .unwrap();
const MODEL_PER_ALIAS: usize = 2;
const FILLER_OBJECTS: usize = MAX_PENDING_OBJECTS - MAX_PENDING_OBJECTS_PER_TRACK_ALIAS - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelSink {
    Absent,
    Buffer { created_at: u64, objects: usize },
    Receiver { reader_open: bool },
    Cancelled(u64),
}

#[derive(Debug, Clone)]
struct ModelState {
    action: String,
    /// The alias the action picked; `None` for `tick`.
    alias: Option<u64>,
    sinks: HashMap<u64, ModelSink>,
    now: u64,
    duplicate: bool,
}

struct Driver {
    sinks: ObjectSinks,
    /// The application's end of each installed receiver whose reader is open.
    readers: HashMap<u64, IncomingObjectReceiver>,
    duplicate: bool,
}

impl Driver {
    fn new() -> Self {
        let mut sinks = ObjectSinks::default();
        for index in 0..FILLER_OBJECTS {
            let track_alias = 100 + (index / MAX_PENDING_OBJECTS_PER_TRACK_ALIAS) as u64;
            sinks.notify(track_alias, datagram(), Duration::ZERO);
        }
        sinks.expiries.clear();
        Self {
            sinks,
            readers: HashMap::new(),
            duplicate: false,
        }
    }

    fn step(&mut self, before: &ModelState, after: &ModelState) {
        let now = TIME_UNIT * u32::try_from(after.now).unwrap();
        let Some(alias) = after.alias else {
            return;
        };
        match after.action.as_str() {
            "arrive" => self.arrive(alias, before, after, now),
            "install" => self.install(alias, before, after, now),
            "cancelSubscription" => assert_eq!(
                self.sinks.cancel_subscription(alias, now),
                Some(alias),
                "the receiver to cancel"
            ),
            "cancelUnclaimed" => self.sinks.cancel_unclaimed(alias, now),
            "dropReader" => {
                self.readers
                    .remove(&alias)
                    .expect("the model drops only an open reader");
            }
            other => panic!("unknown action {other}"),
        }
    }

    fn arrive(&mut self, alias: u64, before: &ModelState, after: &ModelState, now: Duration) {
        let objects = match (before.sinks[&alias], after.sinks[&alias]) {
            (ModelSink::Buffer { objects: 1, .. }, ModelSink::Buffer { objects: 2, .. }) => {
                MAX_PENDING_OBJECTS_PER_TRACK_ALIAS - 1
            }
            _ => 1,
        };
        for _ in 0..objects {
            let notification = self.sinks.notify(alias, datagram(), now);
            match after.sinks[&alias] {
                ModelSink::Receiver { reader_open: true } => assert!(
                    matches!(notification, IncomingObjectNotification::Notified),
                    "an open reader got {notification:?}"
                ),
                ModelSink::Receiver { reader_open: false } => assert!(
                    matches!(notification, IncomingObjectNotification::ReceiverClosed),
                    "a dropped reader got {notification:?}"
                ),
                _ => {}
            }
        }
        if let Some(reader) = self.readers.get_mut(&alias) {
            drain(reader);
        }
    }

    fn install(&mut self, alias: u64, before: &ModelState, after: &ModelState, now: Duration) {
        let (sender, mut reader) = incoming_object_channel();
        let receiver = SinkReceiver {
            request_id: alias,
            sender,
            logical_alias: alias,
            newest_group: None,
            cutover: None,
            default_publisher_priority: 128,
            open_subgroups: OpenSubgroups::new(),
            arrived_streams: watch::Sender::new(0),
        };
        if let Err(code) = self.sinks.install(alias, receiver, now) {
            assert_eq!(code, TerminationErrorCode::DuplicateTrackAlias);
            self.duplicate = true;
            return;
        }
        let delivered = drain(&mut reader);
        let expected = match before.sinks[&alias] {
            ModelSink::Buffer {
                created_at,
                objects,
            } if created_at + MODEL_PERIOD > after.now => code_objects(objects),
            _ => 0,
        };
        assert_eq!(delivered, expected, "objects handed to the new receiver");
        self.readers.insert(alias, reader);
    }

    fn observed(&self, alias: u64) -> ModelSink {
        match self.sinks.sinks.get(&alias) {
            None => ModelSink::Absent,
            Some(ObjectSink::Buffer {
                objects,
                created_at,
            }) => ModelSink::Buffer {
                created_at: model_time(*created_at),
                objects: model_objects(objects.len()),
            },
            Some(ObjectSink::Receiver(_)) => ModelSink::Receiver {
                reader_open: self.readers.contains_key(&alias),
            },
            Some(ObjectSink::Cancelled { created_at }) => {
                ModelSink::Cancelled(model_time(*created_at))
            }
        }
    }

    fn check(&self, model: &ModelState) {
        let mut buffered = FILLER_OBJECTS;
        for (&alias, &sink) in &model.sinks {
            assert_eq!(self.observed(alias), sink, "the sink of alias {alias}");
            if let ModelSink::Buffer { objects, .. } = sink {
                buffered += code_objects(objects);
            }
        }
        assert_eq!(self.sinks.pending_objects, buffered, "pending objects");
        assert_eq!(self.duplicate, model.duplicate, "duplicate track alias");
    }
}

fn datagram() -> IncomingObject {
    IncomingObject::Datagram(IncomingDatagram::new(datagram_object(), Version::Draft18))
}

fn drain(reader: &mut IncomingObjectReceiver) -> usize {
    std::iter::from_fn(|| reader.try_recv().ok()).count()
}

fn model_time(time: Duration) -> u64 {
    u64::try_from(time.as_nanos() / TIME_UNIT.as_nanos()).unwrap()
}

fn code_objects(objects: usize) -> usize {
    if objects == MODEL_PER_ALIAS {
        MAX_PENDING_OBJECTS_PER_TRACK_ALIAS
    } else {
        objects
    }
}

fn model_objects(objects: usize) -> usize {
    match objects {
        MAX_PENDING_OBJECTS_PER_TRACK_ALIAS => MODEL_PER_ALIAS,
        0 | 1 => objects,
        _ => panic!("{objects} objects have no model count"),
    }
}

fn uint(value: &Value) -> u64 {
    u64::try_from(int(value)).unwrap()
}

/// The model's aliases `a1`, `a2` are the code's track aliases 1, 2.
fn alias(value: &Value) -> u64 {
    let name = value.as_str().unwrap();
    name.strip_prefix('a')
        .and_then(|number| number.parse().ok())
        .unwrap_or_else(|| panic!("unknown alias {name}"))
}

fn sink(value: &Value) -> ModelSink {
    let payload = &value["value"];
    match tag(value) {
        "Absent" => ModelSink::Absent,
        "Buffer" => ModelSink::Buffer {
            created_at: uint(&payload["createdAt"]),
            objects: payload["objects"].as_array().unwrap().len(),
        },
        "Receiver" => ModelSink::Receiver {
            reader_open: boolean(&payload["readerOpen"]),
        },
        "Cancelled" => ModelSink::Cancelled(uint(payload)),
        other => panic!("unknown Sink {other}"),
    }
}

fn model_state(state: &Value) -> ModelState {
    ModelState {
        action: action(state).to_owned(),
        alias: nondet(state, "a").map(alias),
        sinks: map(var(state, "sinks"))
            .map(|(key, value)| (alias(key), sink(value)))
            .collect(),
        now: uint(var(state, "now")),
        duplicate: boolean(var(state, "duplicate")),
    }
}

fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new();
    driver.check(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        // Identifies the trace file and step of a failing assertion.
        eprintln!(
            "{} step {}: {} {:?}",
            trace.path.display(),
            index + 1,
            pair[1].action,
            pair[1].alias
        );
        driver.step(&pair[0], &pair[1]);
        driver.check(&pair[1]);
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace);
    }
}
