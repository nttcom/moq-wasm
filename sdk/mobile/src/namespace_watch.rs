use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use moq_wasm::Session as RustSession;
use moq_wasm::media::{
    Catalogs, EventTimelineOptions as RustEventTimelineOptions, FollowOptions as RustFollowOptions,
    FollowedTrack as RustFollowedTrack, RemoteBroadcast as RustRemoteBroadcast,
    RemoteEventTimeline as RustRemoteEventTimeline, WatchOptions as RustWatchOptions,
    watch_broadcasts,
};
use tokio::sync::mpsc;

use crate::catalog::Catalog;
use crate::e2ee::KeyRing;
use crate::errors::{MoqError, anyhow_error, e2ee_error};
use crate::runtime::{Closer, Pulled, RuntimeValue, SessionContext};
use crate::subscription::Object;

/// A broadcast that appeared (`Arrived`) or was withdrawn (`Departed`) under
/// a watched prefix.
#[derive(uniffi::Enum)]
pub enum BroadcastEvent {
    Arrived { broadcast: Arc<RemoteBroadcast> },
    Departed { namespace: Vec<String> },
}

/// Broadcasts arriving and departing under a prefix, read with `next`, whose
/// first call subscribes; dropping it stops watching.
#[derive(uniffi::Object)]
pub struct BroadcastWatch {
    inner: RuntimeValue<tokio::sync::Mutex<Watching>>,
    closer: Closer,
}

struct Watching {
    /// Runs while `next` is polled and ends with the session. It is no task of
    /// its own: an aborted task unsubscribes at some later time, and the relay
    /// refuses a new watch of the prefix until then.
    watch: Option<Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>>,
    /// Why the watch failed, until `next` returned it.
    failure: Option<MoqError>,
    events: mpsc::UnboundedReceiver<BroadcastEvent>,
}

impl BroadcastWatch {
    pub(crate) fn new(
        session: Arc<RustSession>,
        prefix: Vec<String>,
        context: SessionContext,
    ) -> Self {
        let (sender, events) = mpsc::unbounded_channel();
        let handler_session = session.clone();
        let handler_context = context.clone();
        let watch = async move {
            watch_broadcasts(
                &session,
                &prefix,
                RustWatchOptions::default(),
                move |remote| {
                    let sender = sender.clone();
                    let session = handler_session.clone();
                    let context = handler_context.clone();
                    async move {
                        let namespace = remote.namespace().to_vec();
                        let broadcast = Arc::new(RemoteBroadcast::new(remote, session, context));
                        let _ = sender.send(BroadcastEvent::Arrived { broadcast });
                        let _guard = DepartedGuard { sender, namespace };
                        std::future::pending::<()>().await;
                        Ok(())
                    }
                },
            )
            .await
        };
        let watching = Watching {
            watch: Some(Box::pin(context.scoped(watch))),
            failure: None,
            events,
        };
        Self {
            inner: RuntimeValue::new(tokio::sync::Mutex::new(watching), context),
            closer: Closer::new(),
        }
    }
}

struct DepartedGuard {
    sender: mpsc::UnboundedSender<BroadcastEvent>,
    namespace: Vec<String>,
}

impl Drop for DepartedGuard {
    fn drop(&mut self) {
        let _ = self.sender.send(BroadcastEvent::Departed {
            namespace: self.namespace.clone(),
        });
    }
}

#[uniffi::export]
impl BroadcastWatch {
    /// The next arrival or departure, or `None` when the session ends or
    /// after `close`. A watch that failed, such as one the relay refuses,
    /// returns why once, after the events before it, and then `None`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next(&self) -> Result<Option<BroadcastEvent>, MoqError> {
        let next = async { self.read().await.transpose() };
        self.closer.unless_closed(next).await.transpose()
    }

    /// Ends the stream: a pending `next` returns `None`.
    pub fn close(&self) {
        self.closer.close();
    }
}

impl BroadcastWatch {
    async fn read(&self) -> Result<Option<BroadcastEvent>, MoqError> {
        let mut inner = self.inner.lock().await;
        let Watching {
            watch,
            failure,
            events,
        } = &mut *inner;
        if let Some(running) = watch {
            tokio::select! {
                biased;
                event = events.recv() => return Ok(event),
                result = running => {
                    *watch = None;
                    *failure = result
                        .err()
                        .map(anyhow_error)
                        .filter(|error| !matches!(error, MoqError::SessionClosed { .. }));
                }
            }
        }
        if failure.is_some() {
            if let Ok(event) = events.try_recv() {
                return Ok(Some(event));
            }
            if let Some(failure) = failure.take() {
                return Err(failure);
            }
        }
        Ok(events.recv().await)
    }
}

/// A broadcast another publisher publishes, handed out by `BroadcastWatch`.
#[derive(uniffi::Object)]
pub struct RemoteBroadcast {
    remote: RustRemoteBroadcast,
    session: Arc<RustSession>,
    context: SessionContext,
}

impl RemoteBroadcast {
    fn new(
        remote: RustRemoteBroadcast,
        session: Arc<RustSession>,
        context: SessionContext,
    ) -> Self {
        Self {
            remote,
            session,
            context,
        }
    }
}

#[uniffi::export]
impl RemoteBroadcast {
    pub fn namespace(&self) -> Vec<String> {
        self.remote.namespace().to_vec()
    }

