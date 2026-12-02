use crate::modules::domain::{
    session_id::SessionId, session_peer::SessionPeer, track_key::TrackNamespace,
};

/// A PUBLISH_NAMESPACE or PUBLISH_NAMESPACE_DONE this relay may owe a
/// session. Whether it does is decided when the session's turn comes
/// (`NamespaceState::decide`): if another session publishes or withdraws the
/// namespace meanwhile, the decision sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Announcement {
    pub(crate) session_id: SessionId,
    pub(crate) track_namespace: TrackNamespace,
    pub(crate) kind: AnnouncementKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnnouncementKind {
    /// PUBLISH_NAMESPACE on a namespace subscription, while the namespace is
    /// published to the subscriber's peer: a client is told of any publisher,
    /// a relay of client publishers only (split horizon).
    Published { subscriber_peer: SessionPeer },
    /// PUBLISH_NAMESPACE on a namespace subscription, while `publisher` still
    /// publishes the namespace: the end of its earlier request was read after
    /// its later PUBLISH_NAMESPACE.
    StillPublishedBy { publisher: SessionId },
    /// A standalone PUBLISH_NAMESPACE to a relay listed in the route registry,
    /// which holds no namespace subscription on this session.
    ToRelay,
    /// PUBLISH_NAMESPACE_DONE once `publisher` withdrew the namespace, unless
    /// another publisher keeps it for the subscriber: a client publisher for
    /// everyone, a relay one for clients (draft-14 §9.28). A relay subscriber
    /// was told of client publishers only (split horizon).
    PublisherWithdrew {
        subscriber_peer: SessionPeer,
        publisher: SessionId,
        publisher_is_client: bool,
    },
    /// PUBLISH_NAMESPACE_DONE to a client once nobody publishes the
    /// namespace here.
    Unpublished,
    /// PUBLISH_NAMESPACE_DONE to a relay listed in the route registry. A relay
    /// learns a namespace published on another relay from the route registry
    /// rather than from a PUBLISH_NAMESPACE on this session, so it is told
    /// even of one never announced on the session.
    WithdrawnFromRelay,
}

/// What `NamespaceState::decide` sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// PUBLISH_NAMESPACE on a namespace subscription of the session covering
    /// the namespace; moqt sends nothing when none does (draft-18 §10.18).
    SubscribedNamespace,
    PublishNamespace,
    PublishNamespaceDone,
}

/// Why `NamespaceState::decide` sends nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Skipped {
    /// The namespace is no longer to be announced or withdrawn.
    NotWanted,
    AlreadyAnnounced,
    /// A client is withdrawn only a namespace announced to it.
    NotAnnounced,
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
    /// The span of the delivery. The span names stay under
    /// `relay.control_message_forwarder`, which trace searches use.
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
