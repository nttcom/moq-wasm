//! The messages the scripted peer writes.

use bytes::BytesMut;

use super::model::{K_FETCH, K_PUB, K_PUB_NS, K_SUB, K_SUB_NS, K_SUB_TRACKS, K_TS};
use crate::modules::{
    moqt::{
        control_plane::{
            control_messages::messages::{
                fetch::{Fetch, FetchParams},
                parameters::{content_exists::ContentExists, location::Location},
                publish::Publish,
                publish_namespace::PublishNamespace,
                subscribe::Subscribe,
                subscribe_namespace::SubscribeNamespace,
            },
            error_codes::{PublishDoneCode, RequestErrorCode},
        },
        names::{TrackName, TrackNamespace},
        version::draft18::messages,
    },
    test_support::mandatory_track_properties,
};
use crate::{object::GroupOrder, subscribe::FilterType};

pub(super) fn track_namespace() -> TrackNamespace {
    TrackNamespace::from(["ns"])
}

pub(super) fn track_name() -> TrackName {
    TrackName::from("track")
}

/// The first message of a request of `kind`. A refused one names a reserved or
/// session-level namespace, or is a PUBLISH with a Mandatory Track Property;
/// the returned code answers it.
pub(super) fn request(
    kind: u64,
    request_id: u64,
    refused: bool,
) -> (BytesMut, Option<RequestErrorCode>) {
    let unknown_property = refused && kind == K_PUB && request_id == 2;
    let namespace = match (refused && !unknown_property, request_id) {
        (false, _) => track_namespace(),
        (true, 0) => TrackNamespace::from([".session", "ns"]),
        (true, _) => TrackNamespace::from([".", "ns"]),
    };
    let refusal = refused.then_some(if unknown_property {
        RequestErrorCode::UnsupportedExtension
    } else {
        RequestErrorCode::TrackDoesNotExist
    });
    let subscribe = Subscribe {
        request_id,
        track_namespace: namespace.clone(),
        track_name: track_name(),
        subscriber_priority: 128,
        group_order: GroupOrder::Ascending,
        forward: true,
        filter_type: FilterType::LargestObject,
        authorization_tokens: vec![],
        delivery_timeout: None,
        rendezvous_timeout: None,
        trace_context: None,
        new_group_request: None,
    };
    let namespaces = SubscribeNamespace::new(request_id, namespace.clone(), vec![]);
    let message = match kind {
        K_SUB => messages::encode_subscribe(&subscribe),
        K_TS => messages::encode_track_status(&subscribe),
        K_PUB => messages::encode_publish(&Publish {
            request_id,
            track_namespace_tuple: namespace,
            track_name: track_name(),
            track_alias: 1,
            content_exists: ContentExists::False,
            forward: true,
            authorization_tokens: vec![],
            track_properties: if unknown_property {
                mandatory_track_properties()
            } else {
                Default::default()
            },
            trace_context: None,
        }),
        K_FETCH => messages::encode_fetch(&Fetch {
            request_id,
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            fetch_params: FetchParams::Standalone {
                track_namespace: namespace,
                track_name: track_name(),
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
        }),
        K_PUB_NS => messages::encode_publish_namespace(&PublishNamespace::new(
            request_id,
            namespace,
            vec![],
        )),
        K_SUB_NS => messages::encode_subscribe_namespace(&namespaces),
        K_SUB_TRACKS => messages::encode_subscribe_tracks(&namespaces, true),
        other => panic!("unknown kind {other}"),
    };
    (message.unwrap(), refusal)
}

/// A REQUEST_UPDATE with no parameters.
pub(super) fn request_update(request_id: u64) -> BytesMut {
    let request_id = u8::try_from(request_id).expect("a one-byte vi64");
    messages::frame(messages::REQUEST_UPDATE, &[request_id, 0]).unwrap()
}

pub(super) fn go_away(with_uri: bool) -> BytesMut {
    let new_session_uri = if with_uri { "moqt://elsewhere" } else { "" };
    messages::encode_go_away(&messages::GoAwayMessage {
        new_session_uri: new_session_uri.to_string(),
        request_id: None,
    })
    .unwrap()
}

pub(super) fn publish_done() -> BytesMut {
    messages::encode_publish_done(PublishDoneCode::TrackEnded, 0, "done").unwrap()
}

/// A SUBSCRIBE_OK that does not decode.
pub(super) fn undecodable() -> BytesMut {
    messages::frame(messages::SUBSCRIBE_OK, &[]).unwrap()
}

/// A message that decodes and does not belong on a stream of `kind`, where a
/// PUBLISH stream does take a REQUEST_OK.
pub(super) fn unexpected(kind: u64) -> BytesMut {
    if kind == K_PUB {
        request(K_SUB, 0, false).0
    } else {
        messages::frame(messages::REQUEST_OK, &[0]).unwrap()
    }
}
