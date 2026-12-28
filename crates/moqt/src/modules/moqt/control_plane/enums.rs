use crate::modules::moqt::control_plane::control_messages::messages::parameters::location::Location;
use crate::modules::moqt::control_plane::{
    control_messages::messages::{
        fetch_ok::FetchOk, publish_ok::PublishOk, subscribe_ok::SubscribeOk,
    },
    error_codes::RequestErrorCode,
    handler::{
        fetch_cancel_handler::FetchCancelHandler, fetch_handler::FetchHandler,
        go_away_handler::GoAwayHandler, publish_blocked_handler::PublishBlockedHandler,
        publish_done_handler::PublishDoneHandler, publish_handler::PublishHandler,
        publish_namespace_cancel_handler::PublishNamespaceCancelHandler,
        publish_namespace_done_handler::PublishNamespaceDoneHandler,
        publish_namespace_handler::PublishNamespaceHandler, subscribe_handler::SubscribeHandler,
        subscribe_namespace_handler::SubscribeNamespaceHandler,
        subscribe_namespace_update_handler::SubscribeNamespaceUpdateHandler,
        subscribe_update_handler::SubscribeUpdateHandler, track_status_handler::TrackStatusHandler,
        unsubscribe_handler::UnsubscribeHandler,
        unsubscribe_namespace_handler::UnsubscribeNamespaceHandler,
    },
    redirect::Redirect,
};

pub type RequestId = u64;

pub(crate) type ErrorPhrase = String;

/// What the peer asked of the session. Dropping an event's handler
/// unanswered gives the answer that handler documents, so an application
/// may drop the events it does not handle.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum SessionEvent {
    GoAway(GoAwayHandler),
    PublishNamespace(PublishNamespaceHandler),
    PublishNamespaceDone(PublishNamespaceDoneHandler),
    PublishNamespaceCancel(PublishNamespaceCancelHandler),
    SubscribeNameSpace(SubscribeNamespaceHandler),
    SubscribeNamespaceUpdate(SubscribeNamespaceUpdateHandler),
    UnsubscribeNamespace(UnsubscribeNamespaceHandler),
    PublishBlocked(PublishBlockedHandler),
    Publish(PublishHandler),
    PublishDone(PublishDoneHandler),
    Subscribe(SubscribeHandler),
    SubscribeUpdate(SubscribeUpdateHandler),
    Unsubscribe(UnsubscribeHandler),
    Fetch(FetchHandler),
    FetchCancel(FetchCancelHandler),
    TrackStatus(TrackStatusHandler),
    Disconnected(),
    ProtocolViolation(),
}

#[derive(Clone, Debug)]
pub(crate) enum ResponseMessage {
    SubscribeNameSpaceOk,
    SubscribeNameSpaceError(RequestRejection),
    PublishNamespaceOk,
    PublishNamespaceError(RequestRejection),
    PublishOk(PublishOk),
    PublishError(RequestRejection),
    SubscribeOk(SubscribeOk),
    SubscribeError(RequestRejection),
    /// With the Largest Object a draft-23 answer names.
    FetchOk(FetchOk, Option<Location>),
    FetchError(RequestRejection),
    TrackStatusOk(SubscribeOk),
    TrackStatusError(RequestRejection),
}

/// The peer's error answer to a request: a draft-14 `*_ERROR` or a draft-18
/// REQUEST_ERROR.
#[derive(Clone, Debug)]
pub(crate) struct RequestRejection {
    pub(crate) request_id: RequestId,
    pub(crate) code: RequestErrorCode,
    pub(crate) reason: ErrorPhrase,
    /// Set exactly when `code` is REDIRECT (draft-18 §10.6.2).
    pub(crate) redirect: Option<Redirect>,
}
