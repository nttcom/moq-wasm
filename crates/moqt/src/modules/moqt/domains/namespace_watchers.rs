use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;

use crate::SessionEvent;
use crate::modules::extensions::mutex::lock_ignoring_poison;
use crate::modules::moqt::names::TrackNamespace;

/// A namespace the peer published (`active`) or withdrew
/// (PUBLISH_NAMESPACE / PUBLISH_NAMESPACE_DONE, draft-18 §10.15, §6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceEvent {
    pub namespace: TrackNamespace,
    pub active: bool,
}

#[derive(Default)]
struct Registry {
    watchers: Vec<Arc<Watcher>>,
    closed: bool,
}

#[derive(Clone, Default)]
pub(crate) struct NamespaceWatchers {
    registry: Arc<Mutex<Registry>>,
}

struct Watcher {
    prefix: TrackNamespace,
    queue: Mutex<CoalescingQueue>,
    pushed: Notify,
}

impl Watcher {
    fn queue(&self) -> MutexGuard<'_, CoalescingQueue> {
        self.queue.lock().expect("namespace watcher queue poisoned")
    }
}

impl NamespaceWatchers {
    pub(crate) fn watch(&self, prefix: TrackNamespace) -> NamespaceEventReceiver {
        let watcher = Arc::new(Watcher {
            prefix,
            queue: Mutex::new(CoalescingQueue::default()),
            pushed: Notify::new(),
        });
        let mut registry = lock_ignoring_poison(&self.registry);
        // `close` sets `closed` while holding this lock, so a watch either is
        // drained there or is created already closed.
        if registry.closed {
            watcher.queue().closed = true;
        } else {
            registry.watchers.push(watcher.clone());
        }
        NamespaceEventReceiver {
            watchers: self.clone(),
            watcher,
        }
    }

    pub(crate) async fn handle(&self, event: SessionEvent) -> Option<SessionEvent> {
        match event {
            SessionEvent::PublishNamespace(handler) => {
                tracing::info!(track_namespace = %handler.track_namespace, "PUBLISH_NAMESPACE received");
                if let Err(error) = handler.ok().await {
                    tracing::warn!(track_namespace = %handler.track_namespace, %error, "failed to acknowledge PUBLISH_NAMESPACE");
                }
                self.notify(handler.track_namespace, true);
                None
            }
            SessionEvent::PublishNamespaceDone(handler) => {
                tracing::info!(track_namespace = %handler.track_namespace, "PUBLISH_NAMESPACE_DONE received");
                self.notify(handler.track_namespace, false);
                None
            }
            event => Some(event),
        }
    }

    pub(crate) fn close(&self) {
        let mut registry = lock_ignoring_poison(&self.registry);
        registry.closed = true;
        for watcher in registry.watchers.drain(..) {
            watcher.queue().closed = true;
            watcher.pushed.notify_waiters();
        }
    }

    fn notify(&self, namespace: TrackNamespace, active: bool) {
        for watcher in lock_ignoring_poison(&self.registry).watchers.iter() {
            if namespace.starts_with(&watcher.prefix) {
                watcher.queue().push(namespace.clone(), active);
                watcher.pushed.notify_waiters();
            }
        }
    }

    fn remove(&self, watcher: &Arc<Watcher>) {
        lock_ignoring_poison(&self.registry)
            .watchers
            .retain(|registered| !Arc::ptr_eq(registered, watcher));
    }

    #[cfg(test)]
    pub(crate) fn probes(&self) -> Vec<QueueProbe> {
        lock_ignoring_poison(&self.registry)
            .watchers
            .iter()
            .cloned()
            .map(QueueProbe)
            .collect()
    }
}

/// Reads the queue of a watcher, also after `close` unregistered it.
#[cfg(test)]
pub(crate) struct QueueProbe(Arc<Watcher>);

