//! PUBLISH_BLOCKED on the peer's SUBSCRIBE_TRACKS (§6.1).

use std::sync::Arc;

use bytes::BytesMut;

use super::{ControlChannel, RequestStreamKind, messages};
use crate::{
    RequestFailure,
    modules::{
        moqt::{
            control_plane::enums::RequestId, data_plane::stream::stream_sender::StreamSender,
            domains::connection::Connection,
        },
        transport::transport_connection::{BoxedReceiveStream, BoxedSendStream},
    },
};

impl ControlChannel {
    /// The stream of a PUBLISH. §6.1: one for a track the peer's
    /// SUBSCRIBE_TRACKS covers does not wait for the peer's stream limit;
    /// when it allows none, PUBLISH_BLOCKED goes on that SUBSCRIBE_TRACKS
    /// instead, its suffix relative to the prefix the peer last heard of
    /// (§10.9.2). A track PUBLISH_BLOCKED went out for gets no PUBLISH while
    /// that SUBSCRIBE_TRACKS lives (§6.1 MUST NOT).
    pub(super) async fn open_publish_stream(
        &self,
        connection: &Connection,
        track_namespace: &[String],
        track_name: &str,
    ) -> Result<(BoxedSendStream, BoxedReceiveStream), RequestFailure> {
        let namespace_writes = self.namespace_writes.lock().await;
        if self.is_publish_blocked(track_namespace, track_name) {
            tracing::debug!("PUBLISH_BLOCKED went out for the track; not sending its PUBLISH");
            return Err(RequestFailure::PublishBlocked);
        }
        let Some(blocked) = self.publish_blocked_for(track_namespace, track_name) else {
            drop(namespace_writes);
            return match connection.transport.open_bi().await {
                Ok(streams) => Ok(streams),
                Err(_) => Err(connection.session_closed().await),
            };
        };
        let (subscribe_tracks_id, subscribe_tracks, publish_blocked) =
            blocked.map_err(|error| {
                tracing::error!(%error, "PUBLISH_BLOCKED could not be encoded");
                RequestFailure::ProtocolViolation("request could not be encoded")
            })?;
        let opened = match connection.transport.try_open_bi().await {
            Ok(opened) => opened,
            Err(_) => return Err(connection.session_closed().await),
        };
        match opened {
            Some(streams) => Ok(streams),
            None => {
                tracing::info!("no stream for a PUBLISH; sending PUBLISH_BLOCKED");
                if let Some(stream) = self.requests().incoming.get_mut(&subscribe_tracks_id) {
                    stream
                        .blocked_tracks
                        .insert((track_namespace.to_vec(), track_name.to_string()));
                }
                subscribe_tracks.send(&publish_blocked).await?;
                Err(RequestFailure::PublishBlocked)
            }
        }
    }

    /// Whether PUBLISH_BLOCKED went out for the track on a SUBSCRIBE_TRACKS
    /// of the peer that is still open.
    fn is_publish_blocked(&self, track_namespace: &[String], track_name: &str) -> bool {
        let track = (track_namespace.to_vec(), track_name.to_string());
        self.requests()
            .incoming
            .values()
            .any(|stream| stream.blocked_tracks.contains(&track))
    }

    /// The PUBLISH_BLOCKED for a track the peer's accepted SUBSCRIBE_TRACKS
    /// covers, with the Request ID and stream of that SUBSCRIBE_TRACKS.
    fn publish_blocked_for(
        &self,
        track_namespace: &[String],
        track_name: &str,
    ) -> Option<anyhow::Result<(RequestId, Arc<StreamSender>, BytesMut)>> {
        let (request_id, sender, prefix_len) = self
            .requests()
            .incoming
            .iter()
            .filter_map(|(request_id, stream)| match &stream.kind {
                RequestStreamKind::SubscribeTracks(prefix)
                    if stream.accepted && track_namespace.starts_with(prefix) =>
                {
                    Some((*request_id, stream.sender.clone(), prefix.len()))
                }
                _ => None,
            })
            .max_by_key(|(_, _, prefix_len)| *prefix_len)?;
        Some(
            messages::encode_publish_blocked(&track_namespace[prefix_len..], track_name)
                .map(|message| (request_id, sender, message)),
        )
    }
}
