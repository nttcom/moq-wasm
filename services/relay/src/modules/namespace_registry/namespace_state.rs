use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use moqt::namespace::NamespaceInterest;

use crate::modules::{
    domain::{
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::{
            TrackNamespace, TrackNamespacePrefix, namespace_and_prefixes,
            namespace_prefixes_overlap,
        },
    },
    namespace_registry::{
        announcement::{Announcement, AnnouncementKind, Delivery, Skipped},
        relay_subscriptions::RelaySubscriptions,
        routes::{NamespaceRoute, RouteChange, WatchedRoutes},
    },
};

/// One PUBLISH_NAMESPACE: the session that sent it and its Request ID.
/// A session's earlier PUBLISH_NAMESPACE of a namespace can be withdrawn
/// after its later one was accepted.
type NamespacePublication = (SessionId, u64);

/// A namespace's publications and the peer of each publisher. Client
/// publishers own the namespace's route.
type NamespacePublishers = BTreeMap<NamespacePublication, SessionPeer>;

/// The subscriptions to one prefix, one per session and interest: a draft-18
/// session holds its SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS apart. Client
/// subscriptions own the prefix's route.
type PrefixSubscriptions = HashMap<(SessionId, NamespaceInterest), NamespaceSubscription>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NamespaceSubscription {
    pub(crate) interest: NamespaceInterest,
    pub(crate) peer: SessionPeer,
    /// The Forward State of the PUBLISH messages it receives.
    pub(crate) forward: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerRemoval {
    /// Nothing changed.
    NotRegistered,
    ClientsRemain,
    NoClientsRemain,
}

/// What `NamespaceState::withdraw_publication` did with a
/// PUBLISH_NAMESPACE_DONE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Withdrawal {
    /// It ends a namespace subscription this relay replaced at another relay
    /// (`subscribe_namespace::end_replaced_subscriptions`); the wider
    /// subscription announces the namespace again.
    Ignored,
    /// The namespace came on a subscription being replaced, so whether clients
    /// lose it waits for the wider subscription's answer
    /// (`finish_replacement`).
    Deferred,
    /// A client withdrew a namespace it does not publish.
    NotPublished,
    Withdrawn(PeerRemoval),
}

/// What `NamespaceState::add_moved_prefix` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrefixMove {
    /// The session holds no such subscription.
    NotHeld,
    Unchanged,
    /// The new prefix overlaps another subscription of the session.
    Overlaps,
    /// The subscription now holds the new prefix too, until the old one is
    /// released.
    Added(NamespaceSubscription),
}

/// What a session's departure withdrew.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RemovedNamespaces {
    /// The namespaces whose announcements or routes may need withdrawal: a
    /// client's whose last client publisher left, a relay's whose last
    /// publisher left.
    pub(crate) publications: Vec<TrackNamespace>,
    /// The prefixes whose last client subscription was the session's.
    pub(crate) client_prefixes: Vec<TrackNamespacePrefix>,
}

/// The relay's namespace state: the namespaces each session publishes, the
/// namespace subscriptions each session holds, the namespaces announced to
/// each session, this relay's own namespace subscriptions at other relays,
/// and the namespace routes it holds in the route registry. Each method is one transition or query, so a caller that holds
/// `NamespaceRegistry::state` decides on all of it at once and sends after
/// releasing it.
#[derive(Default)]
pub(crate) struct NamespaceState {
    publications: BTreeMap<TrackNamespace, NamespacePublishers>,
    subscriptions: BTreeMap<TrackNamespacePrefix, PrefixSubscriptions>,
    /// Per session, the namespaces this relay sent PUBLISH_NAMESPACE for and
    /// has not withdrawn.
    announced: HashMap<SessionId, BTreeSet<TrackNamespace>>,
    relay_subscriptions: RelaySubscriptions,
    held_routes: HashSet<NamespaceRoute>,
    watched_routes: WatchedRoutes,
}

fn has_client(publishers: &NamespacePublishers) -> bool {
    publishers.values().any(|peer| *peer == SessionPeer::Client)
}

fn has_client_subscription(subscriptions: &PrefixSubscriptions) -> bool {
    subscriptions
        .values()
        .any(|subscription| subscription.peer == SessionPeer::Client)
}

