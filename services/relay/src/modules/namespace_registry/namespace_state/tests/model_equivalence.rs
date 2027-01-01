use std::collections::{BTreeMap, BTreeSet};

use moqt::namespace::NamespaceInterest;
use proptest::{collection::vec, prelude::*};

use super::super::*;
use crate::modules::{
    namespace_registry::routes::{NamespaceRoute, RouteChange},
    test_support::{ns, ns_path},
};

fn paths(namespaces: Vec<TrackNamespace>) -> Vec<String> {
    namespaces.iter().map(ns_path).collect()
}

const NAMESPACES: [&str; 5] = ["a", "a/b", "a/b/c", "a/c", "ab"];
const PREFIXES: [&str; 6] = ["", "a", "a/b", "a/b/c", "a/c", "ab"];
const INTERESTS: [NamespaceInterest; 3] = [
    NamespaceInterest::Namespaces,
    NamespaceInterest::Tracks,
    NamespaceInterest::NamespacesAndTracks,
];
const SESSIONS: [SessionId; 4] = [
    SessionId::new(1),
    SessionId::new(2),
    SessionId::new(3),
    SessionId::new(4),
];
const ROUTES: usize = NAMESPACES.len() + PREFIXES.len();
const REQUEST_IDS: u64 = 3;

fn route_key(route: usize) -> (bool, &'static str) {
    match NAMESPACES.get(route) {
        Some(track_namespace) => (true, track_namespace),
        None => (false, PREFIXES[route - NAMESPACES.len()]),
    }
}

fn namespace_route(route: usize) -> NamespaceRoute {
    match route_key(route) {
        (true, track_namespace) => NamespaceRoute::Publisher(ns(track_namespace)),
        (false, prefix) => NamespaceRoute::Subscriber(ns(prefix)),
    }
}

fn peer_of(session_id: SessionId) -> SessionPeer {
    if session_id <= SessionId::new(2) {
        SessionPeer::Client
    } else {
        SessionPeer::Relay
    }
}

fn fields(track_namespace: &str) -> Vec<&str> {
    if track_namespace.is_empty() {
        Vec::new()
    } else {
        track_namespace.split('/').collect()
    }
}

fn has_prefix(track_namespace: &str, prefix: &str) -> bool {
    fields(track_namespace).starts_with(&fields(prefix))
}

fn asks_for(interest: NamespaceInterest) -> (bool, bool) {
    match interest {
        NamespaceInterest::Namespaces => (true, false),
        NamespaceInterest::Tracks => (false, true),
        NamespaceInterest::NamespacesAndTracks => (true, true),
    }
}

fn shares(held: NamespaceInterest, wanted: NamespaceInterest) -> bool {
    let (held_namespaces, held_tracks) = asks_for(held);
    let (wanted_namespaces, wanted_tracks) = asks_for(wanted);
    (held_namespaces && wanted_namespaces) || (held_tracks && wanted_tracks)
}

