//! The load of each scenario.

use clap::ValueEnum;
use serde::Serialize;

use crate::delivery::TrackSpec;

const VIDEO: TrackSpec = TrackSpec {
    name: "video",
    objects_per_sec: 30,
    objects_per_group: 30,
    first_object_bytes: 40_000,
    object_bytes: 9_000,
};
const AUDIO: TrackSpec = TrackSpec {
    name: "audio",
    objects_per_sec: 50,
    objects_per_group: 1,
    first_object_bytes: 160,
    object_bytes: 160,
};
const TICK: TrackSpec = TrackSpec {
    name: "tick",
    objects_per_sec: 1,
    objects_per_group: 1,
    first_object_bytes: 160,
    object_bytes: 160,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Name {
    VideoFanout,
    AudioFanout,
    Meeting,
    Idle,
    Connect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topology {
    /// Every subscriber takes the tracks of one publisher, round-robin.
    Fanout,
    /// Every participant publishes and takes the tracks of all others.
    Mesh,
    /// Connections opened and closed, no tracks.
    Connect,
}

#[derive(Debug, Clone, Serialize)]
pub struct Scenario {
    pub name: Name,
    #[serde(skip)]
    pub topology: Topology,
    pub publishers: usize,
    /// In a mesh, the participants: the same as `publishers`.
    pub subscribers: usize,
    pub tracks: Vec<TrackSpec>,
    /// Connections opening at once.
    pub concurrency: usize,
}

const JOIN_CONCURRENCY: usize = 32;

impl Name {
    pub fn scenario(self) -> Scenario {
        let (topology, publishers, subscribers, tracks): (_, _, _, &[TrackSpec]) = match self {
            Self::VideoFanout => (Topology::Fanout, 1, 200, &[VIDEO]),
            Self::AudioFanout => (Topology::Fanout, 1, 1000, &[AUDIO]),
            Self::Meeting => (Topology::Mesh, 20, 20, &[AUDIO, VIDEO]),
            Self::Idle => (Topology::Fanout, 1, 2000, &[TICK]),
            Self::Connect => (Topology::Connect, 0, 0, &[]),
        };
        Scenario {
            name: self,
            topology,
            publishers,
            subscribers,
            tracks: tracks.to_vec(),
            concurrency: JOIN_CONCURRENCY,
        }
    }
}
