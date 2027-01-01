use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum MoqtState {
    #[serde(rename = "MNone")]
    None,
    #[serde(rename = "MHeld")]
    Held,
    #[serde(rename = "MActive")]
    Active,
}

/// moqt's view of a subscriber's SUBSCRIBE_NAMESPACE.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct MoqtSub {
    pub(super) state: MoqtState,
    pub(super) prefix: String,
    pub(super) held: BTreeSet<String>,
    pub(super) told: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum PubPhase {
    #[serde(rename = "PIdle")]
    Idle,
    #[serde(rename = "PRouting")]
    Routing,
    #[serde(rename = "PUnregistered")]
    Unregistered,
    #[serde(rename = "PLeaving")]
    Leaving,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct PubTask {
    pub(super) phase: PubPhase,
    pub(super) ns: String,
    pub(super) slot: i64,
    pub(super) leaving: BTreeSet<String>,
    pub(super) reconciles: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Check {
    #[serde(rename = "CPublished")]
    Published,
    #[serde(rename = "CWithdrawn")]
    Withdrawn,
    #[serde(rename = "CStillBy")]
    StillBy,
}

/// An announcement or withdrawal waiting for its subscriber.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct Entry {
    pub(super) ns: String,
    pub(super) check: Check,
    /// Empty once the publisher's session ended.
    #[serde(rename = "pub")]
    pub(super) publisher: String,
    pub(super) offered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum SubPhase {
    #[serde(rename = "SIdle")]
    Idle,
    #[serde(rename = "SRouting")]
    Routing,
    #[serde(rename = "SFailing")]
    Failing,
    #[serde(rename = "SOffering")]
    Offering,
    UnReleasing,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct SubTask {
    pub(super) phase: SubPhase,
    pub(super) prefix: String,
    pub(super) target: String,
    pub(super) todo: BTreeSet<String>,
}

/// The model's state less its ghost flags (`duplicate`, `untoldDone`,
/// `strayAnnounced`), which `quint run --invariant safety` keeps false in
/// every trace.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct State {
    /// (publisher, namespace, slot).
    #[serde(deserialize_with = "publications")]
    pub(super) pubs: BTreeSet<(String, String, i64)>,
    /// (subscriber, prefix).
    #[serde(deserialize_with = "subscriptions")]
    pub(super) subs: BTreeSet<(String, String)>,
    pub(super) rec: BTreeMap<String, BTreeSet<String>>,
    pub(super) pub_routes: BTreeSet<String>,
    pub(super) sub_routes: BTreeSet<String>,
    pub(super) moqt: BTreeMap<String, MoqtSub>,
    pub(super) stray: BTreeMap<String, BTreeSet<String>>,
    pub(super) queue: BTreeMap<String, Vec<Entry>>,
    pub(super) pub_tasks: BTreeMap<String, PubTask>,
    pub(super) sub_tasks: BTreeMap<String, SubTask>,
}

fn publications<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeSet<(String, String, i64)>, D::Error> {
    #[derive(PartialEq, Eq, PartialOrd, Ord, Deserialize)]
    struct Publication {
        #[serde(rename = "pub")]
        publisher: String,
        ns: String,
        slot: i64,
    }
    let records = BTreeSet::<Publication>::deserialize(deserializer)?;
    Ok(records
        .into_iter()
        .map(|record| (record.publisher, record.ns, record.slot))
        .collect())
}

fn subscriptions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeSet<(String, String)>, D::Error> {
    #[derive(PartialEq, Eq, PartialOrd, Ord, Deserialize)]
    struct Subscription {
        sub: String,
        prefix: String,
    }
    let records = BTreeSet::<Subscription>::deserialize(deserializer)?;
    Ok(records
        .into_iter()
        .map(|record| (record.sub, record.prefix))
        .collect())
}
