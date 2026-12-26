use crate::modules::domain::{
    session_id::SessionId, session_peer::SessionPeer, track_key::TrackNamespace,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Announcement {
    pub(crate) session_id: SessionId,
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) kind: AnnouncementKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnnouncementKind {
    Published {
        subscriber_peer: SessionPeer,
    },
    /// After a refusal or cancellation: only while a subscription covers it.
    PublishedAfterDecline {
        subscriber_peer: SessionPeer,
    },
    StillPublishedBy {
        publisher: SessionId,
    },
    ToRelay,
    /// PUBLISH_NAMESPACE_DONE once `publisher` withdrew the namespace, unless
    /// another publisher keeps it for the subscriber: a client publisher for
    /// everyone, a relay one for clients (draft-18 §10.18). A relay subscriber
    /// was told of client publishers only (split horizon).
    PublisherWithdrew {
        subscriber_peer: SessionPeer,
        publisher: SessionId,
        publisher_is_client: bool,
    },
    Unpublished,
    WithdrawnFromRelay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// PUBLISH_NAMESPACE on a namespace subscription of the session covering
    /// the namespace; moqt sends nothing when none does (draft-18 §10.18).
    SubscribedNamespace(AnnouncementId),
    PublishNamespace(AnnouncementId),
    PublishNamespaceDone,
}

/// Identifies one recorded announcement of a namespace to a session, so a
/// late refusal declines only the announcement it answers (draft-18 §6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AnnouncementId(pub(super) u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Skipped {
    NotWanted,
    AlreadyAnnounced,
    NotAnnounced,
    Declined,
}

impl AnnouncementKind {
    pub(crate) fn is_withdrawal(self) -> bool {
        matches!(
            self,
            Self::PublisherWithdrew { .. } | Self::Unpublished | Self::WithdrawnFromRelay
        )
    }
}

impl Announcement {
    pub(crate) fn span(&self) -> tracing::Span {
        let session_id = self.session_id;
        let track_namespace = &self.track_namespace;
        match self.kind {
            AnnouncementKind::ToRelay => tracing::info_span!(
                "relay.control_message_forwarder.publish_namespace_to_relay",
                subscriber_session_id = %session_id,
                track_namespace = %track_namespace
            ),
            kind if kind.is_withdrawal() => tracing::info_span!(
                "relay.control_message_forwarder.publish_namespace_done",
                subscriber_session_id = %session_id,
                track_namespace = %track_namespace
            ),
            _ => tracing::info_span!(
                "relay.control_message_forwarder.publish_namespace",
                subscriber_session_id = %session_id,
                track_namespace = %track_namespace
            ),
        }
    }
}
