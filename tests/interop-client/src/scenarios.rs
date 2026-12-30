//! The runner's test cases (`docs/tests/` in moq-interop-runner), each
//! within its specified timeout.

use std::{
    collections::hash_map::RandomState,
    future::Future,
    hash::{BuildHasher, Hasher},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, bail, ensure};
use moqt::{
    ClientConfig, RequestErrorCode, RequestFailure, SessionEvent, TrackNamespace,
    client::{
        EventHandler, HandlerFuture, NamespaceWatch, RequestError, Session, SubscribeOptions,
    },
    object::ContentExists,
    subscribe::SubscribeHandler,
};

const TEST_NAMESPACE: [&str; 2] = ["moq-test", "interop"];
const TEST_TRACK: &str = "test-track";

pub(crate) struct Relay {
    url: String,
    config: ClientConfig,
    /// The sessions the running test opened. A graceful close waits for the
    /// connection to drain, so they are closed after the test is timed.
    opened: Mutex<Vec<Arc<Session>>>,
}

impl Relay {
    pub(crate) fn new(url: String, config: ClientConfig) -> Self {
        Self {
            url,
            config,
            opened: Mutex::default(),
        }
    }

    async fn connect(&self) -> anyhow::Result<Arc<Session>> {
        let session = Arc::new(
            Session::connect(&self.url, &self.config)
                .await
                .context("connection or SETUP failed")?,
        );
        self.opened.lock().unwrap().push(session.clone());
        Ok(session)
    }

    /// Closes every session the last test opened, all at once.
    pub(crate) async fn close_opened(&self) {
        let opened = std::mem::take(&mut *self.opened.lock().unwrap());
        futures::future::join_all(opened.iter().map(|session| session.close())).await;
    }
}

type Run = fn(Arc<Relay>) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>;

pub(crate) struct Scenario {
    pub(crate) name: &'static str,
    pub(crate) timeout: Duration,
    pub(crate) run: Run,
}

macro_rules! scenario {
    ($name:literal, $timeout_ms:literal, $run:path) => {
        Scenario {
            name: $name,
            timeout: Duration::from_millis($timeout_ms),
            run: |relay| Box::pin($run(relay)),
        }
    };
}

pub(crate) const SCENARIOS: &[Scenario] = &[
    scenario!("setup-only", 2000, setup_only),
    scenario!("announce-only", 2000, announce_only),
    scenario!("publish-namespace-done", 2000, publish_namespace_done),
    scenario!(
        "subscribe-namespace-lifecycle",
        5000,
        subscribe_namespace_lifecycle
    ),
    scenario!(
        "publish-namespace-multi-publisher-retention",
        8000,
        publish_namespace_multi_publisher_retention
    ),
    scenario!("subscribe-error", 2000, subscribe_error),
    scenario!("rendezvous-timeout", 2000, rendezvous_timeout),
    scenario!("announce-subscribe", 3000, announce_subscribe),
    scenario!("subscribe-before-announce", 3500, subscribe_before_announce),
];

/// 128 random bits in lowercase hex, the runner's run identifier.
fn run_id() -> String {
    // Each `RandomState` is seeded from OS randomness.
    let half = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", half(), half())
}

fn rejected(error: &RequestError) -> bool {
    matches!(error.failure, RequestFailure::Rejected { .. })
}

/// Answers every SUBSCRIBE with SUBSCRIBE_OK and sends no object; the
/// answered requests stay open while the handler lives.
#[derive(Default)]
struct AcceptSubscribes {
    answered: Mutex<Vec<SubscribeHandler>>,
}

impl EventHandler for AcceptSubscribes {
    fn handle(&self, event: SessionEvent) -> HandlerFuture<'_> {
        Box::pin(async move {
            let SessionEvent::Subscribe(handler) = event else {
                return Some(event);
            };
            match handler.ok(Duration::ZERO, ContentExists::False).await {
                Ok(_) => self.answered.lock().unwrap().push(handler),
                Err(error) => tracing::warn!(%error, "SUBSCRIBE_OK could not be sent"),
            }
            None
        })
    }
}

