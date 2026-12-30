use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    task::{Context, Poll, Wake, Waker},
};

use tokio::sync::Notify;

#[cfg(test)]
use crate::modules::test_support::unacknowledged_steps::UnacknowledgedSteps;
use crate::modules::transport::{
    transport_connection::BoxedSendStream, transport_send_stream::TransportSendError,
};

#[derive(Clone, Debug)]
pub(crate) struct SharedSendStream {
    pub(crate) stream: Arc<tokio::sync::Mutex<BoxedSendStream>>,
    waiters: Arc<Waiters>,
}

/// The waker every `poll_stopped` of one stream gets. A transport keeps only
/// the last waker, so a task's own would replace another waiting task's.
#[derive(Debug, Default)]
struct Waiters(Notify);

impl Wake for Waiters {
    fn wake(self: Arc<Self>) {
        self.0.notify_waiters();
    }
}

impl SharedSendStream {
    // `Arc`, not `Rc`: native builds share the stream across threads, while on
    // wasm32 `BoxedSendStream` is not `Send`.
    #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
    pub(crate) fn new(stream: BoxedSendStream) -> Self {
        Self {
            stream: Arc::new(tokio::sync::Mutex::new(stream)),
            waiters: Arc::default(),
        }
    }

    pub(crate) async fn reset(&self, error_code: u64) -> Result<(), TransportSendError> {
        self.stream.lock().await.reset(error_code).await?;
        // QUIC wakes no waiter for a reset, not even once it is acknowledged.
        self.waiters.0.notify_waiters();
        Ok(())
    }

    /// `poll_stopped` as a future any number of tasks can await. The stream is
    /// not locked between polls.
    pub(crate) async fn stopped(&self) -> Option<u64> {
        let waker = Waker::from(self.waiters.clone());
        loop {
            let woken = self.waiters.0.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let polled = self
                .stream
                .lock()
                .await
                .poll_stopped(&mut Context::from_waker(&waker));
            if let Poll::Ready(code) = polled {
                return code;
            }
            woken.await;
        }
    }
}

/// Streams `hold` checks for each one it adds. One pass over a list of n
/// streams then takes n/2 calls, which add n/2 streams, so the list stays
/// within twice the most streams that were unacknowledged at once. With one
/// check, a stream the peer never reads would make the list grow without bound.
const CHECKS_PER_HOLD: usize = 2;

/// Closing a QUIC connection discards unacknowledged stream data (RFC 9000 §10.2).
#[derive(Clone, Debug, Default)]
pub(crate) struct UnacknowledgedStreams {
    /// Oldest checked first.
    streams: Arc<Mutex<VecDeque<SharedSendStream>>>,
    #[cfg(test)]
    pub(crate) steps: UnacknowledgedSteps,
}

impl UnacknowledgedStreams {
    pub(crate) fn hold(&self, stream: SharedSendStream) {
        let mut streams = self.streams.lock().expect("unacknowledged streams lock");
        for _ in 0..CHECKS_PER_HOLD.min(streams.len()) {
            if let Some(checked) = streams.pop_front()
                && !is_acknowledged(&checked)
            {
                streams.push_back(checked);
            }
        }
        streams.push_back(stream);
    }

