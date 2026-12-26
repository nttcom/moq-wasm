use std::sync::Arc;

use bytes::BytesMut;

use super::{ControlChannel, RequestStreamKind, messages};
use crate::modules::moqt::control_plane::options::SubscribeTracksOption;
use crate::modules::moqt::names::{TrackName, TrackNamespace};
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

pub(super) struct CoveringSubscribeTracks {
    pub(super) request_id: RequestId,
    sender: Arc<StreamSender>,
    prefix_len: usize,
    pub(super) option: SubscribeTracksOption,
    pub(super) forward_update: Option<bool>,
}

impl ControlChannel {
    pub(super) async fn open_publish_stream(
        &self,
        connection: &Connection,
        request_id: RequestId,
        track_namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> Result<(BoxedSendStream, BoxedReceiveStream), RequestFailure> {
        let namespace_writes = self.namespace_writes.lock().await;
        if self.is_publish_blocked(track_namespace, track_name) {
            tracing::debug!("PUBLISH_BLOCKED went out for the track; not sending its PUBLISH");
            return Err(RequestFailure::PublishBlocked);
        }
        let Some(blocked) = self.publish_blocked_for(track_namespace, track_name) else {
            drop(namespace_writes);
            return connection.open_request_stream(request_id).await;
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
                        .insert((track_namespace.clone(), track_name.clone()));
                }
                subscribe_tracks.send(&publish_blocked).await?;
                Err(RequestFailure::PublishBlocked)
            }
        }
    }

    fn is_publish_blocked(&self, track_namespace: &TrackNamespace, track_name: &TrackName) -> bool {
        let track = (track_namespace.clone(), track_name.clone());
        self.requests()
            .incoming
            .values()
            .any(|stream| stream.blocked_tracks.contains(&track))
    }

    fn publish_blocked_for(
        &self,
        track_namespace: &TrackNamespace,
        track_name: &TrackName,
    ) -> Option<anyhow::Result<(RequestId, Arc<StreamSender>, BytesMut)>> {
        let covering = self.covering_subscribe_tracks(track_namespace)?;
        Some(
            messages::encode_publish_blocked(
                self.revision,
                &track_namespace.fields_from(covering.prefix_len),
                track_name,
            )
            .map(|message| (covering.request_id, covering.sender, message)),
        )
    }

    /// The peer's accepted SUBSCRIBE_TRACKS with the longest prefix of
    /// `track_namespace`, which a PUBLISH of a track there answers.
    pub(super) fn covering_subscribe_tracks(
        &self,
        track_namespace: &TrackNamespace,
    ) -> Option<CoveringSubscribeTracks> {
        self.requests()
            .incoming
            .iter()
            .filter_map(|(request_id, stream)| match &stream.kind {
                RequestStreamKind::SubscribeTracks(prefix)
                    if *stream.answer_written.borrow() && track_namespace.starts_with(prefix) =>
                {
                    Some((*request_id, stream, prefix.fields().len()))
                }
                _ => None,
            })
            .max_by_key(|(request_id, _, prefix_len)| (*prefix_len, *request_id))
            .map(|(request_id, stream, prefix_len)| CoveringSubscribeTracks {
                request_id,
                sender: stream.sender.clone(),
                prefix_len,
                option: stream.tracks.clone(),
                forward_update: stream.forward_update,
            })
    }
}
