use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use moqt::{
    TrackNamespace, client,
    executor::{self, AbortOnDrop},
};
use tokio::time::Instant;

use super::remote_broadcast::RemoteBroadcast;
use crate::Session;

type NamespaceFilter = Arc<dyn Fn(&[String]) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct WatchOptions {
    /// Takes only the namespaces it returns `true` for.
    pub filter: Option<NamespaceFilter>,
    /// `watch_broadcasts` returns once no namespace has been published for
    /// this long, counted from the start or from the last withdrawal.
    pub empty_timeout: Option<Duration>,
}

/// Spawn `handler` for each remote namespace published under `prefix` (including those already published, skipping this session's own).
/// Withdrawal aborts the task; republishing starts a new one; handler errors are logged.
///
/// Returns when the session ends or `options.empty_timeout` elapses, aborting all tasks on return/drop.
/// Fails if `SUBSCRIBE_NAMESPACE` is rejected.
pub async fn watch_broadcasts<H, F>(
    session: &Session,
    prefix: &[impl AsRef<str>],
    options: WatchOptions,
    handler: H,
) -> anyhow::Result<()>
where
    H: Fn(RemoteBroadcast) -> F,
    F: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let client = session.client().clone();
    let prefix: Vec<&str> = prefix.iter().map(AsRef::as_ref).collect();
    let watch = client.watch_namespaces(&prefix).await?;
    let mut running: HashMap<Vec<String>, HandlerTask> = HashMap::new();
    let empty_deadline = || {
        options
            .empty_timeout
            .map(|timeout| Instant::now() + timeout)
    };
    let mut empty_until = empty_deadline();
    loop {
        let next = watch.next();
        let event = match empty_until.filter(|_| running.is_empty()) {
            Some(deadline) => match tokio::time::timeout_at(deadline, next).await {
                Ok(event) => event,
                Err(_) => return Ok(()),
            },
            None => next.await,
        };
        let Some(event) = event else {
            return Ok(());
        };
        // A broadcast's namespace is text, so no handler takes other bytes.
        let Some(fields) = event.namespace.utf8_fields() else {
            tracing::debug!(track_namespace = %event.namespace, "non-UTF-8 namespace skipped");
            continue;
        };
        let namespace: Vec<String> = fields.into_iter().map(str::to_owned).collect();
        if skips(&client, &options, &namespace) {
            continue;
        }
        running.remove(&namespace);
        if event.active {
            let broadcast = RemoteBroadcast::new(client.clone(), namespace.clone());
            let task = HandlerTask::run(handler(broadcast), event.namespace);
            running.insert(namespace, task);
        } else if running.is_empty() {
            empty_until = empty_deadline();
        }
    }
}

fn skips(client: &client::Session, options: &WatchOptions, namespace: &[String]) -> bool {
    client.announces(namespace)
        || options
            .filter
            .as_ref()
            .is_some_and(|filter| !filter(namespace))
}

struct HandlerTask {
    _join_handle: AbortOnDrop,
}

impl HandlerTask {
    fn run(
        handler: impl Future<Output = anyhow::Result<()>> + Send + 'static,
        track_namespace: TrackNamespace,
    ) -> Self {
        let join_handle = executor::spawn("moq-wasm-broadcast-handler", async move {
            if let Err(error) = handler.await {
                tracing::warn!(error = %format!("{error:#}"), %track_namespace, "broadcast handler failed");
            }
        })
        .abort_on_drop();
        Self {
            _join_handle: join_handle,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        sync::{Mutex, mpsc as std_mpsc},
    };

    use tokio::sync::mpsc;

    use super::*;
    use crate::test_support::{TEST_TIMEOUT, TestRelay};

    struct Dropped(mpsc::UnboundedSender<bool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            let _ = self.0.send(true);
        }
    }

    struct HeldDrop {
        namespace: String,
        events: mpsc::UnboundedSender<String>,
        hold: Option<std_mpsc::Receiver<()>>,
    }

