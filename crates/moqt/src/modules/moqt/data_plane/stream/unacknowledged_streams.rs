use std::{
    future::poll_fn,
    sync::{Arc, Mutex},
};

use crate::modules::transport::transport_connection::BoxedSendStream;

pub(crate) type SharedSendStream = Arc<tokio::sync::Mutex<BoxedSendStream>>;

/// Closing a QUIC connection discards unacknowledged stream data (RFC 9000 §10.2).
#[derive(Clone, Debug, Default)]
pub(crate) struct UnacknowledgedStreams(Arc<Mutex<Vec<SharedSendStream>>>);

impl UnacknowledgedStreams {
    pub(crate) fn hold(&self, stream: SharedSendStream) {
        let mut streams = self.0.lock().expect("unacknowledged streams lock");
        streams.retain(|held| !is_acknowledged(held));
        streams.push(stream);
    }

    pub(crate) async fn acknowledged(&self) {
        let streams = std::mem::take(&mut *self.0.lock().expect("unacknowledged streams lock"));
        for stream in streams {
            let mut stream = stream.lock().await;
            poll_fn(|cx| stream.poll_stopped(cx).map(|_| ())).await;
        }
    }
}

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
        let held = unacknowledged.0.lock().unwrap()[0].clone();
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
        assert_eq!(unacknowledged.0.lock().unwrap().len(), 1);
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
