use std::collections::{HashMap, HashSet};

use crate::modules::domain::track_key::{TrackNamespace, TrackNamespacePrefix};

/// A namespace route this relay can hold in the route registry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NamespaceRoute {
    /// Wanted while a client publishes the namespace.
    Publisher(TrackNamespace),
    /// Wanted while a client subscribes to the prefix.
    Subscriber(TrackNamespacePrefix),
}

/// What brings a route in the route registry to what clients want.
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

/// The watched-namespace routes this relay holds, each with whether the last
/// pass found no client watching the namespace.
#[derive(Default)]
pub(super) struct WatchedRoutes(HashMap<TrackNamespace, bool>);

impl WatchedRoutes {
    /// Returns whether the namespace was not watched yet.
    pub(super) fn watch(&mut self, track_namespace: &TrackNamespace) -> bool {
        self.0.insert(track_namespace.clone(), false).is_none()
    }

    pub(super) fn forget(&mut self, track_namespace: &TrackNamespace) {
        self.0.remove(track_namespace);
    }

    /// Returns and forgets the namespaces that neither this pass nor the one
    /// before found in `watched`.
    pub(super) fn pass(&mut self, watched: &HashSet<TrackNamespace>) -> Vec<TrackNamespace> {
        let mut released = Vec::new();
        for (track_namespace, unwatched_at_last_pass) in self.0.iter_mut() {
            if watched.contains(track_namespace) {
                *unwatched_at_last_pass = false;
            } else if *unwatched_at_last_pass {
                released.push(track_namespace.clone());
            } else {
                *unwatched_at_last_pass = true;
            }
        }
        for track_namespace in &released {
            self.0.remove(track_namespace);
        }
        released
    }
}
