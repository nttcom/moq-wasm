use crate::modules::moqt::{
    domains::connection::{Connection, IncomingObjectNotification, WireTrackAlias},
    runtime::dispatch::incoming_object::IncomingObject,
};

#[tracing::instrument(
    level = "trace",
    name = "moqt.subscription_notifier.notify",
    skip_all,
    fields(track_alias = track_alias.get())
)]
pub(crate) async fn notify(
    connection: &Connection,
    track_alias: WireTrackAlias,
    incoming_object: IncomingObject,
) {
    match connection
        .notify_incoming_object(track_alias, incoming_object)
        .await
    {
        IncomingObjectNotification::Notified => {}
        IncomingObjectNotification::Buffered {
            pending_objects,
            dropped_oldest,
        } => {
            if dropped_oldest {
                tracing::warn!(
                    track_alias = track_alias.get(),
                    pending_objects,
                    "pending incoming object buffer is full; dropping oldest object"
                );
            }
            tracing::trace!(
                track_alias = track_alias.get(),
                pending_objects,
                "buffered incoming object until track alias is registered"
            );
        }
        IncomingObjectNotification::BufferFull => {
            tracing::warn!(
                track_alias = track_alias.get(),
                "pending incoming object buffer of the connection is full; dropping object"
            );
        }
        IncomingObjectNotification::ReceiverFull => {
            tracing::warn!(
                track_alias = track_alias.get(),
                "datagrams queued for the subscription are not read; dropping datagram"
            );
        }
        IncomingObjectNotification::ReceiverClosed => {
            tracing::debug!(
                track_alias = track_alias.get(),
                "dropping incoming object: its receiver is closed"
            );
        }
        IncomingObjectNotification::Discarded => {
            tracing::trace!(
                track_alias = track_alias.get(),
                "discarding incoming object of a cancelled subscription"
            );
        }
    }
}
