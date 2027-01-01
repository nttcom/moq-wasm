use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Phase {
    Idle,
    Joining,
    Member,
    RollingBack,
    Reverting,
    Leaving,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub(super) struct Side {
    pub(super) members: BTreeSet<String>,
    pub(super) route: bool,
    pub(super) phase: BTreeMap<String, Phase>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
pub(super) enum Cleanup {
    #[serde(rename = "CNone")]
    None,
    #[serde(rename = "CPrefix")]
    Prefix,
    #[serde(rename = "CNamespace")]
    Namespace,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct State {
    #[serde(rename = "pub")]
    pub(super) publishers: Side,
    #[serde(rename = "sub")]
    pub(super) subscribers: Side,
    pub(super) cleanup: BTreeMap<String, Cleanup>,
    pub(super) cleanup_reconciles_namespace: BTreeSet<String>,
    pub(super) cleanup_reconciles_prefix: BTreeSet<String>,
}
