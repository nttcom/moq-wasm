use crate::modules::domain::track_key::{TrackNamespace, TrackNamespacePrefix};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NamespaceRoute {
    Publisher(TrackNamespace),
    Subscriber(TrackNamespacePrefix),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RouteChange {
    Register,
    Withdraw,
}

impl RouteChange {
    pub(crate) fn needed(wanted: bool, held: bool) -> Option<Self> {
        match (wanted, held) {
            (true, false) => Some(Self::Register),
            (false, true) => Some(Self::Withdraw),
            _ => None,
        }
    }
}