    /// The same broadcast, whose catalogs, followed tracks and event timelines
    /// are decrypted with `keys`; requires MoQT draft-18.
    pub fn with_keys(&self, keys: Arc<KeyRing>) -> Result<Arc<Self>, MoqError> {
        let remote = self
            .remote
            .clone()
            .with_keys(keys.keys())
            .map_err(e2ee_error)?;
        Ok(Arc::new(Self::new(
            remote,
            self.session.clone(),
            self.context.clone(),
        )))
    }

    /// Each catalog the publisher writes, starting from the relay's current
    /// one (a joining FETCH). Dropping the stream unsubscribes.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn catalogs(&self) -> Result<Arc<CatalogStream>, MoqError> {
        let catalogs = self
            .context
            .scoped(self.remote.catalogs())
            .await
            .map_err(e2ee_error)?;
        Ok(Arc::new(CatalogStream {
            pulled: Pulled::new(catalogs, self.session.clone(), self.context.clone()),
        }))
    }

    /// Follows track `name`, subscribing again after the track ends or fails.
    /// Dropping the stream unsubscribes.
    pub fn follow(
        &self,
        name: String,
        options: FollowOptions,
    ) -> Result<Arc<FollowedTrack>, MoqError> {
        let options = RustFollowOptions {
            priority: options.priority,
            delivery_timeout: options.delivery_timeout_ms.map(Duration::from_millis),
        };
        let follower = self
            .context
            .enter(|| self.remote.follow(&name, options))
            .map_err(e2ee_error)?;
        Ok(Arc::new(FollowedTrack {
            pulled: Pulled::new(follower, self.session.clone(), self.context.clone()),
        }))
    }

    /// Follows an MSF event timeline (draft-ietf-moq-msf-02 §8) from the
    /// current group via a joining FETCH.
    pub fn event_timeline(
        &self,
        name: String,
        options: EventTimelineOptions,
    ) -> Result<Arc<RemoteEventTimeline>, MoqError> {
        let options = RustEventTimelineOptions {
            priority: options.priority,
            delivery_timeout: options.delivery_timeout_ms.map(Duration::from_millis),
        };
        let timeline = self
            .context
            .enter(|| self.remote.event_timeline(&name, options))
            .map_err(e2ee_error)?;
        Ok(Arc::new(RemoteEventTimeline {
            pulled: Pulled::new(timeline, self.session.clone(), self.context.clone()),
        }))
    }
}

/// How `RemoteBroadcast::follow` subscribes.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct FollowOptions {
    #[uniffi(default = 128)]
    pub priority: u8,
    /// The DELIVERY TIMEOUT; `None` has every object sent.
    #[uniffi(default = Some(2000))]
    pub delivery_timeout_ms: Option<u64>,
}

/// How `RemoteBroadcast::event_timeline` subscribes.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct EventTimelineOptions {
    #[uniffi(default = 128)]
    pub priority: u8,
    /// `None`, the default, has every record sent.
    #[uniffi(default = None)]
    pub delivery_timeout_ms: Option<u64>,
}

/// Each catalog of a `RemoteBroadcast`, read with `next`; dropping the stream
/// unsubscribes.
#[derive(uniffi::Object)]
pub struct CatalogStream {
    pulled: Pulled<Catalogs>,
}

#[uniffi::export]
impl CatalogStream {
    /// The next catalog, or `None` once the catalog track ends, the session
    /// ends or after `close`. A catalog that cannot be read is logged and
    /// skipped.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next(&self) -> Option<Arc<Catalog>> {
        self.pulled
            .next(async |catalogs| {
                loop {
                    match catalogs.next().await {
                        Ok(Some(catalog)) => return Some(Arc::new(Catalog::from_rust(catalog))),
                        Ok(None) => return None,
                        Err(error) => tracing::warn!(
                            error = %format!("{error:#}"),
                            "catalog stream skipped an unreadable catalog"
                        ),
                    }
                }
            })
            .await
    }

    /// Ends the stream: a pending `next` returns `None`.
    pub fn close(&self) {
        self.pulled.close();
    }
}

/// One followed track, read with `next`; dropping the stream unsubscribes.
#[derive(uniffi::Object)]
pub struct FollowedTrack {
    pulled: Pulled<RustFollowedTrack>,
}

#[uniffi::export]
impl FollowedTrack {
    /// The next object, or `None` once the session ends or after `close`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next(&self) -> Option<Object> {
        self.pulled
            .next(async |follower| Some(Object::from_received(follower.next().await)))
            .await
    }

    /// Ends the stream: a pending `next` returns `None`.
    pub fn close(&self) {
        self.pulled.close();
    }
}

/// The records of a remote event timeline track, read with `next`; dropping
/// the stream unsubscribes.
#[derive(uniffi::Object)]
pub struct RemoteEventTimeline {
    pulled: Pulled<RustRemoteEventTimeline>,
}

#[uniffi::export]
impl RemoteEventTimeline {
    /// The next record as a JSON string, or `None` once the session ends
    /// or after `close`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next(&self) -> Option<String> {
        self.pulled
            .next(async |timeline| Some(timeline.next().await.to_string()))
            .await
    }

    /// Ends the stream: a pending `next` returns `None`.
    pub fn close(&self) {
        self.pulled.close();
    }
}
