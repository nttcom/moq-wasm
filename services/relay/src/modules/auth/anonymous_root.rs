use async_trait::async_trait;
use moqt::{
    RequestErrorCode,
    namespace::{NamespaceInterest, PrefixUpdateAnswer},
};

use crate::modules::{
    auth::verified_token::{ANONYMOUS_APP_ID, VerifiedToken},
    domain::track_key::TrackNamespace,
    session::{
        handler::{
            subscribe_namespace::SubscribeNamespaceHandler,
            subscribe_namespace_update::SubscribeNamespaceUpdateHandler,
        },
        moqt_session_event::MoqtSessionEvent,
    },
};

// An anonymous session may only reach `anon/...`, so its SUBSCRIBE_NAMESPACE
// for the root is served as one for `anon`: clients that subscribe to the root
// unconditionally (moq-rs does on every session) still discover anonymous
// broadcasts instead of being refused.
fn is_anonymous_root(
    token: Option<&VerifiedToken>,
    track_namespace_prefix: &TrackNamespace,
) -> bool {
    track_namespace_prefix.fields().is_empty() && token.is_some_and(VerifiedToken::is_anonymous)
}

pub(crate) fn scope_anonymous_root_prefix(
    token: Option<&VerifiedToken>,
    track_namespace_prefix: &TrackNamespace,
) -> TrackNamespace {
    if is_anonymous_root(token, track_namespace_prefix) {
        TrackNamespace::from([ANONYMOUS_APP_ID])
    } else {
        track_namespace_prefix.clone()
    }
}

pub(crate) fn scope_anonymous_root_subscription(
    token: Option<&VerifiedToken>,
    event: MoqtSessionEvent,
) -> MoqtSessionEvent {
    match event {
        MoqtSessionEvent::SubscribeNamespace(handler)
            if is_anonymous_root(token, handler.track_namespace_prefix()) =>
        {
            MoqtSessionEvent::SubscribeNamespace(Box::new(AnonymousRootSubscribeNamespace {
                inner: handler,
                track_namespace_prefix: TrackNamespace::from([ANONYMOUS_APP_ID]),
            }))
        }
        MoqtSessionEvent::SubscribeNamespaceUpdate(handler)
            if is_anonymous_root(token, handler.track_namespace_prefix())
                || is_anonymous_root(token, handler.new_track_namespace_prefix()) =>
        {
            MoqtSessionEvent::SubscribeNamespaceUpdate(Box::new(
                AnonymousRootSubscribeNamespaceUpdate {
                    track_namespace_prefix: scope_anonymous_root_prefix(
                        token,
                        handler.track_namespace_prefix(),
                    ),
                    new_track_namespace_prefix: scope_anonymous_root_prefix(
                        token,
                        handler.new_track_namespace_prefix(),
                    ),
                    inner: handler,
                },
            ))
        }
        event => event,
    }
}

/// An anonymous session's update from or to the root prefix, scoped to
/// `anon` as its SUBSCRIBE_NAMESPACE for the root is.
struct AnonymousRootSubscribeNamespaceUpdate {
    inner: Box<dyn SubscribeNamespaceUpdateHandler>,
    track_namespace_prefix: TrackNamespace,
    new_track_namespace_prefix: TrackNamespace,
}

#[async_trait]
impl SubscribeNamespaceUpdateHandler for AnonymousRootSubscribeNamespaceUpdate {
    fn track_namespace_prefix(&self) -> &TrackNamespace {
        &self.track_namespace_prefix
    }

    fn new_track_namespace_prefix(&self) -> &TrackNamespace {
        &self.new_track_namespace_prefix
    }

    fn interest(&self) -> NamespaceInterest {
        self.inner.interest()
    }

    async fn ok(&self) -> PrefixUpdateAnswer {
        self.inner.ok().await
    }

    async fn error(&self, code: RequestErrorCode, reason_phrase: String) {
        self.inner.error(code, reason_phrase).await
    }
}

struct AnonymousRootSubscribeNamespace {
    inner: Box<dyn SubscribeNamespaceHandler>,
    track_namespace_prefix: TrackNamespace,
}

#[async_trait]
impl SubscribeNamespaceHandler for AnonymousRootSubscribeNamespace {
    fn trace_context(&self) -> Option<&moqt::TraceContext> {
        self.inner.trace_context()
    }

    fn track_namespace_prefix(&self) -> &TrackNamespace {
        &self.track_namespace_prefix
    }

    fn interest(&self) -> NamespaceInterest {
        self.inner.interest()
    }

    fn forward(&self) -> bool {
        self.inner.forward()
    }

    async fn ok(&self) -> Result<(), moqt::TransportSendError> {
        self.inner.ok().await
    }

    async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), moqt::TransportSendError> {
        self.inner.error(code, reason_phrase).await
    }
}