async fn announcing_publisher(
    relay: &Relay,
) -> anyhow::Result<(Arc<Session>, Arc<AcceptSubscribes>)> {
    let publisher = relay.connect().await.context("publisher")?;
    let handler = Arc::new(AcceptSubscribes::default());
    publisher.add_handler(handler.clone());
    publisher
        .announce(&TEST_NAMESPACE)
        .await
        .context("PUBLISH_NAMESPACE was not accepted")?;
    Ok((publisher, handler))
}

/// Waits for `namespace` to be reported `active` on `watch`, skipping the
/// events of other namespaces.
async fn expect_namespace(
    watch: &NamespaceWatch,
    namespace: &[String],
    active: bool,
) -> anyhow::Result<()> {
    loop {
        let event = watch
            .next()
            .await
            .context("the namespace subscription ended")?;
        tracing::debug!(?event, "namespace event");
        // Skips a second active report while waiting for NAMESPACE_DONE: a
        // relay may report a namespace twice, as NAMESPACE and as
        // PUBLISH_NAMESPACE (moq-dev does).
        if event.namespace == TrackNamespace::from(namespace) && !(event.active && !active) {
            ensure!(
                event.active == active,
                "{} for {namespace:?}, expected {}",
                if event.active {
                    "NAMESPACE"
                } else {
                    "NAMESPACE_DONE"
                },
                if active {
                    "NAMESPACE"
                } else {
                    "NAMESPACE_DONE"
                },
            );
            return Ok(());
        }
    }
}

fn namespace(prefix: &[String], suffix: &str) -> Vec<String> {
    let mut namespace = prefix.to_vec();
    namespace.push(suffix.to_string());
    namespace
}

async fn setup_only(relay: Arc<Relay>) -> anyhow::Result<()> {
    relay.connect().await?;
    Ok(())
}

async fn announce_only(relay: Arc<Relay>) -> anyhow::Result<()> {
    let session = relay.connect().await?;
    session
        .announce(&TEST_NAMESPACE)
        .await
        .context("PUBLISH_NAMESPACE was not accepted")?;
    Ok(())
}

async fn publish_namespace_done(relay: Arc<Relay>) -> anyhow::Result<()> {
    let session = relay.connect().await?;
    let announcement = session
        .announce(&TEST_NAMESPACE)
        .await
        .context("PUBLISH_NAMESPACE was not accepted")?;
    announcement
        .close()
        .await
        .context("PUBLISH_NAMESPACE_DONE")?;
    Ok(())
}

async fn subscribe_namespace_lifecycle(relay: Arc<Relay>) -> anyhow::Result<()> {
    let namespace = vec!["moq-test".to_string(), "interop".to_string(), run_id()];
    let subscriber = relay.connect().await.context("subscriber")?;
    let watch = subscriber
        .watch_namespaces(&namespace)
        .await
        .context("SUBSCRIBE_NAMESPACE was not accepted")?;
    let publisher = relay.connect().await.context("publisher")?;
    let announcement = publisher
        .announce(&namespace)
        .await
        .context("PUBLISH_NAMESPACE was not accepted")?;
    expect_namespace(&watch, &namespace, true).await?;
    announcement
        .close()
        .await
        .context("PUBLISH_NAMESPACE_DONE")?;
    expect_namespace(&watch, &namespace, false).await?;
    Ok(())
}

