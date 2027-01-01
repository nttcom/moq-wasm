//! Draft-18 messages a scripted peer writes raw on a request stream.

use bytes::BytesMut;

use crate::modules::moqt::{
    control_plane::{
        control_messages::messages::{
            fetch::{Fetch, FetchParams},
            parameters::location::Location,
        },
        error_codes::PublishDoneCode,
    },
    names::{TrackName, TrackNamespace},
    version::draft18::{codec, messages, parameters},
};
use crate::object::GroupOrder;

/// A GOAWAY on a request stream (§10.4); an empty URI asks for the same session.
pub(crate) fn request_go_away(new_session_uri: &str) -> BytesMut {
    messages::encode_go_away(&messages::GoAwayMessage {
        new_session_uri: new_session_uri.to_string(),
        request_id: None,
    })
    .unwrap()
}

pub(crate) fn publish_done() -> BytesMut {
    messages::encode_publish_done(PublishDoneCode::TrackEnded, 0, "done").unwrap()
}

pub(crate) fn request_update(request_id: u64, parameters: &[parameters::Parameter]) -> BytesMut {
    let mut payload = BytesMut::new();
    codec::put_vi64(&mut payload, request_id);
    parameters::put_parameters(&mut payload, parameters).unwrap();
    messages::frame(messages::REQUEST_UPDATE, &payload).unwrap()
}

/// A Standalone FETCH of groups 0 and 1.
pub(crate) fn standalone_fetch(
    request_id: u64,
    track_namespace: TrackNamespace,
    track_name: TrackName,
) -> BytesMut {
    messages::encode_fetch(&Fetch {
        request_id,
        subscriber_priority: 128,
        group_order: GroupOrder::Ascending,
        fetch_params: FetchParams::Standalone {
            track_namespace,
            track_name,
            start_location: Location {
                group_id: 0,
                object_id: 0,
            },
            end_location: Location {
                group_id: 1,
                object_id: 0,
            },
        },
        authorization_tokens: vec![],
        fill_timeout: None,
        trace_context: None,
    })
    .unwrap()
}