fn is_watched_by_client(
    subscriptions: &BTreeMap<TrackNamespacePrefix, PrefixSubscriptions>,
    track_namespace: &TrackNamespace,
) -> bool {
    subscriptions.iter().any(|(prefix, subscriptions)| {
        track_namespace.starts_with(prefix) && has_client_subscription(subscriptions)
    })
}

/// Whether a subscription of `interest` receives any of what `wanted` asks for.
fn covers(interest: NamespaceInterest, wanted: NamespaceInterest) -> bool {
    (wanted.includes_namespaces() && interest.includes_namespaces())
        || (wanted.includes_tracks() && interest.includes_tracks())
}

/// Removes every publication of the session; returns its peer when it had one.
fn remove_session_publications(
    publishers: &mut NamespacePublishers,
    session_id: SessionId,
) -> Option<SessionPeer> {
    let mut removed = None;
    publishers.retain(|&(publisher_session_id, _), peer| {
        if publisher_session_id != session_id {
            return true;
        }
        removed = Some(*peer);
        false
    });
    removed
}

impl NamespaceState {
    /// Registers a PUBLISH_NAMESPACE, unless a relay sent it on a namespace
    /// subscription this relay replaced, which ended it before it was heard:
    /// the wider subscription announces the namespace again. Returns whether
    /// it registered it.
    pub(crate) fn publish(
        &mut self,
        session_id: SessionId,
        peer: SessionPeer,
        request_id: u64,
        track_namespace: &TrackNamespace,
    ) -> bool {
        if peer != SessionPeer::Client
            && self
                .relay_subscriptions
                .is_superseded(session_id, request_id)
        {
            return false;
        }
        self.publications
            .entry(track_namespace.clone())
            .or_default()
            .insert((session_id, request_id), peer);
        true
    }

    /// Applies a PUBLISH_NAMESPACE_DONE of the session's request `request_id`,
    /// or of all its publications of the namespace when `request_id` is
    /// `None` (draft-14). A relay may withdraw a namespace this relay never
    /// registered for it, so only a client's DONE requires its own
    /// publication.
    pub(crate) fn withdraw_publication(
        &mut self,
        session_id: SessionId,
        peer: SessionPeer,
        request_id: Option<u64>,
        track_namespace: &TrackNamespace,
    ) -> Withdrawal {
        let is_client = peer == SessionPeer::Client;
        if !is_client
            && request_id.is_some_and(|request_id| {
                self.relay_subscriptions
                    .take_superseded(session_id, request_id)
            })
        {
            return Withdrawal::Ignored;
        }
        if !is_client
            && self
                .relay_subscriptions
                .defer_withdrawal(session_id, track_namespace)
        {
            self.unpublish(session_id, request_id, track_namespace);
            return Withdrawal::Deferred;
        }
        match self.unpublish(session_id, request_id, track_namespace) {
            PeerRemoval::NotRegistered if is_client => Withdrawal::NotPublished,
            removal => Withdrawal::Withdrawn(removal),
        }
    }

    /// Removes the session's publication `request_id` of the namespace, or all
    /// of them when `None`. `NoClientsRemain` tells the caller it may withdraw
    /// the namespace's route.
    pub(crate) fn unpublish(
        &mut self,
        session_id: SessionId,
        request_id: Option<u64>,
        track_namespace: &TrackNamespace,
    ) -> PeerRemoval {
        let Some(publishers) = self.publications.get_mut(track_namespace) else {
            return PeerRemoval::NotRegistered;
        };
        let removed = match request_id {
            Some(request_id) => publishers.remove(&(session_id, request_id)).is_some(),
            None => remove_session_publications(publishers, session_id).is_some(),
        };
        let clients_remain = has_client(publishers);
        if publishers.is_empty() {
            self.publications.remove(track_namespace);
        }
        match (removed, clients_remain) {
            (false, _) => PeerRemoval::NotRegistered,
            (true, true) => PeerRemoval::ClientsRemain,
            (true, false) => PeerRemoval::NoClientsRemain,
        }
    }

    #[cfg(test)]
    pub(crate) fn has_publishers(&self, track_namespace: &TrackNamespace) -> bool {
        self.publications.contains_key(track_namespace)
    }

