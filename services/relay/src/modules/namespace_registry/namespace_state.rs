use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use moqt::{namespace::NamespaceInterest, subscribe::RangeFilters};

use crate::modules::{
    domain::{
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::{TrackNamespace, TrackNamespacePrefix},
    },
    namespace_registry::{
        announcement::{Announcement, AnnouncementId, AnnouncementKind, Delivery, Skipped},
        relay_subscriptions::RelaySubscriptions,
        routes::{NamespaceRoute, RouteChange},
    },
};

type NamespacePublication = (SessionId, u64);

type NamespacePublishers = BTreeMap<NamespacePublication, Publication>;

#[derive(Debug)]
struct Publication {
    peer: SessionPeer,
    /// From the counter that also numbers announcements: an announcement was
    /// decided for the publications numbered below it. Publishing again gives
    /// a new number.
    number: u64,
}

/// What the relay keeps about a namespace it announced to a session.
#[derive(Debug)]
enum Announced {
    /// The session is owed a PUBLISH_NAMESPACE_DONE. `subscription` is the
    /// Request ID of its subscription that covered the namespace when the
    /// announcement was decided.
    Sent {
        announcement: AnnouncementId,
        subscription: Option<u64>,
    },
    /// The session refused or cancelled this announcement: only a publication
    /// made after it is announced (draft-14 §6.2).
    Declined(AnnouncementId),
}