    pub(crate) async fn acknowledged(&self) {
        let streams = Vec::from(std::mem::take(
            &mut *self.streams.lock().expect("unacknowledged streams lock"),
        ));
        #[cfg(test)]
        let _awaiting = self.steps.track_awaiting();
        #[cfg(test)]
        let tracked = streams.clone();
        #[cfg(not(test))]
        let tracked: Vec<SharedSendStream> = Vec::new();
        for (processed, stream) in streams.into_iter().enumerate() {
            self.set_awaiting(tracked.as_slice(), processed);
            stream.stopped().await;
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

#[cfg(test)]
mod model_based_tests;

fn is_acknowledged(stream: &SharedSendStream) -> bool {
    let Ok(mut stream) = stream.stream.try_lock() else {
        return false;
    };
    stream.is_stopped()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::BytesMut;
    use proptest::{prelude::*, sample::Index};

    use super::model_based_tests::{FakeSendStream, ModelStream};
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

    #[tokio::test]
    async fn holding_a_stream_keeps_the_ones_not_acknowledged_yet() {
        // Arrange
        let (client, _server) =
            connect_transports_for("unacknowledged-kept", "moqt", crate::Version::Draft18).await;
        let unacknowledged = UnacknowledgedStreams::default();
        let first = StreamSender::held_until_acknowledged(
            client.open_uni().await.unwrap(),
            &unacknowledged,
        );
        let second = StreamSender::held_until_acknowledged(
            client.open_uni().await.unwrap(),
            &unacknowledged,
        );

        // Act: neither close yields, so no acknowledgement is read in between
        first.close().await.unwrap();
        second.close().await.unwrap();

        // Assert
        assert_eq!(unacknowledged.streams.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_reset_ends_the_wait_for_a_closed_stream_s_acknowledgement() {
        for scheme in ["moqt", "https"] {
            // Arrange
            let (client, _server) = connect_transports_for(
                &format!("unacknowledged-reset-closed-{scheme}"),
                scheme,
                crate::Version::Draft18,
            )
            .await;
            let unacknowledged = UnacknowledgedStreams::default();
            let sender = StreamSender::held_until_acknowledged(
                client.open_uni().await.unwrap(),
                &unacknowledged,
            );
            sender.send(&BytesMut::from(&b"object"[..])).await.unwrap();

            // Act: neither call yields, so no acknowledgement is read in between
            sender.close().await.unwrap();
            sender.reset(7).await.unwrap();

            // Assert
            within(unacknowledged.acknowledged()).await;
        }
    }

    #[tokio::test]
    async fn a_reset_wakes_a_task_already_waiting_for_the_stream_s_end() {
        for scheme in ["moqt", "https"] {
            // Arrange
            let (client, _server) = connect_transports_for(
                &format!("unacknowledged-reset-waiting-{scheme}"),
                scheme,
                crate::Version::Draft18,
            )
            .await;
            let sender = StreamSender::new(client.open_uni().await.unwrap());
            let mut stopped = std::pin::pin!(sender.stopped());
            assert!(futures::poll!(stopped.as_mut()).is_pending(), "{scheme}");

            // Act
            sender.reset(7).await.unwrap();

            // Assert
            assert_eq!(within(stopped).await, None, "{scheme}");
        }
    }

    #[derive(Debug, Clone)]
    enum Step {
        Close,
        Acknowledge(Index),
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            Just(Step::Close),
            any::<Index>().prop_map(Step::Acknowledge),
        ]
    }

    proptest! {
        #[test]
        fn every_unacknowledged_stream_is_held_in_a_list_bounded_by_their_peak(
            first_is_never_acknowledged: bool,
            steps in prop::collection::vec(step(), 0..200),
        ) {
            // Arrange
            let unacknowledged = UnacknowledgedStreams::default();
            let mut pending = Vec::new();
            let mut closed = 0;
            let mut peak = 0;

            for step in steps {
                // Act
                match step {
                    Step::Close => {
                        let (fake, state) = FakeSendStream::new();
                        let stream = SharedSendStream::new(Box::new(fake));
                        unacknowledged.hold(stream.clone());
                        let acknowledgeable = closed > 0 || !first_is_never_acknowledged;
                        pending.push((stream, state, acknowledgeable));
                        closed += 1;
                        peak = peak.max(pending.len());
                    }
                    Step::Acknowledge(index) => {
                        let acknowledgeable: Vec<usize> =
                            (0..pending.len()).filter(|&i| pending[i].2).collect();
                        if !acknowledgeable.is_empty() {
                            let (_, state, _) = pending.remove(*index.get(&acknowledgeable));
                            state.lock().unwrap().state = ModelStream::Acked;
                        }
                    }
                }

                // Assert
                let held = unacknowledged.streams.lock().unwrap();
                for (stream, ..) in &pending {
                    prop_assert!(held.iter().any(|held| Arc::ptr_eq(&held.stream, &stream.stream)));
                }
                prop_assert!(held.len() <= 2 * peak, "{} held, peak {peak}", held.len());
            }
        }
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
