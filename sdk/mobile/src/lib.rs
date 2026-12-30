//! UniFFI bindings shared by the iOS and Android SDKs.
//!
//! The crate mirrors the Python SDK's modules on top of `moq-wasm`: sessions,
//! raw tracks, MSF broadcasts, catalogs, namespace watching and logging. The
//! only foreign callback is [`TokenRefresher`]; every stream is pulled.
#[cfg(target_os = "android")]
mod android;
mod catalog;
mod e2ee;
mod errors;
mod log_sink;
mod media_broadcast;
mod namespace_watch;
mod player;
mod runtime;
mod session;
mod subscription;
mod track_writer;

#[cfg(test)]
mod tests;

uniffi::setup_scaffolding!();

pub use catalog::{BitratePreference, Catalog, CatalogTrack, TrackQuery};
pub use e2ee::{KeyRing, KeyRotationNeeded, KeyRotationWatch};
pub use errors::{MoqError, TokenRefreshError};
pub use log_sink::{LogLevel, LogRecord, LogRecordKind, LogStream, set_log_sink};
pub use media_broadcast::{
    AudioDelivery, BroadcastBuilder, Demand, EventTimeline, LocalBroadcast, MediaSource,
    MediaSourceOptions, PublishTrackOptions, Rendition, Retention, TrackKind,
};
pub use namespace_watch::{
    BroadcastEvent, BroadcastWatch, CatalogStream, EventTimelineOptions, FollowOptions,
    FollowedTrack, RemoteBroadcast, RemoteEventTimeline,
};
pub use player::{
    AudioFormat, AudioStep, PlayerEngine, PlayerOptions, PlayerState, PlayerStats, PlayerStatus,
    VideoDue, VideoStep,
};
pub use session::{
    CertificateVerification, ConnectOptions, Session, SessionEnd, SubscribeFilter,
    SubscribeOptions, TokenRefresher, connect,
};
pub use subscription::{Location, Object, PublishDone, Subscription};
pub use track_writer::TrackWriter;