/// The subscriptions to one prefix, one per session and interest: a draft-18
/// session holds its SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS apart.
type PrefixSubscriptions = HashMap<(SessionId, NamespaceInterest), NamespaceSubscription>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NamespaceSubscription {
    pub(crate) interest: NamespaceInterest,
    pub(crate) peer: SessionPeer,
    pub(crate) forward: bool,
    /// The Range Filters of a draft-23 SUBSCRIBE_TRACKS (§3.6.1): the Track
    /// Property filters pick the tracks to PUBLISH and the object filters are
    /// those the subscriptions start with.
    pub(crate) range_filters: Arc<RangeFilters>,
    /// The Request ID of the SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS that made
    /// the subscription.
    pub(crate) request_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerRemoval {
    NotRegistered,
    ClientsRemain,
    NoClientsRemain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Withdrawal {
    Ignored,
    Deferred,
    NotPublished,
    Withdrawn(PeerRemoval),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrefixMove {
    NotHeld,
    Unchanged,
    Overlaps,
    Added(NamespaceSubscription),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RemovedNamespaces {
    pub(crate) publications: Vec<TrackNamespace>,
    pub(crate) client_prefixes: Vec<TrackNamespacePrefix>,
}

#[derive(Default)]
pub(crate) struct NamespaceState {
    publications: BTreeMap<TrackNamespace, NamespacePublishers>,
    subscriptions: BTreeMap<TrackNamespacePrefix, PrefixSubscriptions>,
    announced: HashMap<SessionId, BTreeMap<TrackNamespace, Announced>>,
    /// The number the next publication or announcement takes.
    next_number: u64,
    pub(crate) relay_subscriptions: RelaySubscriptions,
    held_routes: HashSet<NamespaceRoute>,
}

fn has_client(publishers: &NamespacePublishers) -> bool {
    publishers
        .values()
        .any(|publication| publication.peer == SessionPeer::Client)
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

fn covers(interest: NamespaceInterest, wanted: NamespaceInterest) -> bool {
    (wanted.includes_namespaces() && interest.includes_namespaces())
        || (wanted.includes_tracks() && interest.includes_tracks())
}

fn remove_session_publications(
    publishers: &mut NamespacePublishers,
    session_id: SessionId,
) -> Option<SessionPeer> {
    let mut removed = None;
    publishers.retain(|&(publisher_session_id, _), publication| {
        if publisher_session_id != session_id {
            return true;
        }
        removed = Some(publication.peer);
        false
    });
    removed
}

impl NamespaceState {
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
        let number = self.next_number();
        self.publications
            .entry(track_namespace.clone())
            .or_default()
            .insert((session_id, request_id), Publication { peer, number });
        true
    }

    /// Applies a PUBLISH_NAMESPACE_DONE of the session's request `request_id`,
    /// or of all its publications of the namespace when `request_id` is `None`
    /// (draft-14).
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

    #[cfg(test)]
    pub(crate) fn publications(&self) -> Vec<(TrackNamespace, SessionId, u64)> {
        self.publications
            .iter()
            .flat_map(|(track_namespace, publishers)| {
                publishers.keys().map(|&(session_id, request_id)| {
                    (track_namespace.clone(), session_id, request_id)
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn announced(&self, session_id: SessionId) -> BTreeSet<TrackNamespace> {
        self.announced
            .get(&session_id)
            .map(|announced| {
                announced
                    .iter()
                    .filter(|(_, record)| matches!(record, Announced::Sent { .. }))
                    .map(|(track_namespace, _)| track_namespace.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn any_session_announced(&self, track_namespace: &TrackNamespace) -> bool {
        self.announced
            .values()
            .any(|announced| matches!(announced.get(track_namespace), Some(Announced::Sent { .. })))
    }

    pub(crate) fn has_client_publisher(&self, track_namespace: &TrackNamespace) -> bool {
        self.publications
            .get(track_namespace)
            .is_some_and(has_client)
    }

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

    fn other_publisher(
        &self,
        track_namespace: &TrackNamespace,
        session_id: SessionId,
    ) -> Option<SessionPeer> {
        let publishers = self.publications.get(track_namespace)?;
        let mut others = publishers
            .iter()
            .filter(|(publication, _)| publication.0 != session_id)
            .map(|(_, publication)| publication.peer);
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
        track_namespace
            .prefixes()
            .filter_map(|published| self.publications.get(&published))
            .flat_map(|publishers| {
                publishers
                    .iter()
                    .filter(|(_, publication)| publication.peer == SessionPeer::Client)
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

    pub(crate) fn is_watched_by_client(&self, track_namespace: &TrackNamespace) -> bool {
        is_watched_by_client(&self.subscriptions, track_namespace)
    }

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
            publishers.retain(|&(relay_session_id, request_id), publication| {
                if publication.peer != SessionPeer::Relay {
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
        request_id: u64,
    ) -> PrefixMove {
        let Some(subscription) = self
            .subscription(session_id, track_namespace_prefix, interest)
            .filter(|subscription| subscription.request_id == request_id)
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
        self.add_subscription(session_id, new_track_namespace_prefix, subscription.clone());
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
            (prefix.starts_with(track_namespace_prefix)
                || track_namespace_prefix.starts_with(prefix))
                && subscriptions.keys().any(|&(subscriber, held)| {
                    let is_moving = moving == Some(prefix) && held == interest;
                    subscriber == session_id && covers(held, interest) && !is_moving
                })
        })
    }

    /// The session's current subscription that covers `track_namespace` and
    /// wants tracks (draft-18 §6.1), with its Forward State.
    pub(crate) fn track_subscription(
        &self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Option<NamespaceSubscription> {
        self.subscriptions
            .iter()
            .filter(|(prefix, _)| track_namespace.starts_with(prefix))
            .flat_map(|(_, subscriptions)| subscriptions.iter())
            .find(|((subscriber, interest), _)| {
                *subscriber == session_id && interest.includes_tracks()
            })
            .map(|(_, subscription)| subscription.clone())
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
            .cloned()
    }

    pub(crate) fn has_client_subscriber(&self, track_namespace_prefix: &TrackNamespace) -> bool {
        self.subscriptions
            .get(track_namespace_prefix)
            .is_some_and(has_client_subscription)
    }

    /// Removes the subscription of `request_id`, or of whichever matches the
    /// prefix and interest when `request_id` is `None` (draft-14). Returns
    /// `PeerRemoval::NotRegistered` when no matching subscription was held.
    pub(crate) fn unsubscribe(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        interest: NamespaceInterest,
        request_id: Option<u64>,
    ) -> PeerRemoval {
        let Some(subscriptions) = self.subscriptions.get_mut(track_namespace_prefix) else {
            return PeerRemoval::NotRegistered;
        };
        let key = (session_id, interest);
        let matches = subscriptions
            .get(&key)
            .is_some_and(|subscription| request_id.is_none_or(|id| subscription.request_id == id));
        if !matches {
            return PeerRemoval::NotRegistered;
        }
        subscriptions.remove(&key);
        let removal = if has_client_subscription(subscriptions) {
            PeerRemoval::ClientsRemain
        } else {
            PeerRemoval::NoClientsRemain
        };
        if subscriptions.is_empty() {
            self.subscriptions.remove(track_namespace_prefix);
        }
        removal
    }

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
            .map(|((session_id, _), subscription)| (*session_id, subscription.clone()))
            .collect()
    }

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

    pub(crate) fn decide(&mut self, announcement: &Announcement) -> Result<Delivery, Skipped> {
        let Announcement {
            session_id,
            track_namespace,
            kind,
        } = announcement;
        match *kind {
            AnnouncementKind::Published { subscriber_peer } => {
                self.require(self.announces_to(subscriber_peer, track_namespace))?;
                let announcement = self.record_announced(*session_id, track_namespace)?;
                Ok(Delivery::SubscribedNamespace(announcement))
            }
            AnnouncementKind::PublishedAfterDecline { subscriber_peer } => {
                self.require(
                    self.announces_to(subscriber_peer, track_namespace)
                        && self
                            .covering_subscription(*session_id, track_namespace)
                            .is_some(),
                )?;
                let announcement = self.record_announced(*session_id, track_namespace)?;
                Ok(Delivery::SubscribedNamespace(announcement))
            }
            AnnouncementKind::StillPublishedBy { publisher } => {
                self.require(self.session_publishes(track_namespace, publisher))?;
                let announcement = self.record_announced(*session_id, track_namespace)?;
                Ok(Delivery::SubscribedNamespace(announcement))
            }
            AnnouncementKind::ToRelay => {
                let announcement = self.record_announced(*session_id, track_namespace)?;
                Ok(Delivery::PublishNamespace(announcement))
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
    ) -> Result<AnnouncementId, Skipped> {
        let covering = self.covering_subscription(session_id, track_namespace);
        // A relay is told of client publications only (split horizon), so a
        // newer relay one gives it nothing it has not refused.
        let to_relay = covering
            .as_ref()
            .is_some_and(|covering| covering.peer == SessionPeer::Relay);
        match self
            .announced
            .get(&session_id)
            .and_then(|announced| announced.get(track_namespace))
        {
            Some(Announced::Sent { .. }) => return Err(Skipped::AlreadyAnnounced),
            Some(Announced::Declined(declined))
                if !self
                    .publications
                    .get(track_namespace)
                    .into_iter()
                    .flat_map(BTreeMap::values)
                    .any(|publication| {
                        publication.number > declined.0
                            && (!to_relay || publication.peer == SessionPeer::Client)
                    }) =>
            {
                return Err(Skipped::Declined);
            }
            Some(Announced::Declined(_)) | None => {}
        }
        let subscription = covering.map(|covering| covering.request_id);
        let announcement = AnnouncementId(self.next_number());
        self.announced.entry(session_id).or_default().insert(
            track_namespace.clone(),
            Announced::Sent {
                announcement,
                subscription,
            },
        );
        Ok(announcement)
    }

    fn next_number(&mut self) -> u64 {
        let number = self.next_number;
        self.next_number += 1;
        number
    }

    fn covering_subscription(
        &self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Option<NamespaceSubscription> {
        self.subscribers(track_namespace, NamespaceInterest::Namespaces)
            .remove(&session_id)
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

    /// Forgets what was announced of the namespace: it was withdrawn, or no
    /// subscription covers it. Returns whether a PUBLISH_NAMESPACE_DONE was
    /// owed.
    pub(crate) fn forget_one(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> bool {
        let Some(announced) = self.announced.get_mut(&session_id) else {
            return false;
        };
        let removed = matches!(
            announced.remove(track_namespace),
            Some(Announced::Sent { .. })
        );
        if announced.is_empty() {
            self.announced.remove(&session_id);
        }
        removed
    }

    /// Records that the session refused `announcement`, unless a newer
    /// announcement of the namespace replaced it (draft-14 §6.2).
    pub(crate) fn decline_announcement(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
        announcement: AnnouncementId,
    ) -> Option<Announcement> {
        let is_current = matches!(
            self.announced
                .get(&session_id)
                .and_then(|announced| announced.get(track_namespace)),
            Some(Announced::Sent { announcement: current, .. }) if *current == announcement
        );
        if !is_current {
            return None;
        }
        self.decline(session_id, track_namespace)
    }

    /// Records that the session refused or cancelled the namespace: it is
    /// owed no PUBLISH_NAMESPACE_DONE (draft-14 §6.2), and the publications
    /// its announcement was decided for are not announced to it again. Unless
    /// the subscription that covered the namespace then still does, the record
    /// is forgotten, so a new subscription is told of it.
    ///
    /// Returns the announcement to deliver next, if a subscription covers the
    /// namespace: what was published or subscribed to while the declined one
    /// stood was skipped as already announced. `decide` sends it only when
    /// something new is left to tell.
    pub(crate) fn decline(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Option<Announcement> {
        let covering = self.covering_subscription(session_id, track_namespace);
        let record = self
            .announced
            .get_mut(&session_id)
            .and_then(|announced| announced.get_mut(track_namespace))?;
        let Announced::Sent {
            announcement,
            subscription,
        } = *record
        else {
            return None;
        };
        if covering
            .as_ref()
            .is_some_and(|covering| Some(covering.request_id) == subscription)
        {
            *record = Announced::Declined(announcement);
        } else {
            self.forget_one(session_id, track_namespace);
        }
        covering.map(|covering| Announcement {
            session_id,
            track_namespace: track_namespace.clone(),
            kind: AnnouncementKind::PublishedAfterDecline {
                subscriber_peer: covering.peer,
            },
        })
    }

    pub(crate) fn forget_announced(
        &mut self,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        kept_prefix: Option<&TrackNamespace>,
    ) {
        let Some(announced) = self.announced.get_mut(&session_id) else {
            return;
        };
        announced.retain(|track_namespace, _| {
            !track_namespace.starts_with(track_namespace_prefix)
                || kept_prefix.is_some_and(|kept| track_namespace.starts_with(kept))
        });
        if announced.is_empty() {
            self.announced.remove(&session_id);
        }
    }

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

    /// Ends the relay subscription covering a namespace the relay session
    /// withdrew once the subscribed namespace itself was withdrawn and the
    /// session publishes nothing under it; returns the subscribed namespace.
    pub(crate) fn release_relay_subscription_after_withdrawal(
        &mut self,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) -> Option<TrackNamespace> {
        let subscribed = self
            .relay_subscriptions
            .withdrawn_covering(session_id, track_namespace)?;
        let still_publishes = self.publications.iter().any(|(published, publishers)| {
            published.starts_with(&subscribed)
                && publishers
                    .keys()
                    .any(|(publisher, _)| *publisher == session_id)
        });
        if still_publishes {
            return None;
        }
        self.relay_subscriptions.remove(session_id, &subscribed);
        Some(subscribed)
    }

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

    #[cfg(test)]
    pub(crate) fn holds_route(&self, route: &NamespaceRoute) -> bool {
        self.held_routes.contains(route)
    }

    pub(crate) fn route_changed(&mut self, route: &NamespaceRoute, change: RouteChange) {
        match change {
            RouteChange::Register => self.held_routes.insert(route.clone()),
            RouteChange::Withdraw => self.held_routes.remove(route),
        };
    }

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
