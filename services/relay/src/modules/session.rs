pub(crate) mod data_receiver;
pub(crate) mod data_sender;
pub(crate) mod handler;
pub(crate) mod moqt_session_event;
pub(crate) mod publisher;
pub(crate) mod remote_address_watch_task;
pub(crate) mod running_fetches;
pub(crate) mod session_closed;
pub(crate) mod session_event;
pub(crate) mod session_queues;
pub(crate) mod session_repository;
pub(crate) mod subscriber;
pub(crate) mod subscription;

use async_trait::async_trait;

use crate::modules::{
    domain::publish_done_reason::PublishDoneReason,
    session::{moqt_session_event::MoqtSessionEvent, publisher::Publisher, subscriber::Subscriber},
};

#[async_trait]
pub(crate) trait Session: 'static + Send + Sync {
    fn as_publisher(&self) -> Box<dyn Publisher>;
    fn as_subscriber(&self) -> Box<dyn Subscriber>;
    async fn receive_moqt_session_event(&self) -> anyhow::Result<MoqtSessionEvent>;
    fn close(&self, code: moqt::TerminationErrorCode, reason: &str);
    /// draft-14 §9.4; an empty URI tells the peer to reuse the current one.
    async fn go_away(&self, new_session_uri: String) -> anyhow::Result<()>;
    fn transport_stats(&self) -> moqt::TransportStats;
    fn transport_addresses(&self) -> moqt::server::TransportAddresses;
    fn url_scheme(&self) -> &'static str;
}

#[async_trait]
impl Session for moqt::Session {
    fn as_publisher(&self) -> Box<dyn Publisher> {
        Box::new(self.publisher())
    }

    fn as_subscriber(&self) -> Box<dyn Subscriber> {
        Box::new(self.subscriber())
    }

    fn close(&self, code: moqt::TerminationErrorCode, reason: &str) {
        self.close_with_error(code, reason);
    }

    async fn go_away(&self, new_session_uri: String) -> anyhow::Result<()> {
        moqt::Session::go_away(self, new_session_uri).await
    }

    fn transport_stats(&self) -> moqt::TransportStats {
        moqt::Session::transport_stats(self)
    }

    fn transport_addresses(&self) -> moqt::server::TransportAddresses {
        moqt::Session::transport_addresses(self)
    }

    fn url_scheme(&self) -> &'static str {
        moqt::Session::url_scheme(self)
    }

    async fn receive_moqt_session_event(&self) -> anyhow::Result<MoqtSessionEvent> {
        loop {
            let event = self.receive_event().await?;
            let result = match event {
                moqt::SessionEvent::PublishNamespace(publish_namespace_handler) => {
                    MoqtSessionEvent::PublishNamespace(Box::new(publish_namespace_handler))
                }
                moqt::SessionEvent::PublishNamespaceDone(publish_namespace_done_handler) => {
                    MoqtSessionEvent::PublishNamespaceDone(publish_namespace_done_handler)
                }
                moqt::SessionEvent::SubscribeNameSpace(subscribe_namespace_handler) => {
                    MoqtSessionEvent::SubscribeNamespace(Box::new(subscribe_namespace_handler))
                }
                moqt::SessionEvent::SubscribeNamespaceUpdate(
                    subscribe_namespace_update_handler,
                ) => MoqtSessionEvent::SubscribeNamespaceUpdate(Box::new(
                    subscribe_namespace_update_handler,
                )),
                moqt::SessionEvent::UnsubscribeNamespace(unsubscribe_namespace_handler) => {
                    MoqtSessionEvent::UnsubscribeNamespace(unsubscribe_namespace_handler)
                }
                moqt::SessionEvent::PublishBlocked(publish_blocked_handler) => {
                    MoqtSessionEvent::PublishBlocked(publish_blocked_handler)
                }
                moqt::SessionEvent::Publish(publish_handler) => {
                    MoqtSessionEvent::Publish(Box::new(publish_handler))
                }
                moqt::SessionEvent::Subscribe(subscribe_handler) => {
                    MoqtSessionEvent::Subscribe(Box::new(subscribe_handler))
                }
                moqt::SessionEvent::Unsubscribe(unsubscribe_handler) => {
                    MoqtSessionEvent::Unsubscribe {
                        request_id: unsubscribe_handler.subscribe_id(),
                    }
                }
                moqt::SessionEvent::Disconnected() => MoqtSessionEvent::Disconnected(),
                moqt::SessionEvent::ProtocolViolation() => MoqtSessionEvent::ProtocolViolation(),
                moqt::SessionEvent::Fetch(fetch_handler) => {
                    MoqtSessionEvent::Fetch(Box::new(fetch_handler))
                }
                moqt::SessionEvent::FetchCancel(fetch_cancel_handler) => {
                    MoqtSessionEvent::FetchCancel {
                        request_id: fetch_cancel_handler.request_id(),
                    }
                }
                moqt::SessionEvent::GoAway(go_away_handler) => {
                    MoqtSessionEvent::GoAway(go_away_handler)
                }
                moqt::SessionEvent::PublishDone(publish_done_handler) => {
                    MoqtSessionEvent::PublishDone {
                        request_id: publish_done_handler.request_id(),
                        reason: PublishDoneReason {
                            status_code: publish_done_handler.status_code(),
                            error_reason: publish_done_handler.error_reason().to_string(),
                        },
                        stream_count: publish_done_handler.stream_count(),
                    }
                }
                moqt::SessionEvent::PublishNamespaceCancel(publish_namespace_cancel_handler) => {
                    MoqtSessionEvent::PublishNamespaceCancel(publish_namespace_cancel_handler)
                }
                moqt::SessionEvent::SubscribeUpdate(subscribe_update_handler) => {
                    MoqtSessionEvent::SubscribeUpdate(Box::new(subscribe_update_handler))
                }
                moqt::SessionEvent::TrackStatus(track_status_handler) => {
                    MoqtSessionEvent::TrackStatus(Box::new(track_status_handler))
                }
                event => {
                    tracing::warn!(session_event = ?event, "session event the relay does not handle");
                    continue;
                }
            };
            return Ok(result);
        }
    }
}
