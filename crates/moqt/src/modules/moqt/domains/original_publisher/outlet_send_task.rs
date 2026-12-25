use std::future::Future;

use anyhow::{Context, Result};
use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{OutgoingObject, Placement};
use crate::{
    Publisher, Subscription, TrackWriter,
    modules::{
        executor::{self, JoinHandle},
        moqt::control_plane::error_codes::PublishDoneCode,
    },
    object::{ExtensionHeaders, Location},
};

pub(super) struct OutletSendTask {
    command_sender: mpsc::UnboundedSender<OutletCommand>,
    cancellation: CancellationToken,
    _join_handle: JoinHandle,
}

#[derive(Clone)]
pub(super) enum Payload {
    Object(OutgoingObject),
    Group {
        payload: Bytes,
        extension_headers: ExtensionHeaders,
    },
}

enum OutletCommand {
    Send {
        placement: Placement,
        payload: Payload,
        publisher_priority: u8,
        reply: oneshot::Sender<Result<bool>>,
    },
    LeaveGroup,
    EndGroup {
        done: oneshot::Sender<Result<()>>,
    },
    End {
        done: oneshot::Sender<Result<()>>,
    },
}

impl OutletSendTask {
    pub(super) fn run(
        writer: TrackWriter,
        publisher: Publisher,
        subscription: Subscription,
    ) -> Self {
        let (command_sender, command_receiver) = mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let join_handle = executor::spawn(
            "OriginalPublisher Outlet Send",
            serve(
                writer,
                publisher,
                subscription,
                command_receiver,
                cancellation.clone(),
            ),
        );
        Self {
            command_sender,
            cancellation,
            _join_handle: join_handle,
        }
    }

    pub(super) fn send(
        &self,
        placement: Placement,
        payload: Payload,
        publisher_priority: u8,
    ) -> impl Future<Output = Result<bool>> + use<> {
        let (reply, sent) = oneshot::channel();
        self.queue(OutletCommand::Send {
            placement,
            payload,
            publisher_priority,
            reply,
        });
        async move { sent.await.unwrap_or(Ok(false)) }
    }

    pub(super) fn leave_group(&self) {
        self.queue(OutletCommand::LeaveGroup);
    }

    pub(super) fn end_group(&self) -> impl Future<Output = Result<()>> + use<> {
        let (done, ended) = oneshot::channel();
        self.queue(OutletCommand::EndGroup { done });
        async move { ended.await.unwrap_or(Ok(())) }
    }

    pub(super) fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub(super) fn end(&self) -> impl Future<Output = Result<()>> + use<> {
        let (done, ended) = oneshot::channel();
        self.queue(OutletCommand::End { done });
        async move { ended.await.unwrap_or(Ok(())) }
    }

    fn queue(&self, command: OutletCommand) {
        let _ = self.command_sender.send(command);
    }
}

async fn serve(
    mut writer: TrackWriter,
    publisher: Publisher,
    subscription: Subscription,
    mut command_receiver: mpsc::UnboundedReceiver<OutletCommand>,
    cancellation: CancellationToken,
) {
    while let Some(command) = cancellation
        .run_until_cancelled(command_receiver.recv())
        .await
        .flatten()
    {
        match command {
            OutletCommand::Send {
                placement,
                payload,
                publisher_priority,
                reply,
            } => {
                writer.set_publisher_priority(publisher_priority);
                let send = send(&mut writer, placement, payload);
                let Some(result) = cancellation.run_until_cancelled(send).await else {
                    break;
                };
                let _ = reply.send(result);
            }
            OutletCommand::LeaveGroup => writer.abandon_group(),
            OutletCommand::EndGroup { done } => {
                let _ = done.send(writer.end_group().await);
            }
            OutletCommand::End { done } => {
                let _ = done.send(end(writer, &publisher, &subscription).await);
                return;
            }
        }
    }
    writer.cancel().await;
}

async fn send(writer: &mut TrackWriter, placement: Placement, payload: Payload) -> Result<bool> {
    match payload {
        Payload::Object(object) => send_placed(writer, placement, object).await,
        Payload::Group {
            payload,
            extension_headers,
        } => {
            writer
                .write_group_at(
                    placement.location.group_id,
                    placement.prior_group_id_gap,
                    payload,
                    extension_headers,
                )
                .await
                .context("send group")?;
            Ok(true)
        }
    }
}

async fn send_placed(
    writer: &mut TrackWriter,
    placement: Placement,
    object: OutgoingObject,
) -> Result<bool> {
    let Location {
        group_id,
        object_id,
    } = placement.location;
    if placement.starts_group {
        writer
            .start_numbered_group(group_id, placement.prior_group_id_gap)
            .await
            .context("start group")?;
    } else if writer.abandoned_group_id() == Some(group_id) {
        writer
            .rejoin_group_at(object_id)
            .await
            .context("rejoin group")?;
    } else if writer.current_group_id() != Some(group_id) {
        // The writer already opened this group and left it, as after a stopped
        // stream. One it never opened, such as a group started in Forward
        // State 0, is joined here.
        if writer.next_group_id().is_none_or(|next| group_id < next) {
            return Ok(false);
        }
        writer
            .join_group_at(group_id, object_id)
            .await
            .context("join group")?;
    }
    writer
        .write_with_extension_headers(object.payload, object.extension_headers)
        .await
        .context("send subgroup object")?;
    Ok(true)
}

/// Finishes the open group before PUBLISH_DONE, which draft-18 §10.11 forbids
/// until every stream of the subscription is closed.
async fn end(
    writer: TrackWriter,
    publisher: &Publisher,
    subscription: &Subscription,
) -> Result<()> {
    let opened_streams = writer.opened_streams();
    if let Err(error) = writer.finish().await {
        tracing::debug!(?error, "open group could not be finished");
    }
    publisher
        .publish_done(
            subscription,
            PublishDoneCode::TrackEnded,
            opened_streams,
            "track ended".to_string(),
        )
        .await
}

#[cfg(test)]
mod model_based_tests;
