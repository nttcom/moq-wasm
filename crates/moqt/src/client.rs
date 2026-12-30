//! `Session` owns the event loop of the `moqt::Session` it wraps, so
//! `moqt::Session::receive_event` is not for its caller.
//!
//! Peer-rejected requests fail with `RequestError` (draft error code); a FETCH
//! fails with `FetchError`.
pub use crate::modules::client::announcement::Announcement;
pub use crate::modules::client::connect_error::ConnectError;
pub use crate::modules::client::event_handler::{EventHandler, HandlerFuture, HandlerId};
pub use crate::modules::client::fetch::{Fetch, FetchReadError};
pub use crate::modules::client::namespace_watch::NamespaceWatch;
pub use crate::modules::client::request_error::{FetchError, RequestError};
pub use crate::modules::client::session::{
    GroupStartOptions, PublishTrackOptions, Session, SubscribeOptions,
};
pub use crate::modules::client::subscription::{
    Group, GroupReadError, PublishDone, ReceivedObject, Subscription, SubscriptionEvent,
};
pub use crate::modules::client::track_follower::{FollowEvent, TrackFollower};
pub use crate::modules::client::track_watch::{PublishRequest, TrackWatch, WatchEvent};
pub use crate::modules::client::track_writer::TrackWriter;
pub use crate::modules::moqt::domains::original_publisher::PublishTrackError;