#[derive(Clone, Debug)]
enum Operation {
    Publish {
        session: SessionId,
        request_id: u64,
        namespace: usize,
    },
    WithdrawPublication {
        session: SessionId,
        request_id: Option<u64>,
        namespace: usize,
    },
    Subscribe {
        session: SessionId,
        prefix: usize,
        interest: usize,
        forward: bool,
        request_id: u64,
    },
    MovePrefix {
        session: SessionId,
        prefix: usize,
        new_prefix: usize,
        interest: usize,
        request_id: u64,
    },
    Unsubscribe {
        session: SessionId,
        prefix: usize,
        interest: usize,
        request_id: Option<u64>,
    },
    Decide {
        session: SessionId,
        namespace: usize,
        kind: Kind,
    },
    NotCovered {
        session: SessionId,
        namespace: usize,
    },
    Decline {
        session: SessionId,
        namespace: usize,
    },
    ForgetAnnounced {
        session: SessionId,
        prefix: usize,
        kept: Option<usize>,
    },
    Purge {
        prefix: usize,
    },
    RemoveSession {
        session: SessionId,
    },
    SubscribeAtRelay {
        session: SessionId,
        namespace: usize,
    },
    UnsubscribeAtRelay {
        session: SessionId,
        namespace: usize,
    },
    ReleaseRelaySubscriptions {
        session: SessionId,
        prefix: usize,
    },
    SupersedeUnder {
        session: SessionId,
        prefix: usize,
    },
    Supersede {
        session: SessionId,
        request_ids: Vec<u64>,
    },
    FinishReplacement {
        session: SessionId,
    },
    ReconcileRoute {
        route: usize,
        registers: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Published,
    PublishedAfterDecline,
    StillPublishedBy(SessionId),
    ToRelay,
    PublisherWithdrew(SessionId),
    Unpublished,
    WithdrawnFromRelay,
}

fn kind() -> impl Strategy<Value = Kind> {
    let session = || prop::sample::select(SESSIONS.to_vec());
    prop_oneof![
        Just(Kind::Published),
        Just(Kind::PublishedAfterDecline),
        session().prop_map(Kind::StillPublishedBy),
        Just(Kind::ToRelay),
        session().prop_map(Kind::PublisherWithdrew),
        Just(Kind::Unpublished),
        Just(Kind::WithdrawnFromRelay),
    ]
}

fn operation() -> impl Strategy<Value = Operation> {
    let session = || prop::sample::select(SESSIONS.to_vec());
    let namespace = || 0..NAMESPACES.len();
    let prefix = || 0..PREFIXES.len();
    let interest = || 0..INTERESTS.len();
    prop_oneof![
        4 => (session(), 0..REQUEST_IDS, namespace()).prop_map(|(session, request_id, namespace)| {
            Operation::Publish { session, request_id, namespace }
        }),
        2 => (session(), prop::option::of(0..REQUEST_IDS), namespace()).prop_map(
            |(session, request_id, namespace)| Operation::WithdrawPublication { session, request_id, namespace }
        ),
        4 => (session(), prefix(), interest(), any::<bool>(), 0..REQUEST_IDS).prop_map(
            |(session, prefix, interest, forward, request_id)| Operation::Subscribe {
                session,
                prefix,
                interest,
                forward,
                request_id,
            }
        ),
        1 => (session(), prefix(), prefix(), interest(), 0..REQUEST_IDS).prop_map(
            |(session, prefix, new_prefix, interest, request_id)| Operation::MovePrefix {
                session,
                prefix,
                new_prefix,
                interest,
                request_id,
            }
        ),
        2 => (
            session(),
            prefix(),
            interest(),
            prop::option::of(0..REQUEST_IDS),
        )
            .prop_map(|(session, prefix, interest, request_id)| {
                Operation::Unsubscribe {
                    session,
                    prefix,
                    interest,
                    request_id,
                }
            }),
        6 => (session(), namespace(), kind()).prop_map(|(session, namespace, kind)| {
            Operation::Decide { session, namespace, kind }
        }),
        1 => (session(), namespace()).prop_map(|(session, namespace)| Operation::NotCovered { session, namespace }),
        2 => (session(), namespace()).prop_map(|(session, namespace)| Operation::Decline { session, namespace }),
        1 => (session(), prefix(), prop::option::of(prefix())).prop_map(|(session, prefix, kept)| {
            Operation::ForgetAnnounced { session, prefix, kept }
        }),
        1 => prefix().prop_map(|prefix| Operation::Purge { prefix }),
        1 => session().prop_map(|session| Operation::RemoveSession { session }),
        2 => (session(), namespace()).prop_map(|(session, namespace)| Operation::SubscribeAtRelay { session, namespace }),
        1 => (session(), namespace()).prop_map(|(session, namespace)| Operation::UnsubscribeAtRelay { session, namespace }),
        1 => (session(), prefix()).prop_map(|(session, prefix)| Operation::ReleaseRelaySubscriptions { session, prefix }),
        1 => (session(), prefix()).prop_map(|(session, prefix)| Operation::SupersedeUnder { session, prefix }),
        1 => (session(), vec(0..REQUEST_IDS, 0..3)).prop_map(|(session, request_ids)| Operation::Supersede { session, request_ids }),
        1 => session().prop_map(|session| Operation::FinishReplacement { session }),
        3 => (0..ROUTES, prop::bool::weighted(0.8)).prop_map(|(route, registers)| Operation::ReconcileRoute { route, registers }),
    ]
}

#[derive(Debug, PartialEq, Eq)]
enum Output {
    None,
    Bool(bool),
    Withdrawal(Withdrawal),
    PrefixMove(PrefixMove),
    Unsubscribed(PeerRemoval),
    Decision(Result<Delivery, Skipped>),
    Declined(Option<Announcement>),
    Namespaces(Vec<String>),
    Replaced(Option<Vec<String>>),
    Removed(RemovedNamespaces),
    Route(Option<RouteChange>),
}

#[derive(Default)]
struct Model {
    publications: BTreeSet<(String, SessionId, u64)>,
    subscriptions: BTreeMap<(String, SessionId, usize), (bool, u64)>,
    announced: BTreeSet<(SessionId, String)>,
    /// The number of each announced namespace's announcement, and the Request
    /// ID of the subscription covering it then.
    sent: BTreeMap<(SessionId, String), (u64, Option<u64>)>,
    /// The number of each declined announcement.
    declined: BTreeMap<(SessionId, String), u64>,
    /// The number each publication got when it was last published.
    numbers: BTreeMap<(String, SessionId, u64), u64>,
    next_number: u64,
    relay_subscribed: BTreeSet<(SessionId, String)>,
    superseded: BTreeSet<(SessionId, u64)>,
    replacing: BTreeMap<SessionId, (Vec<String>, Vec<String>)>,
    held_routes: BTreeSet<(bool, String)>,
}

impl Model {
    fn publishers<'a>(
        &'a self,
        track_namespace: &'a str,
    ) -> impl Iterator<Item = (SessionId, u64)> + 'a {
        self.publications
            .iter()
            .filter(move |(namespace, _, _)| namespace == track_namespace)
            .map(|(_, session, request_id)| (*session, *request_id))
    }

    fn has_client_publisher(&self, track_namespace: &str) -> bool {
        self.publishers(track_namespace)
            .any(|(session, _)| peer_of(session) == SessionPeer::Client)
    }

    fn announces_to(&self, peer: SessionPeer, track_namespace: &str) -> bool {
        match peer {
            SessionPeer::Client => self.publishers(track_namespace).next().is_some(),
            SessionPeer::Relay => self.has_client_publisher(track_namespace),
        }
    }

    fn client_publishers_of(&self, track_namespace: &str) -> BTreeSet<SessionId> {
        self.publications
            .iter()
            .filter(|(namespace, session, _)| {
                (namespace == track_namespace
                    || (!namespace.is_empty() && has_prefix(track_namespace, namespace)))
                    && peer_of(*session) == SessionPeer::Client
            })
            .map(|(_, session, _)| *session)
            .collect()
    }

    fn published_under(&self, prefix: &str) -> Vec<String> {
        let namespaces: BTreeSet<String> = self
            .publications
            .iter()
            .filter(|(namespace, _, _)| has_prefix(namespace, prefix))
            .map(|(namespace, _, _)| namespace.clone())
            .collect();
        namespaces.into_iter().collect()
    }

    fn is_watched_by_client(&self, track_namespace: &str) -> bool {
        self.subscriptions.keys().any(|(prefix, session, _)| {
            has_prefix(track_namespace, prefix) && peer_of(*session) == SessionPeer::Client
        })
    }

    fn has_client_subscriber(&self, prefix: &str) -> bool {
        self.subscriptions
            .keys()
            .any(|(held, session, _)| held == prefix && peer_of(*session) == SessionPeer::Client)
    }

    fn subscription(
        &self,
        session: SessionId,
        prefix: &str,
        interest: usize,
    ) -> Option<NamespaceSubscription> {
        self.subscriptions
            .get(&(prefix.to_string(), session, interest))
            .map(|&(forward, request_id)| NamespaceSubscription {
                interest: INTERESTS[interest],
                peer: peer_of(session),
                forward,
                request_id,
            })
    }

    fn subscribers(
        &self,
        track_namespace: &str,
        wanted: NamespaceInterest,
    ) -> BTreeMap<SessionId, NamespaceSubscription> {
        self.subscriptions
            .keys()
            .filter(|(prefix, _, interest)| {
                has_prefix(track_namespace, prefix) && shares(INTERESTS[*interest], wanted)
            })
            .map(|(prefix, session, interest)| {
                (
                    *session,
                    self.subscription(*session, prefix, *interest).unwrap(),
                )
            })
            .collect()
    }

    fn overlaps(
        &self,
        session: SessionId,
        prefix: &str,
        interest: usize,
        moving: Option<&str>,
    ) -> bool {
        self.subscriptions
            .keys()
            .any(|(held_prefix, held_session, held)| {
                *held_session == session
                    && (has_prefix(held_prefix, prefix) || has_prefix(prefix, held_prefix))
                    && shares(INTERESTS[*held], INTERESTS[interest])
                    && !(moving == Some(held_prefix.as_str()) && *held == interest)
            })
    }

    fn unpublish(
        &mut self,
        session: SessionId,
        request_id: Option<u64>,
        track_namespace: &str,
    ) -> PeerRemoval {
        let removed: Vec<_> = self
            .publishers(track_namespace)
            .filter(|(publisher, held)| {
                *publisher == session && request_id.is_none_or(|id| id == *held)
            })
            .collect();
        for (publisher, held) in &removed {
            self.publications
                .remove(&(track_namespace.to_string(), *publisher, *held));
        }
        match (
            removed.is_empty(),
            self.has_client_publisher(track_namespace),
        ) {
            (true, _) => PeerRemoval::NotRegistered,
            (false, true) => PeerRemoval::ClientsRemain,
            (false, false) => PeerRemoval::NoClientsRemain,
        }
    }

    fn withdraw(
        &mut self,
        session: SessionId,
        track_namespace: &str,
        subscriber: SessionPeer,
    ) -> Result<Delivery, Skipped> {
        let refused = self
            .declined
            .contains_key(&(session, track_namespace.to_string()))
            && self.announces_to(subscriber, track_namespace);
        let announced = !refused && self.forget(session, track_namespace);
        if !announced && subscriber == SessionPeer::Client {
            return Err(Skipped::NotAnnounced);
        }
        Ok(Delivery::PublishNamespaceDone)
    }

    fn forget(&mut self, session: SessionId, track_namespace: &str) -> bool {
        let key = (session, track_namespace.to_string());
        self.declined.remove(&key);
        self.sent.remove(&key);
        self.announced.remove(&key)
    }

    fn announce(
        &mut self,
        session: SessionId,
        track_namespace: &str,
        wanted: bool,
    ) -> Result<AnnouncementId, Skipped> {
        if !wanted {
            return Err(Skipped::NotWanted);
        }
        let key = (session, track_namespace.to_string());
        if self.announced.contains(&key) {
            return Err(Skipped::AlreadyAnnounced);
        }
        let to_relay = self.covering(session, track_namespace).is_some()
            && peer_of(session) == SessionPeer::Relay;
        if self.declined.get(&key).is_some_and(|declined| {
            !self
                .publishers(track_namespace)
                .any(|(publisher, request_id)| {
                    self.numbers[&(track_namespace.to_string(), publisher, request_id)] > *declined
                        && (!to_relay || peer_of(publisher) == SessionPeer::Client)
                })
        }) {
            return Err(Skipped::Declined);
        }
        self.declined.remove(&key);
        let subscription = self.covering(session, track_namespace);
        let number = self.take_number();
        self.sent.insert(key.clone(), (number, subscription));
        self.announced.insert(key);
        Ok(AnnouncementId(number))
    }

    fn take_number(&mut self) -> u64 {
        let number = self.next_number;
        self.next_number += 1;
        number
    }

    fn covering(&self, session: SessionId, track_namespace: &str) -> Option<u64> {
        self.subscribers(track_namespace, NamespaceInterest::Namespaces)
            .get(&session)
            .map(|subscription| subscription.request_id)
    }

    fn decide(
        &mut self,
        session: SessionId,
        track_namespace: &str,
        kind: Kind,
    ) -> Result<Delivery, Skipped> {
        let subscriber = peer_of(session);
        match kind {
            Kind::Published => {
                let wanted = self.announces_to(subscriber, track_namespace);
                let announcement = self.announce(session, track_namespace, wanted)?;
                Ok(Delivery::SubscribedNamespace(announcement))
            }
            Kind::PublishedAfterDecline => {
                let wanted = self.announces_to(subscriber, track_namespace)
                    && self.covering(session, track_namespace).is_some();
                let announcement = self.announce(session, track_namespace, wanted)?;
                Ok(Delivery::SubscribedNamespace(announcement))
            }
            Kind::StillPublishedBy(publisher) => {
                let wanted = self
                    .publishers(track_namespace)
                    .any(|(held, _)| held == publisher);
                let announcement = self.announce(session, track_namespace, wanted)?;
                Ok(Delivery::SubscribedNamespace(announcement))
            }
            Kind::ToRelay => {
                let announcement = self.announce(session, track_namespace, true)?;
                Ok(Delivery::PublishNamespace(announcement))
            }
            Kind::PublisherWithdrew(publisher) => {
                let others: Vec<SessionPeer> = self
                    .publishers(track_namespace)
                    .filter(|(held, _)| *held != publisher)
                    .map(|(held, _)| peer_of(held))
                    .collect();
                let wanted = match subscriber {
                    SessionPeer::Client => others.is_empty(),
                    SessionPeer::Relay => {
                        peer_of(publisher) == SessionPeer::Client
                            && !others.contains(&SessionPeer::Client)
                    }
                };
                if !wanted {
                    return Err(Skipped::NotWanted);
                }
                self.withdraw(session, track_namespace, subscriber)
            }
            Kind::Unpublished => {
                if self.announces_to(SessionPeer::Client, track_namespace) {
                    return Err(Skipped::NotWanted);
                }
                self.withdraw(session, track_namespace, SessionPeer::Client)
            }
            Kind::WithdrawnFromRelay => self.withdraw(session, track_namespace, SessionPeer::Relay),
        }
    }

    fn apply(&mut self, operation: &Operation) -> Output {
        match operation {
            Operation::Publish {
                session,
                request_id,
                namespace,
            } => {
                let superseded = peer_of(*session) == SessionPeer::Relay
                    && self.superseded.contains(&(*session, *request_id));
                if !superseded {
                    let publication = (NAMESPACES[*namespace].to_string(), *session, *request_id);
                    let number = self.take_number();
                    self.numbers.insert(publication.clone(), number);
                    self.publications.insert(publication);
                }
                Output::Bool(!superseded)
            }
            Operation::WithdrawPublication {
                session,
                request_id,
                namespace,
            } => {
                let track_namespace = NAMESPACES[*namespace];
                let is_client = peer_of(*session) == SessionPeer::Client;
                if !is_client
                    && request_id.is_some_and(|id| self.superseded.remove(&(*session, id)))
                {
                    return Output::Withdrawal(Withdrawal::Ignored);
                }
                if !is_client
                    && let Some((prefixes, withdrawn)) = self.replacing.get_mut(session)
                    && prefixes
                        .iter()
                        .any(|prefix| has_prefix(track_namespace, prefix))
                {
                    withdrawn.push(track_namespace.to_string());
                    self.unpublish(*session, *request_id, track_namespace);
                    return Output::Withdrawal(Withdrawal::Deferred);
                }
                Output::Withdrawal(
                    match self.unpublish(*session, *request_id, track_namespace) {
                        PeerRemoval::NotRegistered if is_client => Withdrawal::NotPublished,
                        removal => Withdrawal::Withdrawn(removal),
                    },
                )
            }
            Operation::Subscribe {
                session,
                prefix,
                interest,
                forward,
                request_id,
            } => {
                let prefix = PREFIXES[*prefix];
                if self.overlaps(*session, prefix, *interest, None) {
                    return Output::Bool(false);
                }
                self.subscriptions.insert(
                    (prefix.to_string(), *session, *interest),
                    (*forward, *request_id),
                );
                Output::Bool(true)
            }
            Operation::MovePrefix {
                session,
                prefix,
                new_prefix,
                interest,
                request_id,
            } => {
                let (prefix, new_prefix) = (PREFIXES[*prefix], PREFIXES[*new_prefix]);
                let Some(subscription) = self.subscription(*session, prefix, *interest) else {
                    return Output::PrefixMove(PrefixMove::NotHeld);
                };
                if subscription.request_id != *request_id {
                    return Output::PrefixMove(PrefixMove::NotHeld);
                }
                if prefix == new_prefix {
                    return Output::PrefixMove(PrefixMove::Unchanged);
                }
                if self.overlaps(*session, new_prefix, *interest, Some(prefix)) {
                    return Output::PrefixMove(PrefixMove::Overlaps);
                }
                self.subscriptions.insert(
                    (new_prefix.to_string(), *session, *interest),
                    (subscription.forward, subscription.request_id),
                );
                Output::PrefixMove(PrefixMove::Added(subscription))
            }
            Operation::Unsubscribe {
                session,
                prefix,
                interest,
                request_id,
            } => {
                let prefix = PREFIXES[*prefix];
                let key = (prefix.to_string(), *session, *interest);
                let Some(subscription) = self.subscriptions.get(&key) else {
                    return Output::Unsubscribed(PeerRemoval::NotRegistered);
                };
                if request_id.is_some_and(|id| id != subscription.1) {
                    return Output::Unsubscribed(PeerRemoval::NotRegistered);
                }
                self.subscriptions.remove(&key);
                Output::Unsubscribed(if self.has_client_subscriber(prefix) {
                    PeerRemoval::ClientsRemain
                } else {
                    PeerRemoval::NoClientsRemain
                })
            }
            Operation::Decide {
                session,
                namespace,
                kind,
            } => Output::Decision(self.decide(*session, NAMESPACES[*namespace], *kind)),
            Operation::NotCovered { session, namespace } => {
                self.forget(*session, NAMESPACES[*namespace]);
                Output::None
            }
            Operation::Decline { session, namespace } => {
                let track_namespace = NAMESPACES[*namespace];
                let key = (*session, track_namespace.to_string());
                let mut next = None;
                if let Some(&(number, subscription)) = self.sent.get(&key) {
                    let covering = self.covering(*session, track_namespace);
                    self.forget(*session, track_namespace);
                    if covering.is_some() && covering == subscription {
                        self.declined.insert(key, number);
                    }
                    next = covering.map(|_| Announcement {
                        session_id: *session,
                        track_namespace: ns(track_namespace),
                        kind: AnnouncementKind::PublishedAfterDecline {
                            subscriber_peer: peer_of(*session),
                        },
                    });
                }
                Output::Declined(next)
            }
            Operation::ForgetAnnounced {
                session,
                prefix,
                kept,
            } => {
                let prefix = PREFIXES[*prefix];
                let kept = kept.map(|kept| PREFIXES[kept]);
                let keeps = |(held, track_namespace): &(SessionId, String)| {
                    *held != *session
                        || !has_prefix(track_namespace, prefix)
                        || kept.is_some_and(|kept| has_prefix(track_namespace, kept))
                };
                self.announced.retain(keeps);
                self.declined.retain(|key, _| keeps(key));
                self.sent.retain(|key, _| keeps(key));
                Output::None
            }
            Operation::Purge { prefix } => {
                let prefix = PREFIXES[*prefix];
                let purged: Vec<_> = self
                    .publications
                    .iter()
                    .filter(|(track_namespace, session, _)| {
                        has_prefix(track_namespace, prefix)
                            && !self.is_watched_by_client(track_namespace)
                            && peer_of(*session) == SessionPeer::Relay
                    })
                    .cloned()
                    .collect();
                for publication in purged {
                    self.publications.remove(&publication);
                }
                Output::None
            }
            Operation::RemoveSession { session } => {
                let peer = peer_of(*session);
                let published: BTreeSet<String> = self
                    .publications
                    .iter()
                    .filter(|(_, publisher, _)| publisher == session)
                    .map(|(track_namespace, _, _)| track_namespace.clone())
                    .collect();
                self.publications
                    .retain(|(_, publisher, _)| publisher != session);
                let publications = published
                    .into_iter()
                    .filter(|track_namespace| match peer {
                        SessionPeer::Client => !self.has_client_publisher(track_namespace),
                        SessionPeer::Relay => self.publishers(track_namespace).next().is_none(),
                    })
                    .map(|track_namespace| ns(&track_namespace))
                    .collect();
                let prefixes: BTreeSet<String> = self
                    .subscriptions
                    .keys()
                    .map(|(prefix, _, _)| prefix.clone())
                    .collect();
                let had_client: Vec<_> = prefixes
                    .into_iter()
                    .filter(|prefix| self.has_client_subscriber(prefix))
                    .collect();
                self.subscriptions
                    .retain(|(_, subscriber, _), _| subscriber != session);
                let client_prefixes = had_client
                    .into_iter()
                    .filter(|prefix| !self.has_client_subscriber(prefix))
                    .map(|prefix| ns(&prefix))
                    .collect();
                self.announced.retain(|(held, _)| held != session);
                self.declined.retain(|(held, _), _| held != session);
                self.sent.retain(|(held, _), _| held != session);
                self.relay_subscribed.retain(|(held, _)| held != session);
                self.superseded.retain(|(held, _)| held != session);
                self.replacing.remove(session);
                Output::Removed(RemovedNamespaces {
                    publications,
                    client_prefixes,
                })
            }
            Operation::SubscribeAtRelay { session, namespace } => {
                let track_namespace = NAMESPACES[*namespace];
                let held: Vec<String> = self
                    .relay_subscribed
                    .iter()
                    .filter(|(held, _)| held == session)
                    .map(|(_, held)| held.clone())
                    .collect();
                if held.iter().any(|held| has_prefix(track_namespace, held)) {
                    return Output::Replaced(None);
                }
                let replaced: Vec<String> = held
                    .into_iter()
                    .filter(|held| has_prefix(held, track_namespace))
                    .collect();
                for held in &replaced {
                    self.relay_subscribed.remove(&(*session, held.clone()));
                }
                self.relay_subscribed
                    .insert((*session, track_namespace.to_string()));
                if !replaced.is_empty() {
                    self.replacing
                        .insert(*session, (replaced.clone(), Vec::new()));
                }
                Output::Replaced(Some(replaced))
            }
            Operation::UnsubscribeAtRelay { session, namespace } => Output::Bool(
                self.relay_subscribed
                    .remove(&(*session, NAMESPACES[*namespace].to_string())),
            ),
            Operation::ReleaseRelaySubscriptions { session, prefix } => {
                let prefix = PREFIXES[*prefix];
                let released: Vec<String> = self
                    .relay_subscribed
                    .iter()
                    .filter(|(held, track_namespace)| {
                        held == session
                            && has_prefix(track_namespace, prefix)
                            && !self.is_watched_by_client(track_namespace)
                    })
                    .map(|(_, track_namespace)| track_namespace.clone())
                    .collect();
                for track_namespace in &released {
                    self.relay_subscribed
                        .remove(&(*session, track_namespace.clone()));
                }
                Output::Namespaces(released)
            }
            Operation::SupersedeUnder { session, prefix } => {
                let prefix = PREFIXES[*prefix];
                let superseded: Vec<_> = self
                    .publications
                    .iter()
                    .filter(|(track_namespace, publisher, _)| {
                        publisher == session && has_prefix(track_namespace, prefix)
                    })
                    .cloned()
                    .collect();
                for publication in &superseded {
                    self.publications.remove(publication);
                    self.superseded.insert((*session, publication.2));
                }
                Output::Namespaces(
                    superseded
                        .into_iter()
                        .map(|(track_namespace, _, _)| track_namespace)
                        .collect(),
                )
            }
            Operation::Supersede {
                session,
                request_ids,
            } => {
                self.superseded
                    .extend(request_ids.iter().map(|request_id| (*session, *request_id)));
                Output::None
            }
            Operation::FinishReplacement { session } => Output::Namespaces(
                self.replacing
                    .remove(session)
                    .map(|(_, withdrawn)| withdrawn)
                    .unwrap_or_default(),
            ),
            Operation::ReconcileRoute { route, registers } => {
                let (is_publisher, key) = route_key(*route);
                let wanted = if is_publisher {
                    self.has_client_publisher(key)
                } else {
                    self.has_client_subscriber(key)
                };
                let held_key = (is_publisher, key.to_string());
                let held = self.held_routes.contains(&held_key);
                if wanted == held {
                    return Output::Route(None);
                }
                if held {
                    self.held_routes.remove(&held_key);
                    return Output::Route(Some(RouteChange::Withdraw));
                }
                if *registers {
                    self.held_routes.insert(held_key);
                }
                Output::Route(Some(RouteChange::Register))
            }
        }
    }
}