#[cfg(test)]
impl QueueProbe {
    pub(crate) fn queued(&self) -> Vec<NamespaceEvent> {
        let queue = self.0.queue();
        queue
            .order
            .iter()
            .map(|namespace| NamespaceEvent {
                namespace: namespace.clone(),
                active: queue.active[namespace],
            })
            .collect()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.0.queue().closed
    }
}

pub(crate) struct NamespaceEventReceiver {
    watchers: NamespaceWatchers,
    watcher: Arc<Watcher>,
}

impl NamespaceEventReceiver {
    pub(crate) async fn recv(&self) -> Option<NamespaceEvent> {
        loop {
            let pushed = self.watcher.pushed.notified();
            {
                let mut queue = self.watcher.queue();
                if let Some(event) = queue.pop() {
                    return Some(event);
                }
                if queue.closed {
                    return None;
                }
            }
            pushed.await;
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.watcher.queue().closed
    }

    pub(crate) fn close(&self) {
        self.watchers.remove(&self.watcher);
        *self.watcher.queue() = CoalescingQueue {
            closed: true,
            ..CoalescingQueue::default()
        };
        self.watcher.pushed.notify_waiters();
    }
}

impl Drop for NamespaceEventReceiver {
    fn drop(&mut self) {
        self.watchers.remove(&self.watcher);
    }
}

#[derive(Default)]
struct CoalescingQueue {
    order: VecDeque<TrackNamespace>,
    active: HashMap<TrackNamespace, bool>,
    closed: bool,
}

impl CoalescingQueue {
    fn push(&mut self, namespace: TrackNamespace, active: bool) {
        if self.closed {
            return;
        }
        if let Some(pending) = self.active.get_mut(&namespace) {
            *pending = active;
            return;
        }
        self.active.insert(namespace.clone(), active);
        self.order.push_back(namespace);
    }

