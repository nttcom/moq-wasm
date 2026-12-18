//! Replays `docs/architecture/moqt/models/object_ledger.qnt`.
//!
//! The driver maps each model copy and the session version to the real
//! `ObjectLedger::check`, and compares the returned result and the recorded
//! entry after every step.

use bytes::Bytes;
use serde_json::Value;

use super::*;
use crate::{
    modules::{
        moqt::{
            control_plane::control_messages::messages::parameters::location::Location,
            version::Version,
        },
        test_support::model_traces::{Trace, action, boolean, traces, uint, var},
    },
    object::{
        ExtensionHeaders, ForwardingPreference, KeyValuePair, MalformedTrackError, Object,
        ObjectStatus, VariantType,
    },
};

const LOCATION: Location = Location {
    group_id: 0,
    object_id: 0,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelCopy {
    source: String,
    forwarding: String,
    subgroup: u64,
    priority: u8,
    status: String,
    payload: u64,
    ext: u64,
}

impl ModelCopy {
    fn of(value: &Value) -> Self {
        Self {
            source: value["source"].as_str().unwrap().to_owned(),
            forwarding: value["forwarding"].as_str().unwrap().to_owned(),
            subgroup: uint(&value["subgroup"]),
            priority: u8::try_from(uint(&value["priority"])).unwrap(),
            status: value["status"].as_str().unwrap().to_owned(),
            payload: uint(&value["payload"]),
            ext: uint(&value["ext"]),
        }
    }

    fn status(&self) -> ObjectStatus {
        match self.status.as_str() {
            "normal" => ObjectStatus::Normal,
            "missing" => ObjectStatus::DoesNotExist,
            "eog" => ObjectStatus::EndOfGroup,
            "eot" => ObjectStatus::EndOfTrack,
            other => panic!("unknown status {other}"),
        }
    }

    fn payload_bytes(&self) -> Bytes {
        match self.payload {
            0 => Bytes::from_static(b"payload zero"),
            1 => Bytes::from_static(b"payload one"),
            other => panic!("unknown payload {other}"),
        }
    }

    fn object(&self) -> Object {
        let forwarding = match self.forwarding.as_str() {
            "subgroup" => ForwardingPreference::Subgroup {
                subgroup_id: self.subgroup,
            },
            "datagram" => ForwardingPreference::Datagram,
            other => panic!("unknown forwarding {other}"),
        };
        let extension_headers = if self.ext == 0 {
            ExtensionHeaders::default()
        } else {
            ExtensionHeaders::new(vec![KeyValuePair {
                key: 0x02,
                value: VariantType::Even(self.ext),
            }])
        };
        Object {
            location: LOCATION,
            forwarding,
            publisher_priority: self.priority,
            status: self.status(),
            extension_headers,
            payload: self.payload_bytes(),
            ends_group: false,
        }
    }

    fn source(&self, version: Version) -> CopySource {
        match self.source.as_str() {
            "sub" => CopySource::Subscription(version),
            "fetch" => CopySource::Fetch(version),
            other => panic!("unknown source {other}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelRecorded {
    subgroup: u64,
    datagram: bool,
    inferred: bool,
    priority: u8,
    status: ObjectStatus,
    payload: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelEntry {
    Absent,
    Present(ModelRecorded),
}

#[derive(Debug)]
struct ModelState {
    action: String,
    version: Option<Version>,
    entry: ModelEntry,
    log: Vec<(ModelCopy, bool)>,
}

fn model_entry(value: &Value) -> ModelEntry {
    match value["tag"].as_str().unwrap() {
        "Absent" => ModelEntry::Absent,
        "Present" => {
            let recorded = &value["value"];
            let status = match recorded["status"].as_str().unwrap() {
                "normal" => ObjectStatus::Normal,
                "missing" => ObjectStatus::DoesNotExist,
                "eog" => ObjectStatus::EndOfGroup,
                "eot" => ObjectStatus::EndOfTrack,
                other => panic!("unknown recorded status {other}"),
            };
            ModelEntry::Present(ModelRecorded {
                subgroup: uint(&recorded["subgroup"]),
                datagram: boolean(&recorded["datagram"]),
                inferred: boolean(&recorded["inferred"]),
                priority: u8::try_from(uint(&recorded["priority"])).unwrap(),
                status,
                payload: uint(&recorded["payload"]),
            })
        }
        other => panic!("unknown entry {other}"),
    }
}

fn model_state(state: &Value) -> ModelState {
    let version = match var(state, "version").as_str().unwrap() {
        "unset" => None,
        "d14" => Some(Version::Draft14),
        "d18" => Some(Version::Draft18),
        other => panic!("unknown version {other}"),
    };
    let log = var(state, "log")
        .as_array()
        .expect("the model log")
        .iter()
        .map(|entry| (ModelCopy::of(&entry["copy"]), boolean(&entry["accepted"])))
        .collect();
    ModelState {
        action: action(state).to_owned(),
        version,
        entry: model_entry(var(state, "entry")),
        log,
    }
}

struct Driver {
    ledger: ObjectLedger,
    version: Option<Version>,
    accepted_log: Vec<bool>,
}

impl Driver {
    fn new() -> Self {
        Self {
            ledger: ObjectLedger::new(),
            version: None,
            accepted_log: Vec::new(),
        }
    }

    fn check(&self, copy: &ModelCopy) -> bool {
        let version = self.version.expect("a version before check");
        match self.ledger.check(&copy.object(), copy.source(version)) {
            Ok(()) => true,
            Err(MalformedTrackError::ConflictingDuplicate { location }) => {
                assert_eq!(location, LOCATION, "conflicting duplicate location");
                false
            }
            Err(error) => panic!("unexpected error {error:?}"),
        }
    }

    fn payload_hash(&self, payload: u64) -> u64 {
        let bytes = match payload {
            0 => &b"payload zero"[..],
            1 => &b"payload one"[..],
            other => panic!("unknown payload {other}"),
        };
        let mut hasher = self.ledger.payload_hasher();
        hasher.update(bytes);
        hasher.0.finish() & PAYLOAD_HASH
    }

    fn check_state(&self, model: &ModelState) {
        assert_eq!(self.version, model.version, "the session version");
        let objects = self.ledger.objects.lock().expect("object ledger poisoned");
        match &model.entry {
            ModelEntry::Absent => {
                assert!(objects.is_empty(), "the ledger has no entry");
            }
            ModelEntry::Present(expected) => {
                assert_eq!(objects.len(), 1, "one recorded entry");
                let recorded = objects.get(&LOCATION).expect("the recorded entry");
                assert_eq!(recorded.subgroup, expected.subgroup, "the subgroup");
                assert_eq!(recorded.datagram(), expected.datagram, "the datagram flag");
                assert_eq!(
                    recorded.forwarding_inferred(),
                    expected.inferred,
                    "the inferred flag"
                );
                assert_eq!(recorded.priority(), expected.priority, "the priority");
                assert_eq!(recorded.status(), expected.status, "the status");
                assert_eq!(
                    recorded.payload_hash(),
                    self.payload_hash(expected.payload),
                    "the payload hash"
                );
            }
        }
        drop(objects);
        let model_log: Vec<bool> = model.log.iter().map(|(_, accepted)| *accepted).collect();
        assert_eq!(self.accepted_log, model_log, "the check decisions");
    }

    fn step(&mut self, before: &ModelState, after: &ModelState) {
        match after.action.as_str() {
            "init" => {}
            "setUp" => {
                assert_eq!(before.version, None, "setUp leaves the version unset");
                assert!(after.version.is_some(), "setUp sets the version");
                self.version = after.version;
            }
            "check" => {
                assert_eq!(
                    after.log.len(),
                    before.log.len() + 1,
                    "check appends one decision"
                );
                assert_eq!(
                    &after.log[..before.log.len()],
                    &before.log[..],
                    "previous decisions unchanged"
                );
                let copy = after.log.last().expect("the appended copy").0.clone();
                let accepted = self.check(&copy);
                let expected = after.log.last().expect("the appended decision").1;
                assert_eq!(accepted, expected, "the check result for {copy:?}");
                self.accepted_log.push(accepted);
            }
            "stutter" => {}
            other => panic!("unknown action {other}"),
        }
    }
}

fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new();
    assert_eq!(states[0].action, "init");
    assert_eq!(states[0].entry, ModelEntry::Absent);
    driver.check_state(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        eprintln!(
            "{} step {}: {}",
            trace.path.display(),
            index + 1,
            pair[1].action
        );
        driver.step(&pair[0], &pair[1]);
        driver.check_state(&pair[1]);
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
