use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use tokio::sync::{Notify, mpsc, watch};

use super::{
    frame::{ConnectionClose, Frame},
    qmux_receive_stream::ReceiveShared,
    qmux_send_stream::SendQuota,
    stats::Stats,
    stream_id::{Role, StreamKind},
    transport_parameters::TransportParameters,
};
use crate::modules::transport::transport_connection::TransportClose;

pub(crate) enum Command {
    PeerParameters(TransportParameters),
    OpenSendStream {
        stream_id: u64,
        quota: Arc<SendQuota>,
    },
    Data {
        stream_id: u64,
        data: Bytes,
    },
    Finish {
        stream_id: u64,
    },
    Reset {
        stream_id: u64,
        error_code: u64,
    },
    SetPriority {
        stream_id: u64,
        priority: i32,
    },
    Frame(Frame),
    Wake,
    Close(ConnectionClose),
    Stop,
}

/// quinn's `datagram_send_buffer_size`: beyond it the oldest datagram is
/// dropped (draft-lcurley-qmux-websocket-00 §9.1, RFC 9221 §5), so a slow peer
/// costs a bounded amount.
const DATAGRAM_SEND_BUFFER: usize = 1 << 20;
/// What a waiting datagram takes besides its payload: its queue entry and
/// its allocation.
const DATAGRAM_OVERHEAD: usize = 64;

/// The datagrams waiting to be sent.
#[derive(Default)]
pub(crate) struct DatagramSendBuffer {
    queue: VecDeque<Bytes>,
    bytes: usize,
}

impl DatagramSendBuffer {
    fn push(&mut self, data: Bytes) {
        self.bytes += data.len() + DATAGRAM_OVERHEAD;
        self.queue.push_back(data);
        while self.bytes > DATAGRAM_SEND_BUFFER {
            self.pop();
        }
    }

    pub(crate) fn front(&self) -> Option<&Bytes> {
        self.queue.front()
    }

    pub(crate) fn pop(&mut self) -> Option<Bytes> {
        let data = self.queue.pop_front()?;
        self.bytes -= data.len() + DATAGRAM_OVERHEAD;
        Some(data)
    }
}

pub(crate) struct SessionState {
    pub(crate) role: Role,
    pub(crate) local: TransportParameters,
    pub(crate) commands: mpsc::UnboundedSender<Command>,
    /// Not a command: the send task reads none while a write is blocked, and
    /// commands have no limit.
    pub(crate) datagrams: Mutex<DatagramSendBuffer>,
    pub(crate) stats: Stats,
    closed: watch::Sender<Option<TransportClose>>,
    pub(crate) peer_parameters: watch::Sender<Option<TransportParameters>>,
    opening: Mutex<Opening>,
    pub(crate) opening_notify: Notify,
    pub(crate) receive_streams: Mutex<HashMap<u64, Arc<ReceiveShared>>>,
    pub(crate) send_quotas: Mutex<HashMap<u64, Arc<SendQuota>>>,
    consumed: AtomicU64,
    advertised: AtomicU64,
    pub(crate) ping_in_flight: Mutex<Option<(u64, Duration)>>,
    pub(crate) pending_ping_response: Mutex<Option<u64>>,
    pub(crate) peer_max_data: AtomicU64,
    released_bidirectional: AtomicU64,
    released_unidirectional: AtomicU64,
    pub(crate) wake_pending: AtomicBool,
    transport_ended: watch::Sender<bool>,
}

struct Opening {
    next_bidi: u64,
    next_uni: u64,
    peer_max_bidi: u64,
    peer_max_uni: u64,
}