    /// Another relay is told only of namespaces a client publishes here
    /// (split horizon).
    pub(crate) fn has_client_publisher(&self, track_namespace: &TrackNamespace) -> bool {
        self.publications
            .get(track_namespace)
            .is_some_and(has_client)
    }

    /// A client subscriber is told of a namespace while anyone publishes it, a
    /// relay subscriber while a client does (split horizon).
    pub(crate) fn announces_to(
        &self,
        subscriber_peer: SessionPeer,
        track_namespace: &TrackNamespace,
    ) -> bool {
        match subscriber_peer {
            SessionPeer::Client => self.publications.contains_key(track_namespace),
            SessionPeer::Relay => self.has_client_publisher(track_namespace),
        }
    }

    /// `Client` when a session other than `session_id` publishes the
    /// namespace as a client, else `Relay` when one does as a relay.
    fn other_publisher(
        &self,
        track_namespace: &TrackNamespace,
        session_id: SessionId,
    ) -> Option<SessionPeer> {
        let publishers = self.publications.get(track_namespace)?;
        let mut others = publishers
            .iter()
            .filter(|(publication, _)| publication.0 != session_id)
            .map(|(_, peer)| *peer);
        let first = others.next()?;
        if first == SessionPeer::Client || others.any(|peer| peer == SessionPeer::Client) {
            return Some(SessionPeer::Client);
        }
        Some(SessionPeer::Relay)
    }

    pub(crate) fn session_publishes(
        &self,
        track_namespace: &TrackNamespace,
        session_id: SessionId,
    ) -> bool {
        self.publications
            .get(track_namespace)
            .is_some_and(|publishers| {
                publishers
                    .keys()
                    .any(|publication| publication.0 == session_id)
            })
    }

    /// The client sessions publishing `track_namespace` or a leading-field
    /// prefix of it (Namespace Prefix Matching, draft-18 §9.5, draft-14 §8.4).
    /// Publishing relays are found in the route registry instead.
    pub(crate) fn client_publishers_of(
        &self,
        track_namespace: &TrackNamespace,
    ) -> BTreeSet<SessionId> {
        namespace_and_prefixes(track_namespace)
            .filter_map(|published| self.publications.get(&published))
            .flat_map(|publishers| {
                publishers
                    .iter()
                    .filter(|(_, peer)| **peer == SessionPeer::Client)
                    .map(|(publication, _)| publication.0)
            })
            .collect()
    }