fn apply(state: &mut NamespaceState, operation: &Operation) -> Output {
    match operation {
        Operation::Publish {
            session,
            request_id,
            namespace,
        } => Output::Bool(state.publish(
            UpstreamRequestKey::new(*session, *request_id),
            peer_of(*session),
            &ns(NAMESPACES[*namespace]),
        )),
        Operation::WithdrawPublication {
            session,
            request_id,
            namespace,
        } => Output::Withdrawal(state.withdraw_publication(
            *session,
            peer_of(*session),
            *request_id,
            &ns(NAMESPACES[*namespace]),
        )),
        Operation::Subscribe {
            session,
            prefix,
            interest,
            forward,
            request_id,
        } => Output::Bool(state.subscribe(
            *session,
            &ns(PREFIXES[*prefix]),
            NamespaceSubscription {
                interest: INTERESTS[*interest],
                peer: peer_of(*session),
                forward: *forward,
                request_id: *request_id,
            },
        )),
        Operation::MovePrefix {
            session,
            prefix,
            new_prefix,
            interest,
            request_id,
        } => Output::PrefixMove(state.add_moved_prefix(
            DownstreamRequestKey::new(*session, *request_id),
            &ns(PREFIXES[*prefix]),
            &ns(PREFIXES[*new_prefix]),
            INTERESTS[*interest],
        )),
        Operation::Unsubscribe {
            session,
            prefix,
            interest,
            request_id,
        } => Output::Unsubscribed(state.unsubscribe(
            *session,
            &ns(PREFIXES[*prefix]),
            INTERESTS[*interest],
            *request_id,
        )),
        Operation::Decide {
            session,
            namespace,
            kind,
        } => {
            let subscriber_peer = peer_of(*session);
            let kind = match *kind {
                Kind::Published => AnnouncementKind::Published { subscriber_peer },
                Kind::PublishedAfterDecline => {
                    AnnouncementKind::PublishedAfterDecline { subscriber_peer }
                }
                Kind::StillPublishedBy(publisher) => {
                    AnnouncementKind::StillPublishedBy { publisher }
                }
                Kind::ToRelay => AnnouncementKind::ToRelay,
                Kind::PublisherWithdrew(publisher) => AnnouncementKind::PublisherWithdrew {
                    subscriber_peer,
                    publisher,
                    publisher_is_client: peer_of(publisher) == SessionPeer::Client,
                },
                Kind::Unpublished => AnnouncementKind::Unpublished,
                Kind::WithdrawnFromRelay => AnnouncementKind::WithdrawnFromRelay,
            };
            Output::Decision(state.decide(&Announcement {
                session_id: *session,
                track_namespace: ns(NAMESPACES[*namespace]),
                kind,
            }))
        }
        Operation::NotCovered { session, namespace } => {
            state.forget_one(*session, &ns(NAMESPACES[*namespace]));
            Output::None
        }
        Operation::Decline { session, namespace } => {
            Output::Declined(super::cancel(state, *session, &ns(NAMESPACES[*namespace])))
        }
        Operation::ForgetAnnounced {
            session,
            prefix,
            kept,
        } => {
            let kept = kept.map(|kept| ns(PREFIXES[kept]));
            state.forget_announced(*session, &ns(PREFIXES[*prefix]), kept.as_ref());
            Output::None
        }
        Operation::Purge { prefix } => {
            state.purge_relay_publications(&ns(PREFIXES[*prefix]));
            Output::None
        }
        Operation::RemoveSession { session } => Output::Removed(state.remove_session(*session)),
        Operation::SubscribeAtRelay { session, namespace } => Output::Replaced(
            state
                .relay_subscriptions
                .insert(*session, &ns(NAMESPACES[*namespace]))
                .map(paths),
        ),
        Operation::UnsubscribeAtRelay { session, namespace } => Output::Bool(
            state
                .relay_subscriptions
                .remove(*session, &ns(NAMESPACES[*namespace])),
        ),
        Operation::ReleaseRelaySubscriptions { session, prefix } => Output::Namespaces(paths(
            state.release_relay_subscriptions_under(*session, &ns(PREFIXES[*prefix])),
        )),
        Operation::SupersedeUnder { session, prefix } => Output::Namespaces(paths(
            state.supersede_publications_under(*session, &ns(PREFIXES[*prefix])),
        )),
        Operation::Supersede {
            session,
            request_ids,
        } => {
            state
                .relay_subscriptions
                .supersede(*session, request_ids.iter().copied());
            Output::None
        }
        Operation::FinishReplacement { session } => Output::Namespaces(paths(
            state.relay_subscriptions.finish_replacement(*session),
        )),
        Operation::ReconcileRoute { route, registers } => {
            let route = namespace_route(*route);
            let change = state.route_change(&route);
            if let Some(change) = change
                && (change == RouteChange::Withdraw || *registers)
            {
                state.route_changed(&route, change);
            }
            Output::Route(change)
        }
    }
}

