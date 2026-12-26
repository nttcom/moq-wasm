use std::sync::{Arc, Weak};

use anyhow::Result;
use tokio::sync::Mutex;

use super::{OriginState, RequestKey, object_cache::CachedObject};
use crate::{
    Publisher,
    fetch::FetchHandler,
    modules::{
        executor::{self, AbortOnDrop},
        moqt::domains::session_context::SessionContext,
    },
    object::{DataStreamResetCode, GroupOrder, Location, Object, ObjectStatus},
};

pub(super) struct FetchServeTask {
    _handle: AbortOnDrop,
}

/// The response stream a cached range is served on.
pub(super) struct Response {
    pub(super) session: Arc<SessionContext>,
    pub(super) request_id: u64,
    pub(super) group_order: GroupOrder,
    /// The FETCH to answer FETCH_OK with its End Location; `None` for a fill
    /// fetch stream, which has no control message.
    pub(super) fetch: Option<(FetchHandler, Location)>,
}

impl FetchServeTask {
    /// `objects` is `None` for a range that cannot be served, which resets the
    /// stream right after its FETCH_HEADER.
    pub(super) fn run(
        state: Weak<Mutex<OriginState>>,
        request_key: RequestKey,
        response: Response,
        objects: Option<Vec<CachedObject>>,
    ) -> Self {
        let handle = executor::spawn("OriginalPublisher FETCH Serve", async move {
            let request_id = response.request_id;
            if let Err(error) = respond(response, objects).await {
                tracing::warn!(request_id, ?error, "failed to serve FETCH");
            }
            if let Some(state) = state.upgrade() {
                state.lock().await.fetches.remove(&request_key);
            }
        })
        .abort_on_drop();
        Self { _handle: handle }
    }
}

async fn respond(response: Response, objects: Option<Vec<CachedObject>>) -> Result<()> {
    if let Some((handler, end_location)) = &response.fetch {
        handler.ok(false, *end_location).await?;
    }
    let publisher = Publisher {
        session: response.session,
    };
    let sender = publisher.create_fetch_stream(response.request_id).await?;
    let Some(objects) = objects else {
        return sender.reset(DataStreamResetCode::InternalError).await;
    };
    for object in in_group_order(objects, response.group_order) {
        sender
            .send_object(&Object {
                location: object.location,
                forwarding: object.forwarding,
                publisher_priority: object.publisher_priority,
                status: ObjectStatus::Normal,
                extension_headers: object.extension_headers,
                payload: object.payload,
                ends_group: false,
            })
            .await?;
    }
    sender.close().await
}

fn in_group_order(mut objects: Vec<CachedObject>, order: GroupOrder) -> Vec<CachedObject> {
    if order == GroupOrder::Descending {
        objects.sort_by(|a, b| {
            b.location
                .group_id
                .cmp(&a.location.group_id)
                .then(a.location.object_id.cmp(&b.location.object_id))
        });
    }
    objects
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::object::{ExtensionHeaders, ForwardingPreference};

    fn object(group_id: u64, object_id: u64) -> CachedObject {
        CachedObject {
            location: Location {
                group_id,
                object_id,
            },
            forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
            publisher_priority: 128,
            extension_headers: ExtensionHeaders::default(),
            payload: Bytes::new(),
        }
    }

    fn ids(objects: Vec<CachedObject>) -> Vec<(u64, u64)> {
        objects
            .iter()
            .map(|object| (object.location.group_id, object.location.object_id))
            .collect()
    }

    #[test]
    fn descending_order_reverses_the_groups_but_keeps_the_objects_ascending() {
        // Arrange
        let objects = vec![object(7, 0), object(7, 1), object(8, 0), object(8, 1)];

        // Act
        let ascending = in_group_order(objects.clone(), GroupOrder::Ascending);
        let descending = in_group_order(objects, GroupOrder::Descending);

        // Assert
        assert_eq!(ids(ascending), [(7, 0), (7, 1), (8, 0), (8, 1)]);
        assert_eq!(ids(descending), [(8, 0), (8, 1), (7, 0), (7, 1)]);
    }
}