    pub(crate) fn published_under(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> Vec<TrackNamespace> {
        self.publications
            .keys()
            .filter(|track_namespace| track_namespace.starts_with(track_namespace_prefix))
            .cloned()
            .collect()
    }

    /// Whether a client's namespace subscription covers the namespace.
    pub(crate) fn is_watched_by_client(&self, track_namespace: &TrackNamespace) -> bool {
        is_watched_by_client(&self.subscriptions, track_namespace)
    }

    /// Drops relay-origin publications under the prefix once no client
    /// subscriber covers them anymore. Relay-learned namespaces are only
    /// withdrawn by a best-effort PUBLISH_NAMESPACE_DONE, which can be missed
    /// when the remote publisher and the local subscriber leave at the same
    /// time; purging here lets the next subscriber re-learn them from the
    /// route registry instead of a stale local copy.
    pub(crate) fn purge_relay_publications(&mut self, track_namespace_prefix: &TrackNamespace) {
        let purged: Vec<TrackNamespace> = self
            .published_under(track_namespace_prefix)
            .into_iter()
            .filter(|track_namespace| !self.is_watched_by_client(track_namespace))
            .collect();
        for track_namespace in purged {
            let Some(publishers) = self.publications.get_mut(&track_namespace) else {
                continue;
            };
            publishers.retain(|&(relay_session_id, request_id), peer| {
                if *peer != SessionPeer::Relay {
                    return true;
                }
                tracing::info!(
                    session_id = %relay_session_id,
                    request_id,
                    track_namespace = %track_namespace,
                    "purged relay-origin publish namespace"
                );
                false
            });
            if publishers.is_empty() {
                self.publications.remove(&track_namespace);
            }
        }
    }

    /// Registers a namespace subscription unless the session already holds
    /// one overlapping it (draft-14 §9.28, draft-18 §10.18 / §10.19). Returns
    /// whether it registered it.
    pub(crate) fn subscribe(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        subscription: NamespaceSubscription,
    ) -> bool {
        if self.overlaps(
            session_id,
            track_namespace_prefix,
            subscription.interest,
            None,
        ) {
            return false;
        }
        self.add_subscription(session_id, track_namespace_prefix, subscription);
        true
    }

    fn add_subscription(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        subscription: NamespaceSubscription,
    ) {
        self.subscriptions
            .entry(track_namespace_prefix.clone())
            .or_default()
            .insert((session_id, subscription.interest), subscription);
    }

    /// draft-18 §10.9.2: adds `new_track_namespace_prefix` to the session's
    /// subscription of `interest` to `track_namespace_prefix`, unless the new
    /// prefix overlaps another subscription of the session. The caller
    /// releases the prefix the update leaves with `unsubscribe`.
    pub(crate) fn add_moved_prefix(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        new_track_namespace_prefix: &TrackNamespace,
        interest: NamespaceInterest,
    ) -> PrefixMove {
        let Some(subscription) = self.subscription(session_id, track_namespace_prefix, interest)
        else {
            return PrefixMove::NotHeld;
        };
        if new_track_namespace_prefix == track_namespace_prefix {
            return PrefixMove::Unchanged;
        }
        if self.overlaps(
            session_id,
            new_track_namespace_prefix,
            interest,
            Some(track_namespace_prefix),
        ) {
            return PrefixMove::Overlaps;
        }
        self.add_subscription(session_id, new_track_namespace_prefix, subscription);
        PrefixMove::Added(subscription)
    }

    /// Whether `session_id` already holds a subscription overlapping this one:
    /// either prefix is a field-wise prefix of the other and both want
    /// namespaces or both want tracks. `moving` is the prefix of the session's
    /// subscription of `interest` that an update moves away from, which does
    /// not count (draft-18 §10.9.2).
    fn overlaps(
        &self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        interest: NamespaceInterest,
        moving: Option<&TrackNamespace>,
    ) -> bool {
        self.subscriptions.iter().any(|(prefix, subscriptions)| {
            namespace_prefixes_overlap(prefix, track_namespace_prefix)
                && subscriptions.keys().any(|&(subscriber, held)| {
                    let is_moving = moving == Some(prefix) && held == interest;
                    subscriber == session_id && covers(held, interest) && !is_moving
                })
        })
    }

    pub(crate) fn subscription(
        &self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        interest: NamespaceInterest,
    ) -> Option<NamespaceSubscription> {
        self.subscriptions
            .get(track_namespace_prefix)?
            .get(&(session_id, interest))
            .copied()
    }

    /// Whether a client subscribes to exactly this prefix; such a client owns
    /// the prefix's route.
    pub(crate) fn has_client_subscriber(&self, track_namespace_prefix: &TrackNamespace) -> bool {
        self.subscriptions
            .get(track_namespace_prefix)
            .is_some_and(has_client_subscription)
    }

    /// Returns true when no client subscriber remains for the prefix, i.e. the
    /// caller may withdraw the prefix's route.
    pub(crate) fn unsubscribe(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        interest: NamespaceInterest,
    ) -> bool {
        let Some(subscriptions) = self.subscriptions.get_mut(track_namespace_prefix) else {
            return true;
        };
        subscriptions.remove(&(session_id, interest));
        let no_clients_remain = !has_client_subscription(subscriptions);
        if subscriptions.is_empty() {
            self.subscriptions.remove(track_namespace_prefix);
        }
        no_clients_remain
    }

    /// The sessions with a subscription to a prefix of `track_namespace` that
    /// asks for what `wanted` does, each with that subscription. A session has
    /// at most one of them, since overlapping ones are refused.
    pub(crate) fn subscribers(
        &self,
        track_namespace: &TrackNamespace,
        wanted: NamespaceInterest,
    ) -> BTreeMap<SessionId, NamespaceSubscription> {
        self.subscriptions
            .iter()
            .filter(|(prefix, _)| track_namespace.starts_with(prefix))
            .flat_map(|(_, subscriptions)| subscriptions.iter())
            .filter(|((_, interest), _)| covers(*interest, wanted))
            .map(|((session_id, _), subscription)| (*session_id, *subscription))
            .collect()
    }

    /// The PUBLISH_NAMESPACEs a new publication may owe its namespace
    /// subscribers. A namespace another relay announced reaches client
    /// subscribers only (split horizon).
    pub(crate) fn announcements_of(
        &self,
        track_namespace: &TrackNamespace,
        publisher_peer: SessionPeer,
    ) -> Vec<Announcement> {
        self.subscribers(track_namespace, NamespaceInterest::Namespaces)
            .into_iter()
            .filter(|(_, subscription)| {
                publisher_peer == SessionPeer::Client || subscription.peer == SessionPeer::Client
            })
            .map(|(session_id, subscription)| Announcement {
                session_id,
                track_namespace: track_namespace.clone(),
                kind: AnnouncementKind::Published {
                    subscriber_peer: subscription.peer,
                },
            })
            .collect()
    }

    /// The PUBLISH_NAMESPACE_DONEs owed to the namespace subscribers once the
    /// publisher session withdrew it, as if none of the session's publications
    /// of it remained. The publisher session is one of them when it
    /// subscribes to the namespace, since its own namespace was announced to
    /// it (draft-14 §9.28, draft-18 §10.18).
    pub(crate) fn withdrawals_of(
        &self,
        track_namespace: &TrackNamespace,
        publisher: SessionId,
        publisher_is_client: bool,
    ) -> Vec<Announcement> {
        self.subscribers(track_namespace, NamespaceInterest::Namespaces)
            .into_iter()
            .map(|(session_id, subscription)| Announcement {
                session_id,
                track_namespace: track_namespace.clone(),
                kind: AnnouncementKind::PublisherWithdrew {
                    subscriber_peer: subscription.peer,
                    publisher,
                    publisher_is_client,
                },
            })
            .collect()
    }

    /// Decides the announcement now and records what it sends, so the next
    /// one on the session sees it. Call on the session's turn
    /// (`NamespaceRegistry::deliver`).
    pub(crate) fn decide(&mut self, announcement: &Announcement) -> Result<Delivery, Skipped> {
        let Announcement {
            session_id,
            track_namespace,
            kind,
        } = announcement;
        match *kind {
            AnnouncementKind::Published { subscriber_peer } => {
                self.require(self.announces_to(subscriber_peer, track_namespace))?;
                self.record_announced(*session_id, track_namespace)?;
                Ok(Delivery::SubscribedNamespace)
            }
            AnnouncementKind::StillPublishedBy { publisher } => {
                self.require(self.session_publishes(track_namespace, publisher))?;
                self.record_announced(*session_id, track_namespace)?;
                Ok(Delivery::SubscribedNamespace)
            }
            AnnouncementKind::ToRelay => {
                self.record_announced(*session_id, track_namespace)?;
                Ok(Delivery::PublishNamespace)
            }
            AnnouncementKind::PublisherWithdrew {
                subscriber_peer,
                publisher,
                publisher_is_client,
            } => {
                let other_publisher = self.other_publisher(track_namespace, publisher);
                self.require(match subscriber_peer {
                    SessionPeer::Client => other_publisher.is_none(),
                    SessionPeer::Relay => {
                        publisher_is_client && other_publisher != Some(SessionPeer::Client)
                    }
                })?;
                self.record_withdrawn(*session_id, subscriber_peer, track_namespace)
            }
            AnnouncementKind::Unpublished => {
                self.require(!self.announces_to(SessionPeer::Client, track_namespace))?;
                self.record_withdrawn(*session_id, SessionPeer::Client, track_namespace)
            }
            AnnouncementKind::WithdrawnFromRelay => {
                self.record_withdrawn(*session_id, SessionPeer::Relay, track_namespace)
            }
        }
    }

    fn require(&self, wanted: bool) -> Result<(), Skipped> {
        if wanted {
            Ok(())
        } else {
            Err(Skipped::NotWanted)
        }
    }

    fn record_announced(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Result<(), Skipped> {
        let newly = self
            .announced
            .entry(session_id)
            .or_default()
            .insert(track_namespace.clone());
        if newly {
            Ok(())
        } else {
            Err(Skipped::AlreadyAnnounced)
        }
    }

    fn record_withdrawn(
        &mut self,
        session_id: SessionId,
        subscriber_peer: SessionPeer,
        track_namespace: &TrackNamespace,
    ) -> Result<Delivery, Skipped> {
        let announced = self.forget_one(session_id, track_namespace);
        if !announced && subscriber_peer == SessionPeer::Client {
            return Err(Skipped::NotAnnounced);
        }
        Ok(Delivery::PublishNamespaceDone)
    }

    fn forget_one(&mut self, session_id: SessionId, track_namespace: &TrackNamespace) -> bool {
        let Some(announced) = self.announced.get_mut(&session_id) else {
            return false;
        };
        let removed = announced.remove(track_namespace);
        if announced.is_empty() {
            self.announced.remove(&session_id);
        }
        removed
    }

    /// For a `Delivery::SubscribedNamespace` moqt did not send because no
    /// namespace subscription of the session covers the namespace.
    pub(crate) fn not_covered(&mut self, session_id: SessionId, track_namespace: &TrackNamespace) {
        self.forget_one(session_id, track_namespace);
    }

    /// Call after UNSUBSCRIBE_NAMESPACE, after a refused SUBSCRIBE_NAMESPACE
    /// once its error is sent (until then moqt holds the namespaces announced
    /// on it), or after a prefix update with the prefix it moved away from and
    /// `kept_prefix` the one it moved to; otherwise a later
    /// SUBSCRIBE_NAMESPACE for the prefix gets no PUBLISH_NAMESPACE for these
    /// namespaces.
    pub(crate) fn forget_announced(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        kept_prefix: Option<&TrackNamespace>,
    ) {
        let Some(announced) = self.announced.get_mut(&session_id) else {
            return;
        };
        announced.retain(|track_namespace| {
            !track_namespace.starts_with(track_namespace_prefix)
                || kept_prefix.is_some_and(|kept| track_namespace.starts_with(kept))
        });
        if announced.is_empty() {
            self.announced.remove(&session_id);
        }
    }

    /// Forgets the session, which left the session repository.
    pub(crate) fn remove_session(&mut self, session_id: SessionId) -> RemovedNamespaces {
        let mut removed = RemovedNamespaces::default();
        self.publications.retain(|track_namespace, publishers| {
            let withdrawn = match remove_session_publications(publishers, session_id) {
                Some(SessionPeer::Client) => !has_client(publishers),
                Some(SessionPeer::Relay) => publishers.is_empty(),
                None => false,
            };
            if withdrawn {
                removed.publications.push(track_namespace.clone());
            }
            !publishers.is_empty()
        });
        self.subscriptions.retain(|prefix, subscriptions| {
            let had_client = has_client_subscription(subscriptions);
            subscriptions.retain(|(subscriber, _), _| *subscriber != session_id);
            if had_client && !has_client_subscription(subscriptions) {
                removed.client_prefixes.push(prefix.clone());
            }
            !subscriptions.is_empty()
        });
        self.announced.remove(&session_id);
        self.relay_subscriptions.forget_session(session_id);
        removed
    }

    /// Holds the namespace for the relay session and returns the narrower
    /// subscriptions of the session it replaces, which the caller ends before
    /// subscribing it: draft-18 §10.18 refuses an overlapping one. Returns
    /// `None` when a subscription of the session already covers it. Call under
    /// `NamespaceRegistry::lock_relay_session`, and `finish_replacement` after
    /// the answer when some were replaced.
    pub(crate) fn subscribe_at_relay(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Option<Vec<TrackNamespace>> {
        self.relay_subscriptions.insert(session_id, track_namespace)
    }

    /// Returns whether the relay session held the subscription.
    pub(crate) fn unsubscribe_at_relay(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> bool {
        self.relay_subscriptions.remove(session_id, track_namespace)
    }

    pub(crate) fn relays_subscribed_under(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> BTreeSet<SessionId> {
        self.relay_subscriptions
            .sessions_under_prefix(track_namespace_prefix)
    }

    /// Removes and returns the relay session's subscriptions under the prefix
    /// that no client's namespace subscription covers anymore.
    pub(crate) fn release_relay_subscriptions_under(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
    ) -> Vec<TrackNamespace> {
        let subscriptions = &self.subscriptions;
        self.relay_subscriptions.remove_under_prefix(
            session_id,
            track_namespace_prefix,
            |track_namespace| is_watched_by_client(subscriptions, track_namespace),
        )
    }

    /// Removes the relay session's publications under a subscription it
    /// replaces and returns their namespaces; those PUBLISH_NAMESPACEs and
    /// their PUBLISH_NAMESPACE_DONEs are ignored from now on. Call before
    /// ending the replaced subscription.
    pub(crate) fn supersede_publications_under(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
    ) -> Vec<TrackNamespace> {
        let mut withdrawn = Vec::new();
        let mut request_ids = Vec::new();
        for (track_namespace, publishers) in &mut self.publications {
            if !track_namespace.starts_with(track_namespace_prefix) {
                continue;
            }
            publishers.retain(|&(publisher, request_id), _| {
                if publisher != session_id {
                    return true;
                }
                withdrawn.push(track_namespace.clone());
                request_ids.push(request_id);
                false
            });
        }
        self.publications
            .retain(|_, publishers| !publishers.is_empty());
        self.relay_subscriptions.supersede(session_id, request_ids);
        withdrawn
    }

    /// `supersede_publications_under` for the PUBLISH_NAMESPACEs an
    /// UNSUBSCRIBE_NAMESPACE ended, heard of yet or not.
    pub(crate) fn supersede(
        &mut self,
        session_id: SessionId,
        request_ids: impl IntoIterator<Item = u64>,
    ) {
        self.relay_subscriptions.supersede(session_id, request_ids);
    }

    /// Ends the relay session's replacement and returns the namespaces whose
    /// withdrawal `withdraw_publication` deferred.
    pub(crate) fn finish_replacement(&mut self, session_id: SessionId) -> Vec<TrackNamespace> {
        self.relay_subscriptions.finish_replacement(session_id)
    }

    /// What brings the route in the route registry to what clients want.
    /// Call on the route's turn (`NamespaceRegistry::lock_route`), and
    /// `route_changed` once the route registry took the change.
    pub(crate) fn route_change(&self, route: &NamespaceRoute) -> Option<RouteChange> {
        let wanted = match route {
            NamespaceRoute::Publisher(track_namespace) => {
                self.has_client_publisher(track_namespace)
            }
            NamespaceRoute::Subscriber(track_namespace_prefix) => {
                self.has_client_subscriber(track_namespace_prefix)
            }
        };
        RouteChange::needed(wanted, self.held_routes.contains(route))
    }

    pub(crate) fn route_changed(&mut self, route: &NamespaceRoute, change: RouteChange) {
        match change {
            RouteChange::Register => self.held_routes.insert(route.clone()),
            RouteChange::Withdraw => self.held_routes.remove(route),
        };
    }

    /// Marks the namespace watched by a client; returns whether its route is
    /// to be registered, since it was not watched yet.
    pub(crate) fn watch_route(&mut self, track_namespace: &TrackNamespace) -> bool {
        self.watched_routes.watch(track_namespace)
    }

    /// Forgets a watched namespace whose route failed to register.
    pub(crate) fn forget_watched_route(&mut self, track_namespace: &TrackNamespace) {
        self.watched_routes.forget(track_namespace);
    }

    /// One pass over the namespaces clients watch: returns and forgets those
    /// whose routes no client wanted at this pass or the one before.
    pub(crate) fn pass_watched_routes(
        &mut self,
        watched: &HashSet<TrackNamespace>,
    ) -> Vec<TrackNamespace> {
        self.watched_routes.pass(watched)
    }

    /// Whether no session left anything behind. Watched-namespace routes
    /// outlive their watchers until two passes find nobody watching them.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.publications.is_empty()
            && self.subscriptions.is_empty()
            && self.announced.is_empty()
            && self.relay_subscriptions.is_empty()
            && self.held_routes.is_empty()
    }
}

#[cfg(test)]
mod tests;
