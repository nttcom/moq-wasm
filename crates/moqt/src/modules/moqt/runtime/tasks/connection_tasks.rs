use std::sync::Arc;

use tracing::Span;

use crate::modules::{
    executor::AbortOnDrop,
    moqt::{
        domains::{connection::Connection, session_context::SessionContext},
        runtime::tasks::{
            datagram_receive_task::DatagramReceiveTask, disconnect_watch_task::DisconnectWatchTask,
            end_object_sinks::EndObjectSinks, publish_done_expiry_task::PublishDoneExpiryTask,
            uni_stream_receive_task::UniStreamReceiveTask,
        },
        version::ControlReceiver,
    },
};

pub(crate) struct ConnectionTasks {
    _control_message_receive_task: AbortOnDrop,
    datagram_receive_task: AbortOnDrop,
    uni_stream_receive_task: AbortOnDrop,
    _disconnect_watch_task: AbortOnDrop,
    _publish_done_expiry_task: AbortOnDrop,
    _end_object_sinks: Option<Arc<EndObjectSinks>>,
}

impl ConnectionTasks {
    /// Ends the tasks of a closed connection but the two receive tasks, which
    /// end by themselves once they delivered what the transport still holds.
    pub(crate) fn drain(self) {
        self.datagram_receive_task.detach();
        self.uni_stream_receive_task.detach();
    }

    pub(crate) fn run(
        session: &Arc<SessionContext>,
        connection: &Arc<Connection>,
        control_receiver: ControlReceiver,
        session_span: &Span,
    ) -> Self {
        let (publish_done_sender, publish_done_receiver) = tokio::sync::mpsc::unbounded_channel();
        let (control_task, early_streams) = control_receiver.spawn(
            Arc::downgrade(session),
            Arc::downgrade(connection),
            publish_done_sender,
            session_span.clone(),
        );
        // On wasm32 the browser transport is !Send, as in `Connection::shared`.
        #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
        let end_object_sinks = Arc::new(EndObjectSinks {
            connection: connection.clone(),
        });
        Self {
            _control_message_receive_task: control_task.abort_on_drop(),
            datagram_receive_task: DatagramReceiveTask::run(
                end_object_sinks.clone(),
                session_span.clone(),
            )
            .abort_on_drop(),
            uni_stream_receive_task: UniStreamReceiveTask::run(
                end_object_sinks.clone(),
                early_streams,
                session_span.clone(),
            )
            .abort_on_drop(),
            _disconnect_watch_task: DisconnectWatchTask::run(
                connection.clone(),
                session_span.clone(),
            )
            .abort_on_drop(),
            _publish_done_expiry_task: PublishDoneExpiryTask::run(
                publish_done_receiver,
                Arc::downgrade(session),
                Arc::downgrade(connection),
                session_span.clone(),
            )
            .abort_on_drop(),
            _end_object_sinks: session.follows_go_away().then_some(end_object_sinks),
        }
    }
}