    fn pop(&mut self) -> Option<NamespaceEvent> {
        let namespace = self.order.pop_front()?;
        let active = self
            .active
            .remove(&namespace)
            .expect("every namespace in `order` has its state in `active`");
        Some(NamespaceEvent { namespace, active })
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_support::{next_event, spawn_connected_native_sessions};

    async fn handle_next(client: &crate::Session, watchers: &NamespaceWatchers) {
        let event = next_event(client).await;
        assert!(watchers.handle(event).await.is_none());
    }

    fn event(namespace: &str, active: bool) -> NamespaceEvent {
        NamespaceEvent {
            namespace: TrackNamespace::from(namespace.split('/').collect::<Vec<_>>()),
            active,
        }
    }

    #[tokio::test]
    async fn a_published_and_withdrawn_namespace_reaches_only_the_watchers_of_its_prefix() {
        // Arrange
        let (client, server) = spawn_connected_native_sessions("namespace-watchers").await;
        let watchers = NamespaceWatchers::default();
        let room = watchers.watch(TrackNamespace::from(["anon", "room"]));
        let other = watchers.watch(TrackNamespace::from(["anon", "other"]));

        // Act
        let publisher = server.publisher();
        let (published, ()) = tokio::join!(
            publisher.publish_namespace(TrackNamespace::from(["anon", "room", "alice"])),
            handle_next(&client, &watchers)
        );
        let first = room.recv().await;
        publisher
            .publish_namespace_done(TrackNamespace::from(["anon", "room", "alice"]))
            .await
            .unwrap();
        handle_next(&client, &watchers).await;

        // Assert
        assert_eq!(
            [first, room.recv().await],
            [
                Some(event("anon/room/alice", true)),
                Some(event("anon/room/alice", false)),
            ]
        );
        assert!(published.is_ok());
        assert!(other.watcher.queue().pop().is_none());
    }

    #[tokio::test]
    async fn an_unread_namespace_keeps_its_place_and_its_latest_state() {
        // Arrange
        let watchers = NamespaceWatchers::default();
        let room = watchers.watch(TrackNamespace::from(["anon", "room"]));

        // Act
        watchers.notify(TrackNamespace::from(["anon", "room", "alice"]), true);
        watchers.notify(TrackNamespace::from(["anon", "room", "bob"]), true);
        watchers.notify(TrackNamespace::from(["anon", "room", "alice"]), false);
        watchers.close();

        // Assert
        assert_eq!(
            [room.recv().await, room.recv().await],
            [
                Some(event("anon/room/alice", false)),
                Some(event("anon/room/bob", true)),
            ]
        );
    }

    #[tokio::test]
    async fn close_unregisters_the_watcher_and_ends_a_waiting_recv() {
        // Arrange
        let watchers = NamespaceWatchers::default();
        let room = watchers.watch(TrackNamespace::from(["anon", "room"]));

        // Act
        let (received, ()) = tokio::join!(room.recv(), async {
            tokio::task::yield_now().await;
            room.close();
        });
        watchers.notify(TrackNamespace::from(["anon", "room", "alice"]), true);

        // Assert
        assert_eq!(received, None);
        assert!(room.recv().await.is_none());
        assert!(lock_ignoring_poison(&watchers.registry).watchers.is_empty());
    }

    #[tokio::test]
    async fn close_drops_the_pending_events() {
        // Arrange
        let watchers = NamespaceWatchers::default();
        let room = watchers.watch(TrackNamespace::from(["anon", "room"]));
        watchers.notify(TrackNamespace::from(["anon", "room", "alice"]), true);

        // Act
        room.close();

        // Assert
        assert!(room.recv().await.is_none());
    }

    #[test]
    fn a_dropped_receiver_is_unregistered() {
        // Arrange
        let watchers = NamespaceWatchers::default();
        let room = watchers.watch(TrackNamespace::from(["anon", "room"]));

        // Act
        drop(room);

        // Assert
        assert!(lock_ignoring_poison(&watchers.registry).watchers.is_empty());
    }

    mod properties {
        use proptest::{collection::vec, prelude::*};

        use super::super::*;

        #[derive(Debug, Clone)]
        enum Op {
            Push(usize, bool),
            Pop,
        }

        fn op() -> impl Strategy<Value = Op> {
            prop_oneof![
                3 => (0..4usize, any::<bool>()).prop_map(|(index, active)| Op::Push(index, active)),
                1 => Just(Op::Pop),
            ]
        }

        fn namespace(index: usize) -> TrackNamespace {
            TrackNamespace::from(["room".to_string(), index.to_string()])
        }

        proptest! {
            #[test]
            fn queue_coalesces_like_the_model(ops in vec(op(), 0..64)) {
                // Arrange
                let mut queue = CoalescingQueue::default();
                let mut model: Vec<(TrackNamespace, bool)> = Vec::new();
                let mut latest: HashMap<TrackNamespace, bool> = HashMap::new();
                let mut seen: HashMap<TrackNamespace, bool> = HashMap::new();

                for op in ops {
                    // Act
                    match op {
                        Op::Push(index, active) => {
                            let namespace = namespace(index);
                            queue.push(namespace.clone(), active);
                            latest.insert(namespace.clone(), active);
                            match model.iter_mut().find(|(pending, _)| *pending == namespace) {
                                Some((_, pending)) => *pending = active,
                                None => model.push((namespace, active)),
                            }
                        }
                        Op::Pop => {
                            let popped = queue.pop();
                            let expected = (!model.is_empty()).then(|| model.remove(0));
                            // Assert: pops follow first appearance with the latest state
                            prop_assert_eq!(
                                popped.clone().map(|event| (event.namespace, event.active)),
                                expected
                            );
                            if let Some(event) = popped {
                                seen.insert(event.namespace, event.active);
                            }
                        }
                    }

                    // Assert: at most one pending entry per namespace
                    prop_assert_eq!(queue.order.len(), model.len());
                    prop_assert_eq!(queue.active.len(), model.len());
                }

                // Act
                while let Some(event) = queue.pop() {
                    seen.insert(event.namespace, event.active);
                }

                // Assert: a reader that catches up sees every namespace's latest state
                prop_assert_eq!(seen, latest);
            }
        }
    }
}
