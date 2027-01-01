use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard},
};

use tokio::sync::{mpsc, watch};

use crate::{
    SubscriptionEnd,
    modules::moqt::{
        control_plane::{enums::SessionEvent, handler::publish_done_handler::PublishDoneHandler},
        domains::connection::LogicalRequestId,
    },
};

pub(crate) const MAX_UNREAD_EVENTS: usize = 1024;

pub(crate) fn channel() -> (SessionEventSender, SessionEventReceiver) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let unread = watch::Sender::new(0);
    (
        SessionEventSender {
            sender,
            unread: unread.clone(),
            subscription_ends: SubscriptionEnds::default(),
        },
        SessionEventReceiver { receiver, unread },
    )
}

#[derive(Debug)]
pub(crate) struct ReceiverGone;

#[derive(Clone)]
pub(crate) struct SessionEventSender {
    sender: mpsc::UnboundedSender<SessionEvent>,
    unread: watch::Sender<usize>,
    subscription_ends: SubscriptionEnds,
}

impl SessionEventSender {
    pub(crate) fn send(&self, event: SessionEvent) -> Result<(), ReceiverGone> {
        match &event {
            SessionEvent::PublishDone(handler) => self.subscription_ends.publish_done(handler),
            SessionEvent::Disconnected() => self.subscription_ends.end_session(),
            _ => {}
        }
        self.unread.send_modify(|unread| *unread += 1);
        self.sender.send(event).map_err(|_| ReceiverGone)
    }

    pub(crate) fn subscription_ends(&self) -> &SubscriptionEnds {
        &self.subscription_ends
    }

    pub(crate) async fn has_room(&self) {
        let mut unread = self.unread.subscribe();
        tokio::select! {
            _ = unread.wait_for(|unread| *unread < MAX_UNREAD_EVENTS) => {}
            () = self.sender.closed() => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn unread(&self) -> usize {
        *self.unread.borrow()
    }
}

#[derive(Clone, Default)]
pub(crate) struct SubscriptionEnds(Arc<Mutex<Ends>>);

#[derive(Default)]
struct Ends {
    open: HashMap<LogicalRequestId, watch::Sender<Option<PublishDoneHandler>>>,
    session_ended: bool,
}

/// Removes the entry once no `SubscriptionEnd` is left to read it.
pub(crate) struct EndRegistration {
    ends: SubscriptionEnds,
    request_id: LogicalRequestId,
}

impl fmt::Debug for EndRegistration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndRegistration")
            .field("request_id", &self.request_id.get())
            .finish_non_exhaustive()
    }
}

impl Drop for EndRegistration {
    fn drop(&mut self) {
        self.ends.forget(self.request_id);
    }
}

impl SubscriptionEnds {
    pub(crate) fn register(&self, request_id: LogicalRequestId) -> SubscriptionEnd {
        let (sender, receiver) = watch::channel(None);
        let mut ends = self.lock();
        if !ends.session_ended {
            ends.open.insert(request_id, sender);
        }
        let registration = EndRegistration {
            ends: self.clone(),
            request_id,
        };
        SubscriptionEnd::new(receiver, registration)
    }

    pub(crate) fn forget(&self, request_id: LogicalRequestId) {
        self.lock().open.remove(&request_id);
    }

    fn publish_done(&self, handler: &PublishDoneHandler) {
        if let Some(end) = self
            .lock()
            .open
            .remove(&handler.request().logical_without_router())
        {
            end.send_replace(Some(handler.clone()));
        }
    }

    pub(crate) fn end_session(&self) {
        let mut ends = self.lock();
        ends.session_ended = true;
        ends.open.clear();
    }

    #[cfg(test)]
    fn open_len(&self) -> usize {
        self.lock().open.len()
    }

    #[cfg(test)]
    pub(crate) fn session_ended(&self) -> bool {
        self.lock().session_ended
    }

    fn lock(&self) -> MutexGuard<'_, Ends> {
        self.0.lock().expect("subscription ends poisoned")
    }
}

pub(crate) struct SessionEventReceiver {
    receiver: mpsc::UnboundedReceiver<SessionEvent>,
    unread: watch::Sender<usize>,
}

impl SessionEventReceiver {
    pub(crate) async fn recv(&mut self) -> Option<SessionEvent> {
        let event = self.receiver.recv().await?;
        self.unread.send_modify(|unread| *unread -= 1);
        Some(event)
    }

    /// An event already queued. Tokio's cooperative budget cannot hide one,
    /// as it can from a `recv` polled once.
    pub(crate) fn try_recv(&mut self) -> Option<SessionEvent> {
        let event = self.receiver.try_recv().ok()?;
        self.unread.send_modify(|unread| *unread -= 1);
        Some(event)
    }

    /// Counts an event taken out of the queue as unread again while a
    /// migration holds it back.
    pub(crate) fn defer(&self) {
        self.unread.send_modify(|unread| *unread += 1);
    }

    /// Counts a held-back event as read once the migration hands it on.
    pub(crate) fn deferred_read(&self) {
        self.unread.send_modify(|unread| *unread -= 1);
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;

    use super::*;

    #[tokio::test]
    async fn a_channel_has_room_again_once_an_event_is_read() {
        // Arrange
        let (sender, mut receiver) = channel();
        for _ in 0..MAX_UNREAD_EVENTS {
            sender.send(SessionEvent::Disconnected()).unwrap();
        }

        // Act
        let full = sender.has_room().now_or_never();
        receiver.recv().await.unwrap();
        let read = sender.has_room().now_or_never();

        // Assert
        assert_eq!((full, read), (None, Some(())));
    }

    #[test]
    fn an_event_taken_without_waiting_no_longer_counts_as_unread() {
        // Arrange
        let (sender, mut receiver) = channel();
        for _ in 0..3 {
            sender.send(SessionEvent::Disconnected()).unwrap();
        }

        // Act
        let event = receiver.try_recv();

        // Assert
        assert!(event.is_some());
        assert_eq!(sender.unread(), 2);
    }

    #[tokio::test]
    async fn a_subscription_end_registered_after_disconnected_has_already_ended() {
        // Arrange
        let (sender, _receiver) = channel();
        sender.send(SessionEvent::Disconnected()).unwrap();

        // Act
        let end = sender
            .subscription_ends()
            .register(LogicalRequestId::new(0));

        // Assert
        assert!(matches!(end.done().now_or_never(), Some(None)));
    }

    #[tokio::test]
    async fn a_subscription_end_is_dropped_with_its_last_holder() {
        // Arrange
        let (sender, _receiver) = channel();
        let ends = sender.subscription_ends();
        let end = ends.register(LogicalRequestId::new(0));
        let done = end.done();

        // Act
        drop(end);
        let while_awaited = ends.open_len();
        drop(done);

        // Assert
        assert_eq!((while_awaited, ends.open_len()), (1, 0));
    }

    #[tokio::test]
    async fn a_full_channel_whose_receiver_is_gone_does_not_hold_its_sender() {
        // Arrange
        let (sender, receiver) = channel();
        for _ in 0..MAX_UNREAD_EVENTS {
            sender.send(SessionEvent::Disconnected()).unwrap();
        }

        // Act
        drop(receiver);

        // Assert
        assert_eq!(sender.has_room().now_or_never(), Some(()));
    }
}
