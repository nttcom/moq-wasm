use std::time::Duration;

use crate::modules::executor;

/// Where a connect, a dial attempt or an accept is waiting. A failed or
/// cancelled one logs it as `pending_phase`; each finished phase that has a
/// `*_ms` field logs its duration there.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectPhase {
    Dns,
    /// The whole transport open of a connect; its duration is `elapsed_ms`.
    Transport,
    QuicHandshake,
    WebTransportConnect,
    WebTransportAccept,
    WebTransportRespond,
    TcpConnect,
    TlsHandshake,
    WebSocketUpgrade,
    QmuxSetup,
}

const PHASE_COUNT: usize = ConnectPhase::QmuxSetup as usize + 1;

impl ConnectPhase {
    fn name(self) -> &'static str {
        match self {
            Self::Dns => "dns",
            Self::Transport => "transport",
            Self::QuicHandshake => "quic_handshake",
            Self::WebTransportConnect => "web_transport_connect",
            Self::WebTransportAccept => "web_transport_accept",
            Self::WebTransportRespond => "web_transport_respond",
            Self::TcpConnect => "tcp_connect",
            Self::TlsHandshake => "tls_handshake",
            Self::WebSocketUpgrade => "web_socket_upgrade",
            Self::QmuxSetup => "qmux_setup",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Operation {
    /// A client's transport open, over every attempt it makes.
    Connect,
    /// One of a connect's dials.
    Attempt { start_offset: Duration },
    /// A server's handshake of one incoming connection.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Accept,
}

/// Times one `Operation` and logs it once, when it is dropped: `ok` or
/// `failed` after `finish`, `cancelled` otherwise, such as the loser of the
/// WebSocket race. The browser logs nothing.
#[derive(Debug)]
pub(crate) struct ConnectTiming {
    operation: Operation,
    /// Shared by the attempts of one connect.
    connect_id: Option<String>,
    /// Both ends log it: the initial destination connection ID of a QUIC or
    /// WebTransport dial, a WebSocket dial's upgrade header.
    attempt_id: Option<String>,
    transport: Option<&'static str>,
    started: Duration,
    pending: Option<(ConnectPhase, Duration)>,
    phases: [Option<Duration>; PHASE_COUNT],
    outcome: &'static str,
}

impl ConnectTiming {
    fn new(operation: Operation) -> Self {
        Self {
            operation,
            connect_id: None,
            attempt_id: None,
            transport: None,
            started: executor::now(),
            pending: None,
            phases: [None; PHASE_COUNT],
            outcome: "cancelled",
        }
    }

    pub(crate) fn connect() -> Self {
        #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
        let mut timing = Self::new(Operation::Connect);
        #[cfg(not(target_arch = "wasm32"))]
        {
            timing.connect_id = Some(random_id().to_string());
        }
        timing
    }

    pub(crate) fn attempt(&self, transport: &'static str) -> Self {
        let mut timing = Self::new(Operation::Attempt {
            start_offset: executor::now() - self.started,
        });
        timing.connect_id = self.connect_id.clone();
        timing.transport = Some(transport);
        timing
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn accept() -> Self {
        Self::new(Operation::Accept)
    }

    /// Gives this attempt a fresh random ID, drawn as quinn draws a dial's
    /// initial destination connection ID.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn assign_attempt_id(&mut self) -> quinn::ConnectionId {
        let id = random_id();
        self.attempt_id = Some(id.to_string());
        id
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_attempt_id(&mut self, id: String) {
        self.attempt_id = Some(id);
    }

    pub(crate) fn set_transport(&mut self, transport: &'static str) {
        self.transport = Some(transport);
    }

    /// Ends the pending phase and starts `phase`.
    pub(crate) fn enter(&mut self, phase: ConnectPhase) {
        let now = executor::now();
        self.end_phase(now);
        self.pending = Some((phase, now));
    }

    pub(crate) fn finish<T>(mut self, result: &anyhow::Result<T>) {
        if result.is_ok() {
            self.end_phase(executor::now());
            self.outcome = "ok";
        } else {
            self.outcome = "failed";
        }
    }

    fn end_phase(&mut self, now: Duration) {
        if let Some((phase, started)) = self.pending.take() {
            self.phases[phase as usize] = Some(now - started);
        }
    }

    fn phase_ms(&self, phase: ConnectPhase) -> Option<u64> {
        self.phases[phase as usize].map(millis)
    }
}

impl Drop for ConnectTiming {
    fn drop(&mut self) {
        // The browser's telemetry stays as it was.
        if cfg!(target_arch = "wasm32") {
            return;
        }
        let now = executor::now();
        let elapsed_ms = millis(now - self.started);
        let start_offset_ms = match self.operation {
            Operation::Attempt { start_offset } => Some(millis(start_offset)),
            Operation::Connect | Operation::Accept => None,
        };
        macro_rules! log_timing {
            ($message:literal) => {
                tracing::info!(
                    connect_id = self.connect_id.as_deref(),
                    connect_attempt_id = self.attempt_id.as_deref(),
                    transport = self.transport,
                    outcome = self.outcome,
                    pending_phase = self.pending.map(|(phase, _)| phase.name()),
                    pending_phase_ms = self.pending.map(|(_, started)| millis(now - started)),
                    elapsed_ms,
                    start_offset_ms,
                    dns_ms = self.phase_ms(ConnectPhase::Dns),
                    quic_handshake_ms = self.phase_ms(ConnectPhase::QuicHandshake),
                    web_transport_connect_ms = self.phase_ms(ConnectPhase::WebTransportConnect),
                    web_transport_accept_ms = self.phase_ms(ConnectPhase::WebTransportAccept),
                    web_transport_respond_ms = self.phase_ms(ConnectPhase::WebTransportRespond),
                    tcp_connect_ms = self.phase_ms(ConnectPhase::TcpConnect),
                    tls_handshake_ms = self.phase_ms(ConnectPhase::TlsHandshake),
                    web_socket_upgrade_ms = self.phase_ms(ConnectPhase::WebSocketUpgrade),
                    qmux_setup_ms = self.phase_ms(ConnectPhase::QmuxSetup),
                    $message
                )
            };
        }
        match self.operation {
            Operation::Connect => log_timing!("transport connect finished"),
            Operation::Attempt { .. } => log_timing!("transport attempt finished"),
            Operation::Accept => log_timing!("transport accept finished"),
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// quinn's default initial destination connection ID (`ClientConfig::new`):
/// 20 random bytes.
#[cfg(not(target_arch = "wasm32"))]
fn random_id() -> quinn::ConnectionId {
    use quinn_proto::{ConnectionIdGenerator, RandomConnectionIdGenerator};
    RandomConnectionIdGenerator::new(20).generate_cid()
}