impl SessionState {
    pub(crate) fn new(
        role: Role,
        local: TransportParameters,
        commands: mpsc::UnboundedSender<Command>,
    ) -> Self {
        Self {
            role,
            advertised: AtomicU64::new(local.initial_max_data),
            local,
            commands,
            datagrams: Mutex::default(),
            stats: Stats::default(),
            closed: watch::Sender::new(None),
            peer_parameters: watch::Sender::new(None),
            opening: Mutex::new(Opening {
                next_bidi: 0,
                next_uni: 0,
                peer_max_bidi: 0,
                peer_max_uni: 0,
            }),
            opening_notify: Notify::new(),
            receive_streams: Mutex::new(HashMap::new()),
            send_quotas: Mutex::new(HashMap::new()),
            consumed: AtomicU64::new(0),
            ping_in_flight: Mutex::new(None),
            pending_ping_response: Mutex::new(None),
            peer_max_data: AtomicU64::new(0),
            released_bidirectional: AtomicU64::new(0),
            released_unidirectional: AtomicU64::new(0),
            wake_pending: AtomicBool::new(false),
            transport_ended: watch::Sender::new(false),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn transport_ended(&self) -> watch::Receiver<bool> {
        self.transport_ended.subscribe()
    }

    pub(crate) fn mark_transport_ended(&self) {
        self.transport_ended.send_replace(true);
    }

    pub(crate) fn close(&self, close: ConnectionClose, reason: String) {
        let _ = self.commands.send(Command::Close(close));
        self.set_closed(TransportClose { code: None, reason });
    }

    pub(crate) fn wake(&self) {
        if !self.wake_pending.swap(true, Ordering::SeqCst) {
            let _ = self.commands.send(Command::Wake);
        }
    }

    pub(crate) fn send_datagram(&self, data: Bytes) {
        self.datagrams.lock().expect("datagrams lock").push(data);
        self.wake();
    }

    pub(crate) fn release_peer_stream(&self, kind: StreamKind) {
        self.released(kind).fetch_add(1, Ordering::AcqRel);
        self.wake();
    }

    pub(crate) fn released_peer_streams(&self, kind: StreamKind) -> u64 {
        self.released(kind).load(Ordering::Acquire)
    }

    fn released(&self, kind: StreamKind) -> &AtomicU64 {
        match kind {
            StreamKind::Bidirectional => &self.released_bidirectional,
            StreamKind::Unidirectional => &self.released_unidirectional,
        }
    }

    pub(crate) fn closed(&self) -> watch::Receiver<Option<TransportClose>> {
        self.closed.subscribe()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.borrow().is_some()
    }

    pub(crate) fn set_closed(&self, close: TransportClose) {
        let first = self.closed.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(close);
            true
        });
        if !first {
            return;
        }
        for shared in self
            .receive_streams
            .lock()
            .expect("receive streams lock")
            .values()
        {
            shared.connection_lost();
        }
        for quota in self.send_quotas.lock().expect("send quotas lock").values() {
            quota.connection_lost();
        }
        self.opening_notify.notify_waiters();
    }

    pub(crate) fn set_peer_max_streams(&self, kind: StreamKind, maximum: u64) {
        let mut opening = self.opening.lock().expect("opening lock");
        let current = match kind {
            StreamKind::Bidirectional => &mut opening.peer_max_bidi,
            StreamKind::Unidirectional => &mut opening.peer_max_uni,
        };
        *current = (*current).max(maximum);
        drop(opening);
        self.opening_notify.notify_waiters();
    }

    pub(crate) async fn allocate_stream_id(&self, kind: StreamKind) -> anyhow::Result<u64> {
        wait_until(&self.opening_notify, || self.try_allocate_stream_id(kind)).await
    }

    pub(crate) fn try_allocate_stream_id(&self, kind: StreamKind) -> Option<anyhow::Result<u64>> {
        if self.is_closed() {
            return Some(Err(anyhow::anyhow!("QMux session closed")));
        }
        let mut opening = self.opening.lock().expect("opening lock");
        let limit = match kind {
            StreamKind::Bidirectional => opening.peer_max_bidi,
            StreamKind::Unidirectional => opening.peer_max_uni,
        };
        let next = match kind {
            StreamKind::Bidirectional => &mut opening.next_bidi,
            StreamKind::Unidirectional => &mut opening.next_uni,
        };
        if *next >= limit {
            return None;
        }
        let index = *next;
        *next += 1;
        Some(Ok(self.role.stream_id(kind, index)))
    }

