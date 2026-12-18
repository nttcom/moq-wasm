use std::{
    future::poll_fn,
    sync::{Arc, Mutex},
};

#[cfg(test)]
use crate::modules::test_support::unacknowledged_steps::UnacknowledgedSteps;
use crate::modules::transport::transport_connection::BoxedSendStream;

pub(crate) type SharedSendStream = Arc<tokio::sync::Mutex<BoxedSendStream>>;

/// Closing a QUIC connection discards unacknowledged stream data (RFC 9000 §10.2).
#[derive(Clone, Debug, Default)]
pub(crate) struct UnacknowledgedStreams {
    streams: Arc<Mutex<Vec<SharedSendStream>>>,
    #[cfg(test)]
    pub(crate) steps: UnacknowledgedSteps,
}

impl UnacknowledgedStreams {
    pub(crate) fn hold(&self, stream: SharedSendStream) {
        let mut streams = self.streams.lock().expect("unacknowledged streams lock");
        streams.retain(|held| !is_acknowledged(held));
        streams.push(stream);
    }

    pub(crate) async fn acknowledged(&self) {
        let streams =
            std::mem::take(&mut *self.streams.lock().expect("unacknowledged streams lock"));
        #[cfg(test)]
        let _awaiting = self.steps.track_awaiting();
        #[cfg(test)]
        let tracked = streams.clone();
        #[cfg(not(test))]
        let tracked: Vec<SharedSendStream> = Vec::new();
        for (processed, stream) in streams.into_iter().enumerate() {
            self.set_awaiting(tracked.as_slice(), processed);
            wait_stopped(stream).await;
            self.after_stream().await;
        }
    }

    #[cfg(test)]
    fn set_awaiting(&self, tracked: &[SharedSendStream], processed: usize) {
        self.steps.set_awaiting(tracked[processed..].to_vec());
    }

    #[cfg(not(test))]
    fn set_awaiting(&self, _tracked: &[SharedSendStream], _processed: usize) {}

    #[cfg(test)]
    async fn after_stream(&self) {
        self.steps.before().await;
    }

    #[cfg(not(test))]
    async fn after_stream(&self) {}
}

async fn wait_stopped(stream: SharedSendStream) {
    let mut stream = stream.lock().await;
    poll_fn(|cx| stream.poll_stopped(cx).map(|_| ())).await;
}

#[cfg(test)]
mod model_based_tests;

fn is_acknowledged(stream: &SharedSendStream) -> bool {
    let Ok(mut stream) = stream.try_lock() else {
        return false;
    };
    stream.is_stopped()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::BytesMut;

    use super::*;
    use crate::DEFAULT_VERSIONS;
    use crate::modules::{
        moqt::{data_plane::stream::stream_sender::StreamSender, version::application_protocols},
        test_support::{connect_transports, connect_transports_for, within},
    };

    #[tokio::test]
    async fn holding_a_stream_forgets_the_ones_already_acknowledged() {
        // Arrange
        let protocols = application_protocols(DEFAULT_VERSIONS).unwrap();
        let (client, _server) = connect_transports(
            "unacknowledged-streams",
            "moqt",
            "",
            protocols.clone(),
            protocols,
        )
        .await;
        let unacknowledged = UnacknowledgedStreams::default();
        let first = StreamSender::held_until_acknowledged(
            client.open_uni().await.unwrap(),
            &unacknowledged,
        );
        first.send(&BytesMut::from(&b"first"[..])).await.unwrap();
        first.close().await.unwrap();
        let held = unacknowledged.streams.lock().unwrap()[0].clone();
        within(async {
            while !is_acknowledged(&held) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        drop(held);
        let second = StreamSender::held_until_acknowledged(
            client.open_uni().await.unwrap(),
            &unacknowledged,
        );

        // Act
        second.close().await.unwrap();

        // Assert: only the second stream is held
        assert_eq!(unacknowledged.streams.lock().unwrap().len(), 1);
    }

    async fn stopped_wakes_after_the_next_close(scheme: &str) -> bool {
        // Arrange
        let (client, _server) = connect_transports_for(
            &format!("unacknowledged-wake-{scheme}"),
            scheme,
            crate::Version::Draft18,
        )
        .await;
        let unacknowledged = UnacknowledgedStreams::default();
        let first = Arc::new(StreamSender::held_until_acknowledged(
            client.open_uni().await.unwrap(),
            &unacknowledged,
        ));
        let second = StreamSender::held_until_acknowledged(
            client.open_uni().await.unwrap(),
            &unacknowledged,
        );
        first.send(&BytesMut::from(&b"first"[..])).await.unwrap();
        second.send(&BytesMut::from(&b"second"[..])).await.unwrap();
        first.close().await.unwrap();
        let waiting = first.clone();
        let stopped = tokio::spawn(async move { waiting.stopped().await });
        tokio::task::yield_now().await;

        // Act
        second.close().await.unwrap();
        let woken = tokio::time::timeout(Duration::from_secs(2), stopped).await;

        // Assert
        matches!(woken, Ok(Ok(None)))
    }

    #[tokio::test]
    async fn a_task_awaiting_a_quic_stream_is_woken_after_the_next_close() {
        // Act / Assert
        assert!(stopped_wakes_after_the_next_close("moqt").await);
    }

    #[tokio::test]
    async fn a_task_awaiting_a_webtransport_stream_is_woken_after_the_next_close() {
        // Act / Assert
        assert!(stopped_wakes_after_the_next_close("https").await);
    }
}
