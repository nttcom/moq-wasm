use crate::modules::moqt::names::{TrackName, TrackNamespace};
use crate::modules::moqt::version::{OutgoingResponse, RequestSummary};
use std::sync::Arc;

use crate::{
    Redirect, TrackProperties,
    modules::moqt::{
        control_plane::{
            control_messages::messages::{
                parameters::{
                    authorization_token::AuthorizationToken, content_exists::ContentExists,
                },
                subscribe::Subscribe,
                subscribe_ok::SubscribeOk,
            },
            error_codes::{RequestErrorCode, RequestKind},
            handler::{response_guard::ResponseGuard, subscribe_handler::delivered_group_order},
        },
        domains::connection::Connection,
    },
    modules::transport::transport_send_stream::TransportSendError,
    object::GroupOrder,
    subscribe::FilterType,
};

#[derive(Debug, Clone)]
pub struct TrackStatusHandler {
    request_id: u64,
    track_namespace: TrackNamespace,
    track_name: TrackName,
    subscriber_priority: u8,
    group_order: GroupOrder,
    forward: bool,
    filter_type: FilterType,
    authorization_tokens: Vec<AuthorizationToken>,
    guard: ResponseGuard,
}

impl TrackStatusHandler {
    pub(crate) fn new(connection: Arc<Connection>, track_status: Subscribe) -> Self {
        let guard = ResponseGuard::new(
            connection,
            RequestSummary::new(
                RequestKind::TrackStatus,
                track_status.request_id,
                Some(&track_status.track_namespace),
                Some(&track_status.track_name),
            ),
        );
        Self {
            request_id: guard
                .connection()
                .register_request(track_status.request_id)
                .get(),
            track_namespace: track_status.track_namespace,
            track_name: track_status.track_name,
            subscriber_priority: track_status.subscriber_priority,
            group_order: track_status.group_order,
            forward: track_status.forward,
            filter_type: track_status.filter_type,
            authorization_tokens: track_status.authorization_tokens,
            guard,
        }
    }

    /// The fields and Track Properties are those of the SUBSCRIBE_OK the
    /// track's publisher would send, with Track Alias 0 (draft-14 §9.21,
    /// draft-18 §10.14).
    pub async fn ok(
        &self,
        expires: u64,
        content_exists: ContentExists,
        track_properties: TrackProperties,
    ) -> Result<(), TransportSendError> {
        let track_status_ok = SubscribeOk {
            request_id: self.guard.request_id(),
            track_alias: 0,
            expires,
            group_order: delivered_group_order(self.group_order, &track_properties),
            content_exists,
            track_properties,
        };
        self.guard
            .accept(OutgoingResponse::TrackStatusOk(track_status_ok))
            .await
    }

    pub async fn error(
        &self,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        self.guard.reject(code, reason_phrase).await
    }

    /// Rejects the TRACK_STATUS with REDIRECT (draft-18 §10.6.1), sending the
    /// requester to `redirect`; draft-14 has no REDIRECT and gets
    /// INTERNAL_ERROR. Answers at most once like `error`. A `redirect` this
    /// side may not send (see [`Redirect`]) or too long to encode is answered
    /// with INTERNAL_ERROR instead, returning `TransportSendError::Unencodable`.
    pub async fn redirect(
        &self,
        redirect: Redirect,
        reason_phrase: String,
    ) -> Result<(), TransportSendError> {
        self.guard.redirect(redirect, reason_phrase).await
    }

    pub fn authorization_tokens(&self) -> &[AuthorizationToken] {
        &self.authorization_tokens
    }

    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    pub fn track_namespace(&self) -> &TrackNamespace {
        &self.track_namespace
    }

    pub fn track_name(&self) -> &TrackName {
        &self.track_name
    }

    pub fn subscriber_priority(&self) -> u8 {
        self.subscriber_priority
    }

    pub fn group_order(&self) -> GroupOrder {
        self.group_order
    }

    pub fn forward(&self) -> bool {
        self.forward
    }

    pub fn filter_type(&self) -> FilterType {
        self.filter_type
    }
}

#[cfg(test)]
mod tests {
    use crate::RequestErrorCode;
    use crate::{
        Redirect, RequestFailure, Session, SessionEvent,
        modules::{
            moqt::control_plane::control_messages::messages::parameters::authorization_token::AuthorizationToken,
            test_support::{connect_sessions, next_event, rejection, spawn_native_server, within},
        },
        object::{ContentExists, KeyValuePair, Location, VariantType},
        wire::TrackStatusOk,
    };
    use crate::{TrackName, TrackNamespace};
    use crate::{TrackProperties, modules::test_support::spawn_connected_draft18_sessions};

    use super::TrackStatusHandler;

    struct TrackStatusExchange {
        request: tokio::task::JoinHandle<Result<TrackStatusOk, RequestFailure>>,
        handler: TrackStatusHandler,
        _server: Session,
    }

    async fn track_status_exchange(name: &str) -> TrackStatusExchange {
        let (port, accept) = spawn_native_server(name);
        let (client, server) = connect_sessions(&format!("moqt://127.0.0.1:{port}"), accept)
            .await
            .unwrap();
        track_status_exchange_between(client, server).await
    }

    async fn track_status_exchange_between(
        client: Session,
        server: Session,
    ) -> TrackStatusExchange {
        let request = tokio::spawn(async move {
            client
                .subscriber()
                .track_status(
                    TrackNamespace::from(["app"]),
                    TrackName::from("update_auth_token"),
                    vec![AuthorizationToken::use_value_utf8("jwt")],
                )
                .await
        });
        let SessionEvent::TrackStatus(handler) = next_event(&server).await else {
            panic!("expected TRACK_STATUS from the client");
        };
        TrackStatusExchange {
            request,
            handler,
            _server: server,
        }
    }