#[cfg(test)]
mod tests {
    use moqt::{TrackNamespace, namespace::NamespaceInterest};

    use super::{scope_anonymous_root_prefix, scope_anonymous_root_subscription};
    use crate::modules::{
        auth::{test_support::app_token, verified_token::VerifiedToken},
        session::moqt_session_event::MoqtSessionEvent,
        test_support::{
            mock_session::{MockSubscribeNamespaceHandler, MockSubscribeNamespaceUpdateHandler},
            ns,
        },
    };

    fn subscribe_namespace_event(track_namespace_prefix: &str) -> MoqtSessionEvent {
        MoqtSessionEvent::SubscribeNamespace(Box::new(MockSubscribeNamespaceHandler::new(
            track_namespace_prefix,
        )))
    }

    fn requested_prefix(event: &MoqtSessionEvent) -> &TrackNamespace {
        let MoqtSessionEvent::SubscribeNamespace(handler) = event else {
            panic!("expected SubscribeNamespace, got {event:?}");
        };
        handler.track_namespace_prefix()
    }

    #[test]
    fn anonymous_root_subscription_is_scoped_to_the_anon_namespace() {
        // Arrange
        let token = VerifiedToken::anonymous();

        // Act
        let event = scope_anonymous_root_subscription(Some(&token), subscribe_namespace_event(""));

        // Assert
        assert_eq!(requested_prefix(&event), &TrackNamespace::from(["anon"]));
    }

    #[test]
    fn anonymous_root_subscription_keeps_what_it_asks_for() {
        // Arrange
        let token = VerifiedToken::anonymous();
        let handler = MockSubscribeNamespaceHandler {
            interest: NamespaceInterest::Tracks,
            forward: false,
            ..MockSubscribeNamespaceHandler::new("")
        };

        // Act
        let event = scope_anonymous_root_subscription(
            Some(&token),
            MoqtSessionEvent::SubscribeNamespace(Box::new(handler)),
        );

        // Assert
        let MoqtSessionEvent::SubscribeNamespace(scoped) = event else {
            panic!("expected SubscribeNamespace, got {event:?}");
        };
        assert_eq!(scoped.interest(), NamespaceInterest::Tracks);
        assert!(!scoped.forward());
    }

    #[test]
    fn anonymous_subscription_below_the_root_is_kept() {
        // Arrange
        let token = VerifiedToken::anonymous();

        // Act
        let event =
            scope_anonymous_root_subscription(Some(&token), subscribe_namespace_event("anon/room"));

        // Assert
        assert_eq!(
            requested_prefix(&event),
            &TrackNamespace::from(["anon", "room"])
        );
    }

    #[test]
    fn app_token_root_subscription_is_kept() {
        // Arrange
        let token = app_token(Some(""), Some(""));

        // Act
        let event = scope_anonymous_root_subscription(Some(&token), subscribe_namespace_event(""));

        // Assert
        assert_eq!(requested_prefix(&event), &TrackNamespace::default());
    }

    #[test]
    fn unrestricted_root_subscription_is_kept() {
        // Arrange
        let token = VerifiedToken::unrestricted();

        // Act
        let event = scope_anonymous_root_subscription(Some(&token), subscribe_namespace_event(""));

        // Assert
        assert_eq!(requested_prefix(&event), &TrackNamespace::default());
    }

    #[test]
    fn anonymous_root_unsubscription_is_scoped_to_the_anon_namespace() {
        // Act / Assert
        assert_eq!(
            scope_anonymous_root_prefix(Some(&VerifiedToken::anonymous()), &ns("")),
            ns("anon")
        );
    }

    #[test]
    fn root_unsubscription_without_a_token_is_kept() {
        // Act / Assert
        assert_eq!(scope_anonymous_root_prefix(None, &ns("")), ns(""));
    }

    #[test]
    fn an_anonymous_update_from_the_root_moves_the_anon_subscription() {
        // Arrange
        let token = VerifiedToken::anonymous();
        let handler = MockSubscribeNamespaceUpdateHandler::new(
            "",
            "anon/room",
            NamespaceInterest::Namespaces,
        );

        // Act
        let event = scope_anonymous_root_subscription(
            Some(&token),
            MoqtSessionEvent::SubscribeNamespaceUpdate(Box::new(handler)),
        );

        // Assert
        let MoqtSessionEvent::SubscribeNamespaceUpdate(scoped) = event else {
            panic!("expected SubscribeNamespaceUpdate, got {event:?}");
        };
        assert_eq!(
            scoped.track_namespace_prefix(),
            &TrackNamespace::from(["anon"])
        );
        assert_eq!(
            scoped.new_track_namespace_prefix(),
            &TrackNamespace::from(["anon", "room"])
        );
    }
}