    impl Drop for HeldDrop {
        fn drop(&mut self) {
            let _ = self.events.send(format!("drop {}", self.namespace));
            if let Some(hold) = self.hold.take() {
                let _ = hold.recv();
            }
        }
    }

    fn held_handler(
        events: mpsc::UnboundedSender<String>,
        hold: Arc<Mutex<Option<std_mpsc::Receiver<()>>>>,
    ) -> impl Fn(RemoteBroadcast) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        move |broadcast| {
            let namespace = broadcast.namespace().join("/");
            let _ = events.send(format!("start {namespace}"));
            let hold = if namespace == "anon/room" {
                hold.lock().unwrap().take()
            } else {
                None
            };
            let events = events.clone();
            Box::pin(async move {
                let _guard = HeldDrop {
                    namespace,
                    events,
                    hold,
                };
                std::future::pending::<()>().await;
                Ok(())
            })
        }
    }

    async fn next_event(receiver: &mut mpsc::UnboundedReceiver<String>) -> String {
        tokio::time::timeout(TEST_TIMEOUT, receiver.recv())
            .await
            .expect("no event arrived")
            .expect("the event channel closed")
    }

    #[tokio::test]
    async fn a_handler_runs_for_each_namespace_but_the_sessions_own() {
        // Arrange
        let mut relay = TestRelay::spawn("watch-own");
        let session = Arc::new(relay.connect().await);
        let (namespace_sender, mut namespace_receiver) = mpsc::unbounded_channel();
        let watching = session.clone();
        let _watch = tokio::spawn(async move {
            watch_broadcasts(&watching, &["anon"], WatchOptions::default(), |broadcast| {
                let namespace_sender = namespace_sender.clone();
                async move {
                    let _ = namespace_sender.send(broadcast.namespace().join("/"));
                    Ok(())
                }
            })
            .await
        });
        assert_eq!(relay.next_request().await, "SUBSCRIBE_NAMESPACE anon");

        // Act
        let _own = session.announce(&["anon", "own"]).await.unwrap();
        relay.next_request().await;
        relay.publish_namespace("anon/remote").await;
        let first = tokio::time::timeout(TEST_TIMEOUT, namespace_receiver.recv()).await;
        let second =
            tokio::time::timeout(Duration::from_millis(200), namespace_receiver.recv()).await;

        // Assert: no handler ran for anon/own, which the relay echoed back
        assert_eq!(first.unwrap().as_deref(), Some("anon/remote"));
        assert!(second.is_err(), "{second:?}");
    }

    #[tokio::test]
    async fn a_namespace_with_a_field_outside_utf8_runs_no_handler() {
        // Arrange
        let mut relay = TestRelay::spawn("watch-non-utf8");
        let session = Arc::new(relay.connect().await);
        let (namespace_sender, mut namespace_receiver) = mpsc::unbounded_channel();
        let watching = session.clone();
        let _watch = tokio::spawn(async move {
            watch_broadcasts(&watching, &["anon"], WatchOptions::default(), |broadcast| {
                let namespace_sender = namespace_sender.clone();
                async move {
                    let _ = namespace_sender.send(broadcast.namespace().join("/"));
                    Ok(())
                }
            })
            .await
        });
        relay.next_request().await;

        // Act
        relay
            .publish_track_namespace(TrackNamespace::from_fields([&b"anon"[..], b"\xff"]))
            .await;
        relay.publish_namespace("anon/remote").await;
        let first = tokio::time::timeout(TEST_TIMEOUT, namespace_receiver.recv()).await;

        // Assert: the session stays open and only the UTF-8 namespace gets a handler
        assert_eq!(first.unwrap().as_deref(), Some("anon/remote"));
    }

    #[tokio::test]
    async fn a_withdrawal_aborts_the_handler_and_the_empty_timeout_ends_the_watch() {
        // Arrange
        let mut relay = TestRelay::spawn("watch-withdraw");
        let session = Arc::new(relay.connect().await);
        let (dropped_sender, mut dropped_receiver) = mpsc::unbounded_channel();
        let options = WatchOptions {
            empty_timeout: Some(Duration::from_millis(300)),
            ..WatchOptions::default()
        };
        let watching = session.clone();
        let watch = tokio::spawn(async move {
            watch_broadcasts(&watching, &["anon"], options, |_| {
                let dropped = Dropped(dropped_sender.clone());
                async move {
                    let _dropped = dropped;
                    std::future::pending::<()>().await;
                    Ok(())
                }
            })
            .await
        });
        relay.next_request().await;
        relay.publish_namespace("anon/remote").await;

        // Act
        relay.publish_namespace_done("anon/remote").await;
        let aborted = tokio::time::timeout(TEST_TIMEOUT, dropped_receiver.recv()).await;
        let ended = tokio::time::timeout(TEST_TIMEOUT, watch).await;

        // Assert
        assert_eq!(aborted.unwrap(), Some(true));
        assert!(ended.unwrap().unwrap().is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_republished_namespace_starts_its_handler_after_the_old_one_ended() {
        // Arrange
        let mut relay = TestRelay::spawn("watch-republish-order");
        let session = Arc::new(relay.connect().await);
        let (event_sender, mut event_receiver) = mpsc::unbounded_channel();
        let (release_sender, release_receiver) = std_mpsc::channel();
        let hold = Arc::new(Mutex::new(Some(release_receiver)));
        let watching = session.clone();
        let _watch = tokio::spawn(async move {
            watch_broadcasts(
                &watching,
                &["anon"],
                WatchOptions::default(),
                held_handler(event_sender.clone(), hold.clone()),
            )
            .await
        });
        relay.next_request().await;
        relay.publish_namespace("anon/room").await;
        assert_eq!(next_event(&mut event_receiver).await, "start anon/room");

        // Act: anon/other, published last, shows that the republish was handled
        relay.publish_namespace_done("anon/room").await;
        assert_eq!(next_event(&mut event_receiver).await, "drop anon/room");
        relay.publish_namespace("anon/room").await;
        relay.publish_namespace("anon/other").await;
        assert_eq!(next_event(&mut event_receiver).await, "start anon/other");

        // Assert: the other namespace started while the republished one waited
        assert!(matches!(
            event_receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        release_sender.send(()).unwrap();
        assert_eq!(next_event(&mut event_receiver).await, "start anon/room");
    }

    #[tokio::test]
    async fn dropping_the_watch_aborts_the_running_handlers() {
        // Arrange
        let mut relay = TestRelay::spawn("watch-drop");
        let session = Arc::new(relay.connect().await);
        let (started_sender, mut started_receiver) = mpsc::unbounded_channel();
        let (dropped_sender, mut dropped_receiver) = mpsc::unbounded_channel();
        let watching = session.clone();
        let watch = tokio::spawn(async move {
            watch_broadcasts(&watching, &["anon"], WatchOptions::default(), |_| {
                let started_sender = started_sender.clone();
                let dropped_sender = dropped_sender.clone();
                async move {
                    let _ = started_sender.send(());
                    let _dropped = Dropped(dropped_sender);
                    std::future::pending::<()>().await;
                    Ok(())
                }
            })
            .await
        });
        relay.next_request().await;
        relay.publish_namespace("anon/room").await;
        tokio::time::timeout(TEST_TIMEOUT, started_receiver.recv())
            .await
            .expect("handler did not start")
            .expect("the start channel closed");

        // Act
        watch.abort();
        let aborted = tokio::time::timeout(TEST_TIMEOUT, dropped_receiver.recv()).await;

        // Assert
        assert_eq!(aborted.unwrap(), Some(true));
    }
}