    #[tokio::test]
    async fn ok_answers_with_track_alias_zero_and_no_content() {
        // Arrange
        let exchange = track_status_exchange("track-status-ok").await;

        // Act
        exchange
            .handler
            .ok(0, ContentExists::False, TrackProperties::default())
            .await
            .unwrap();

        // Assert
        let track_status_ok = exchange.request.await.unwrap().unwrap();
        assert_eq!(track_status_ok.track_alias, 0);
        assert_eq!(track_status_ok.content_exists, ContentExists::False);
    }

    #[tokio::test]
    async fn ok_reports_the_largest_location_and_expires() {
        // Arrange
        let exchange = track_status_exchange("track-status-largest").await;
        let content_exists = ContentExists::True {
            location: Location {
                group_id: 7,
                object_id: 3,
            },
        };

        // Act
        exchange
            .handler
            .ok(30, content_exists, TrackProperties::default())
            .await
            .unwrap();

        // Assert
        let track_status_ok = exchange.request.await.unwrap().unwrap();
        assert_eq!(track_status_ok.content_exists, content_exists);
        assert_eq!(track_status_ok.expires, 30);
    }

    #[tokio::test]
    async fn exposes_the_authorization_tokens_of_the_request() {
        // Arrange
        let exchange = track_status_exchange("track-status-tokens").await;

        // Act
        let tokens = exchange.handler.authorization_tokens().to_vec();

        // Assert
        assert_eq!(tokens, vec![AuthorizationToken::use_value_utf8("jwt")]);
    }

    #[tokio::test]
    async fn exposes_the_namespace_as_sent() {
        // Arrange
        let exchange = track_status_exchange("track-status-namespace").await;

        // Act
        let namespace = exchange.handler.track_namespace().clone();

        // Assert
        assert_eq!(namespace, TrackNamespace::from(["app"]));
    }

    #[tokio::test]
    async fn error_is_returned_to_the_requester_with_its_code() {
        // Arrange
        let exchange = track_status_exchange("track-status-error").await;

        // Act
        exchange
            .handler
            .error(RequestErrorCode::Unauthorized, "unauthorized".to_string())
            .await
            .unwrap();

        // Assert
        let error = rejection(exchange.request.await.unwrap());
        assert_eq!(error.code, RequestErrorCode::Unauthorized);
        assert_eq!(error.reason, "unauthorized");
    }

    #[tokio::test]
    async fn a_redirected_track_status_fails_with_the_target_on_draft18() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("track-status-redirect", "moqt").await;
        let exchange = track_status_exchange_between(client, server).await;
        let target = Redirect {
            connect_uri: "moqt://relay-b.example".to_string(),
            track_namespace: TrackNamespace::from(["app"]),
            track_name: TrackName::from("moved"),
        };

        // Act
        let sent = exchange
            .handler
            .redirect(target.clone(), "moved".to_string())
            .await;
        let Err(failure) = within(exchange.request).await.unwrap() else {
            panic!("expected the TRACK_STATUS to be redirected");
        };

        // Assert: draft-18 §10.6.1
        sent.unwrap();
        assert_eq!(failure.code(), RequestErrorCode::Redirect, "{failure}");
        assert_eq!(failure.redirect(), Some(&target));
    }

    #[tokio::test]
    async fn dropping_the_handler_answers_not_supported() {
        // Arrange
        let exchange = track_status_exchange("track-status-dropped").await;

        // Act
        drop(exchange.handler);

        // Assert
        let error = rejection(exchange.request.await.unwrap());
        assert_eq!(error.code, RequestErrorCode::NotSupported);
    }

    fn track_properties() -> TrackProperties {
        let mut properties = TrackProperties::from_pairs(vec![KeyValuePair {
            key: 0x38,
            value: VariantType::Even(1),
        }]);
        properties.set_max_cache_duration(Some(500));
        properties.set_delivery_timeout(Some(200));
        properties
    }

    #[tokio::test]
    async fn a_draft18_ok_carries_the_track_properties_of_a_subscribe_ok() {
        // Arrange
        let (client, server) =
            spawn_connected_draft18_sessions("track-status-draft18-properties", "moqt").await;
        let exchange = track_status_exchange_between(client, server).await;

        // Act
        exchange
            .handler
            .ok(0, ContentExists::False, track_properties())
            .await
            .unwrap();

        // Assert: draft-18 §10.14, the Track Properties of a SUBSCRIBE_OK
        let track_status_ok = exchange.request.await.unwrap().unwrap();
        assert_eq!(track_status_ok.track_properties, track_properties());
    }

    #[tokio::test]
    async fn a_draft14_ok_carries_the_parameters_of_a_subscribe_ok() {
        // Arrange
        let exchange = track_status_exchange("track-status-draft14-properties").await;

        // Act
        exchange
            .handler
            .ok(0, ContentExists::False, track_properties())
            .await
            .unwrap();

        // Assert: draft-14 §9.21, the fields and parameters of a
        // SUBSCRIBE_OK; draft-14 has no other Track Properties
        let track_status_ok = exchange.request.await.unwrap().unwrap();
        assert_eq!(
            track_status_ok.track_properties.max_cache_duration(),
            Some(500)
        );
        assert_eq!(
            track_status_ok.track_properties.delivery_timeout(),
            Some(200)
        );
    }
}
