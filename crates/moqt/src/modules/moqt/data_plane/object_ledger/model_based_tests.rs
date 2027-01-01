//! Replays `docs/architecture/moqt/models/object_ledger.qnt`.
//!
//! The driver maps each model copy and the session version to the real
//! `ObjectLedger::check`, and compares the returned result and the recorded
//! entry after every step.

use bytes::Bytes;
use quint_replay::{Step, replay_all};
use serde::{Deserialize, Deserializer};

use super::*;
use crate::{
    modules::moqt::{
        control_plane::control_messages::messages::parameters::location::Location, version::Version,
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

fn object_status(status: &str) -> ObjectStatus {
    match status {
        "normal" => ObjectStatus::Normal,
        "missing" => ObjectStatus::DoesNotExist,
        "eog" => ObjectStatus::EndOfGroup,
        "eot" => ObjectStatus::EndOfTrack,
        other => panic!("unknown status {other}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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
            status: object_status(&self.status),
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

fn recorded_status<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ObjectStatus, D::Error> {
    String::deserialize(deserializer).map(|status| object_status(&status))
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct ModelRecorded {
    subgroup: u64,
    datagram: bool,
    inferred: bool,
    priority: u8,
    #[serde(deserialize_with = "recorded_status")]
    status: ObjectStatus,
    payload: u64,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum ModelEntry {
    Absent,
    Present(ModelRecorded),
}

fn session_version<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Version>, D::Error> {
    Ok(match String::deserialize(deserializer)?.as_str() {
        "unset" => None,
        "d14" => Some(Version::Draft14),
        "d18" => Some(Version::Draft18),
        other => panic!("unknown version {other}"),
    })
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct Decision {
    copy: ModelCopy,
    accepted: bool,
}

#[derive(Debug, Deserialize)]
struct ModelState {
    #[serde(deserialize_with = "session_version")]
    version: Option<Version>,
    entry: ModelEntry,
    log: Vec<Decision>,
}

struct Driver {
    ledger: ObjectLedger,
    version: Option<Version>,
    accepted_log: Vec<bool>,
}

impl quint_replay::Driver for Driver {
    type State = ModelState;

    async fn new(_index: usize, steps: &[Step<ModelState>]) -> Self {
        let init = &steps[0].state;
        assert_eq!(init.entry, ModelEntry::Absent);
        Self {
            ledger: ObjectLedger::new(),
            version: None,
            accepted_log: Vec::new(),
        }
    }

    async fn step(&mut self, before: &ModelState, step: &Step<ModelState>) {
        let after = &step.state;
        match step.action.as_str() {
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
                let copy = &after.log.last().expect("the appended copy").copy;
                let accepted = self.check_copy(copy);
                let expected = after.log.last().expect("the appended decision").accepted;
                assert_eq!(accepted, expected, "the check result for {copy:?}");
                self.accepted_log.push(accepted);
            }
            "stutter" => {}
            other => panic!("unknown action {other}"),
        }
    }

    async fn check(&mut self, model: &ModelState) {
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
        let model_log: Vec<bool> = model.log.iter().map(|decision| decision.accepted).collect();
        assert_eq!(self.accepted_log, model_log, "the check decisions");
    }
}

impl Driver {
    fn check_copy(&self, copy: &ModelCopy) -> bool {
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
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
