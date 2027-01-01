use std::{
    future::Future,
    sync::{Arc, Weak},
};

use anyhow::{Context, Result};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::Placement;
use crate::{
    Publisher, TrackWriter,
    modules::{
        executor::{self, JoinHandle},
        moqt::domains::{
            connection::{Connection, LogicalRequestId},
            session_context::{PublishDoneInfo, SessionContext},
        },
    },
    object::{Location, Object},
};

pub(super) struct OutletSendTask {
    command_sender: mpsc::UnboundedSender<OutletCommand>,
    cancellation: CancellationToken,
    _join_handle: JoinHandle,
}

enum OutletCommand {
    Send {
        placement: Placement,
        object: Object,
        end_group: bool,
        reply: oneshot::Sender<Result<bool>>,
    },
    LeaveGroup {
        group_id: u64,
    },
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
        session: Arc<SessionContext>,
        connection: Weak<Connection>,
        request_id: LogicalRequestId,
    ) -> Self {
        let (command_sender, command_receiver) = mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let join_handle = executor::spawn(
            "OriginalPublisher Outlet Send",
            serve(
                writer,
                session,
                connection,
                request_id,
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
        object: Object,
        end_group: bool,
    ) -> impl Future<Output = Result<bool>> + use<> {
        let (reply, sent) = oneshot::channel();
        self.queue(OutletCommand::Send {
            placement,
            object,
            end_group,
            reply,
        });
        async move { sent.await.unwrap_or(Ok(false)) }
    }

    pub(super) fn leave_group(&self, group_id: u64) {
        self.queue(OutletCommand::LeaveGroup { group_id });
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
    session: Arc<SessionContext>,
    connection: Weak<Connection>,
    request_id: LogicalRequestId,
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
                object,
                end_group,
                reply,
            } => {
                writer.set_publisher_priority(object.publisher_priority);
                let send = send(&mut writer, placement, object, end_group);
                let Some(result) = cancellation.run_until_cancelled(send).await else {
                    break;
                };
                let _ = reply.send(result);
            }
            OutletCommand::LeaveGroup { group_id } => writer.leave_group(group_id).await,
            OutletCommand::EndGroup { done } => {
                let _ = done.send(writer.end_group().await);
            }
            OutletCommand::End { done } => {
                let _ = done.send(end(writer, session, &connection, request_id).await);
                return;
            }
        }
    }
    writer.cancel().await;
}

async fn send(
    writer: &mut TrackWriter,
    placement: Placement,
    object: Object,
    end_group: bool,
) -> Result<bool> {
    let Location {
        group_id,
        object_id,
    } = placement.location;
    if end_group {
        writer
            .write_group_at(
                group_id,
                placement.prior_group_id_gap,
                object.payload,
                object.extension_headers,
            )
            .await
            .context("send group")?;
        return Ok(true);
    }
    if placement.starts_group {
        writer
            .start_numbered_group(group_id, placement.prior_group_id_gap)
            .await
            .context("start group")?;
    } else if writer.abandoned_group_id() == Some(group_id) {
        writer
            .join_group_at(group_id, object_id)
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

/// Finishes the open group before PUBLISH_DONE, which draft-14 §9.12 forbids
/// until every stream of the subscription is closed.
async fn end(
    writer: TrackWriter,
    session: Arc<SessionContext>,
    connection: &Weak<Connection>,
    request_id: LogicalRequestId,
) -> Result<()> {
    let opened_streams = writer.opened_streams();
    if let Err(error) = writer.finish().await {
        tracing::debug!(?error, "open group could not be finished");
    }
    let Some((connection, wire_request_id)) = connection
        .upgrade()
        .and_then(|connection| Some((connection.clone(), connection.wire_request_id(request_id)?)))
    else {
        return Ok(());
    };
    Publisher { session }
        .publish_done_on(
            &connection,
            request_id,
            wire_request_id,
            PublishDoneInfo::track_ended(),
            opened_streams,
        )
        .await
}

#[cfg(test)]
mod model_based_tests;