async fn publish_namespace_multi_publisher_retention(relay: Arc<Relay>) -> anyhow::Result<()> {
    let prefix = vec!["moq-test".to_string(), "interop".to_string(), run_id()];
    let shared = namespace(&prefix, "shared");
    let sync = namespace(&prefix, "sync");
    let observer = relay.connect().await.context("observer")?;
    let observed = observer
        .watch_namespaces(&prefix)
        .await
        .context("observer SUBSCRIBE_NAMESPACE was not accepted")?;
    let first = relay.connect().await.context("publisher_1")?;
    let first_shared = first
        .announce(&shared)
        .await
        .context("publisher_1 PUBLISH_NAMESPACE")?;
    expect_namespace(&observed, &shared, true).await?;

    let second = relay.connect().await.context("publisher_2")?;
    let second_shared = second
        .announce(&shared)
        .await
        .context("publisher_2 PUBLISH_NAMESPACE (shared)")?;
    let second_sync = second
        .announce(&sync)
        .await
        .context("publisher_2 PUBLISH_NAMESPACE (sync)")?;
    expect_namespace(&observed, &sync, true).await?;
    second_shared.close().await?;
    second_sync.close().await?;
    // publisher_1 still holds the shared namespace, so its NAMESPACE_DONE
    // must not come before the one of sync.
    loop {
        let event = observed
            .next()
            .await
            .context("the namespace subscription ended")?;
        ensure!(
            event.namespace != TrackNamespace::from(shared.as_slice()) || event.active,
            "NAMESPACE_DONE for {shared:?} while publisher_1 still publishes it"
        );
        if event.namespace == TrackNamespace::from(sync.as_slice()) && !event.active {
            break;
        }
    }

    let mut fan_out = Vec::new();
    for role in ["subscriber_1", "subscriber_2"] {
        let session = relay.connect().await.context(role)?;
        let watch = session
            .watch_namespaces(&prefix)
            .await
            .with_context(|| format!("{role} SUBSCRIBE_NAMESPACE was not accepted"))?;
        expect_namespace(&watch, &shared, true)
            .await
            .with_context(|| format!("{role} did not discover the retained namespace"))?;
        fan_out.push((role, session, watch));
    }
    first_shared.close().await?;
    for (role, _, watch) in &fan_out {
        expect_namespace(watch, &shared, false)
            .await
            .with_context(|| format!("{role} did not see the final withdrawal"))?;
    }
    Ok(())
}

async fn subscribe_error(relay: Arc<Relay>) -> anyhow::Result<()> {
    let session = relay.connect().await?;
    match session
        .subscribe(
            &["nonexistent", "namespace"],
            TEST_TRACK,
            SubscribeOptions::default(),
        )
        .await
    {
        Ok(_) => bail!("SUBSCRIBE_OK for a track nobody publishes"),
        Err(error) if rejected(&error) => {
            tracing::debug!(%error, "REQUEST_ERROR received as expected");
        }
        Err(error) => return Err(error).context("expected REQUEST_ERROR"),
    }
    Ok(())
}

/// draft-18 §10.2.6: a SUBSCRIBE with a 500 ms RENDEZVOUS_TIMEOUT for a track
/// nobody publishes is answered with REQUEST_ERROR TIMEOUT.
async fn rendezvous_timeout(relay: Arc<Relay>) -> anyhow::Result<()> {
    let session = relay.connect().await?;
    let options = SubscribeOptions {
        rendezvous_timeout: Some(Duration::from_millis(500)),
        ..SubscribeOptions::default()
    };

    let subscribed = session
        .subscribe(&["nonexistent", "rendezvous"], TEST_TRACK, options)
        .await;

    match subscribed {
        Ok(_) => bail!("SUBSCRIBE_OK for a track nobody publishes"),
        Err(error) => match error.failure {
            RequestFailure::Rejected {
                code: RequestErrorCode::Timeout,
                reason,
                ..
            } => tracing::debug!(%reason, "REQUEST_ERROR TIMEOUT received as expected"),
            failure => bail!("expected REQUEST_ERROR TIMEOUT, got {failure:?}"),
        },
    }
    Ok(())
}

async fn announce_subscribe(relay: Arc<Relay>) -> anyhow::Result<()> {
    let _publisher = announcing_publisher(&relay).await?;
    let subscriber = relay.connect().await.context("subscriber")?;
    subscriber
        .subscribe(&TEST_NAMESPACE, TEST_TRACK, SubscribeOptions::default())
        .await
        .context("SUBSCRIBE was not accepted")?;
    Ok(())
}

async fn subscribe_before_announce(relay: Arc<Relay>) -> anyhow::Result<()> {
    let subscriber = relay.connect().await.context("subscriber")?;
    let subscribed = async {
        subscriber
            .subscribe(&TEST_NAMESPACE, TEST_TRACK, SubscribeOptions::default())
            .await
    };
    let published = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        announcing_publisher(&relay).await
    };
    let (subscribed, published) = tokio::join!(subscribed, published);
    let _publisher = published?;
    // Either the relay held the SUBSCRIBE until the namespace arrived or it
    // refused it at once.
    match subscribed {
        Ok(_) => tracing::debug!("SUBSCRIBE_OK once the namespace was published"),
        Err(error) if rejected(&error) => tracing::debug!(%error, "REQUEST_ERROR"),
        Err(error) => return Err(error).context("neither SUBSCRIBE_OK nor REQUEST_ERROR"),
    }
    Ok(())
}