    pub(crate) fn register_send_stream(&self, stream_id: u64) -> Arc<SendQuota> {
        let quota = Arc::new(SendQuota::default());
        self.send_quotas
            .lock()
            .expect("send quotas lock")
            .insert(stream_id, quota.clone());
        if self.is_closed() {
            quota.connection_lost();
        }
        let _ = self.commands.send(Command::OpenSendStream {
            stream_id,
            quota: quota.clone(),
        });
        quota
    }

    pub(crate) fn register_receive_stream(
        &self,
        stream_id: u64,
        window: u64,
    ) -> Arc<ReceiveShared> {
        let shared = Arc::new(ReceiveShared::new(window));
        self.receive_streams
            .lock()
            .expect("receive streams lock")
            .insert(stream_id, shared.clone());
        if self.is_closed() {
            shared.connection_lost();
        }
        shared
    }

    pub(crate) fn consumed(&self, bytes: u64) {
        let consumed = self.consumed.fetch_add(bytes, Ordering::AcqRel) + bytes;
        let window = self.local.initial_max_data;
        let advertised = self.advertised.load(Ordering::Acquire);
        if advertised - consumed.min(advertised) > window / 2 {
            return;
        }
        let maximum = consumed + window;
        if self
            .advertised
            .compare_exchange(advertised, maximum, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = self
                .commands
                .send(Command::Frame(Frame::MaxData { maximum }));
        }
    }

    pub(crate) fn connection_window_end(&self) -> u64 {
        self.advertised.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod model_based_tests;

pub(crate) struct TransportEnded(pub(crate) Arc<SessionState>);

impl Drop for TransportEnded {
    fn drop(&mut self) {
        self.0.mark_transport_ended();
    }
}

pub(crate) async fn wait_until<T>(notify: &Notify, mut check: impl FnMut() -> Option<T>) -> T {
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(value) = check() {
            return value;
        }
        notified.await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use bytes::Bytes;
    use tokio::sync::mpsc;

    use super::{DATAGRAM_OVERHEAD, DATAGRAM_SEND_BUFFER, SessionState};
    use crate::modules::transport::qmux::{
        stream_id::Role, transport_parameters::TransportParameters,
    };

    impl SessionState {
        pub(crate) fn consumed_total(&self) -> u64 {
            self.consumed.load(Ordering::Acquire)
        }
    }

    #[test]
    fn the_newest_datagrams_wait_up_to_the_buffer_size_while_a_write_is_blocked() {
        // Arrange: a send task blocked in a write reads no command, and the
        // datagrams fill the buffer to its last byte
        const LENGTH: usize = 1024 - DATAGRAM_OVERHEAD;
        let (commands, blocked) = mpsc::unbounded_channel();
        let session = SessionState::new(Role::Server, TransportParameters::default(), commands);

        // Act
        let sent = 3 * DATAGRAM_SEND_BUFFER / LENGTH;
        for number in 0..sent {
            let mut data = vec![0; LENGTH];
            data[..8].copy_from_slice(&number.to_be_bytes());
            session.send_datagram(Bytes::from(data));
        }

        // Assert
        let mut datagrams = session.datagrams.lock().unwrap();
        let kept: Vec<usize> = std::iter::from_fn(|| datagrams.pop())
            .map(|data| usize::from_be_bytes(data[..8].try_into().unwrap()))
            .collect();
        let fitting = DATAGRAM_SEND_BUFFER / (LENGTH + DATAGRAM_OVERHEAD);
        assert_eq!(kept, (sent - fitting..sent).collect::<Vec<_>>());
        assert_eq!(blocked.len(), 1, "one wake-up is enough");
    }
}