fn check(state: &NamespaceState, model: &Model) -> Result<(), TestCaseError> {
    let mut announced = BTreeSet::new();
    let mut sent = BTreeMap::new();
    let mut declined = BTreeMap::new();
    for (session, namespaces) in &state.announced {
        for (namespace, record) in namespaces {
            let key = (*session, ns_path(namespace));
            match record {
                Announced::Sent {
                    announcement,
                    subscription,
                } => {
                    announced.insert(key.clone());
                    sent.insert(key, (announcement.0, *subscription));
                }
                Announced::Declined(announcement) => {
                    declined.insert(key, announcement.0);
                }
            }
        }
    }
    prop_assert_eq!(&announced, &model.announced);
    prop_assert_eq!(&declined, &model.declined);
    prop_assert_eq!(&sent, &model.sent);
    let held_routes: BTreeSet<(bool, String)> = state
        .held_routes
        .iter()
        .map(|route| match route {
            NamespaceRoute::Publisher(track_namespace) => (true, ns_path(track_namespace)),
            NamespaceRoute::Subscriber(prefix) => (false, ns_path(prefix)),
        })
        .collect();
    prop_assert_eq!(&held_routes, &model.held_routes);
    for track_namespace in NAMESPACES {
        prop_assert_eq!(
            state.has_client_publisher(&ns(track_namespace)),
            model.has_client_publisher(track_namespace)
        );
        for peer in [SessionPeer::Client, SessionPeer::Relay] {
            prop_assert_eq!(
                state.announces_to(peer, &ns(track_namespace)),
                model.announces_to(peer, track_namespace)
            );
        }
        prop_assert_eq!(
            state.client_publishers_of(&ns(track_namespace)),
            model.client_publishers_of(track_namespace)
        );
        prop_assert_eq!(
            state.is_watched_by_client(&ns(track_namespace)),
            model.is_watched_by_client(track_namespace)
        );
        for wanted in [NamespaceInterest::Namespaces, NamespaceInterest::Tracks] {
            prop_assert_eq!(
                state.subscribers(&ns(track_namespace), wanted),
                model.subscribers(track_namespace, wanted)
            );
        }
        let wanted = NamespaceInterest::NamespacesAndTracks;
        prop_assert_eq!(
            state
                .subscribers(&ns(track_namespace), wanted)
                .into_keys()
                .collect::<Vec<_>>(),
            model
                .subscribers(track_namespace, wanted)
                .into_keys()
                .collect::<Vec<_>>()
        );
    }
    for prefix in PREFIXES {
        prop_assert_eq!(
            paths(state.published_under(&ns(prefix))),
            model.published_under(prefix)
        );
        prop_assert_eq!(
            state.has_client_subscriber(&ns(prefix)),
            model.has_client_subscriber(prefix)
        );
        let relays: BTreeSet<SessionId> = model
            .relay_subscribed
            .iter()
            .filter(|(_, track_namespace)| has_prefix(track_namespace, prefix))
            .map(|(session, _)| *session)
            .collect();
        prop_assert_eq!(
            state.relay_subscriptions.sessions_under_prefix(&ns(prefix)),
            relays
        );
        for session in SESSIONS {
            for (index, &interest) in INTERESTS.iter().enumerate() {
                prop_assert_eq!(
                    state.subscription(session, &ns(prefix), interest),
                    model.subscription(session, prefix, index)
                );
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn the_namespace_state_matches_a_model_over_any_transition_sequence(
        operations in vec(operation(), 1..80)
    ) {
        // Arrange
        let mut state = NamespaceState::default();
        let mut model = Model::default();

        for operation in &operations {
            // Act
            let output = apply(&mut state, operation);

            // Assert
            prop_assert_eq!(output, model.apply(operation), "after {:?}", operation);
            check(&state, &model)?;
        }

        // Act
        for session in SESSIONS {
            apply(&mut state, &Operation::RemoveSession { session });
        }
        for route in 0..ROUTES {
            apply(&mut state, &Operation::ReconcileRoute { route, registers: true });
        }

        // Assert: every entry belongs to a session or to a route clients want
        prop_assert!(state.is_empty());
    }
}
