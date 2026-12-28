use std::time::Duration;

use crate::modules::executor;

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectPhase {
    Dns,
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
    Connect,
    Attempt,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Accept,
}

#[derive(Debug)]
pub(crate) struct ConnectTiming {
    operation: Operation,
    connect_id: Option<String>,
    attempt_id: Option<String>,
    transport: Option<&'static str>,
    remote_address: Option<std::net::SocketAddr>,
    started: Duration,
    start_offset: Option<Duration>,
    pending: Option<(ConnectPhase, Duration)>,
    phases: [Option<Duration>; PHASE_COUNT],
    outcome: &'static str,
    error: Option<String>,
    absorbed: bool,
}

impl ConnectTiming {
    fn new(operation: Operation) -> Self {
        Self {
            operation,
            connect_id: None,
            attempt_id: None,
            transport: None,
            remote_address: None,
            started: executor::now(),
            start_offset: None,
            pending: None,
            phases: [None; PHASE_COUNT],
            outcome: "cancelled",
            error: None,
            absorbed: false,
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
        let mut timing = Self::new(Operation::Attempt);
        timing.connect_id = self.connect_id.clone();
        timing.transport = Some(transport);
        timing.start_offset = Some(executor::now() - self.started);
        timing
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn accept() -> Self {
        Self::new(Operation::Accept)
    }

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

    pub(crate) fn set_remote_address(&mut self, remote: std::net::SocketAddr) {
        self.remote_address = Some(remote);
    }

    pub(crate) fn enter(&mut self, phase: ConnectPhase) {
        let now = executor::now();
        self.end_phase(now);
        self.pending = Some((phase, now));
    }

    pub(crate) fn complete<T>(&mut self, result: &anyhow::Result<T>) {
        if result.is_ok() {
            self.end_phase(executor::now());
            self.outcome = "ok";
        } else {
            self.outcome = "failed";
            self.error = result.as_ref().err().map(|error| format!("{error:#}"));
        }
    }

    pub(crate) fn finish<T>(mut self, result: &anyhow::Result<T>) {
        self.complete(result);
    }

    pub(crate) fn take_over(&mut self, mut attempt: ConnectTiming) {
        self.attempt_id = attempt.attempt_id.take();
        self.transport = attempt.transport;
        self.start_offset = attempt.start_offset;
        for (phase, attempt_phase) in self.phases.iter_mut().zip(attempt.phases) {
            if attempt_phase.is_some() {
                *phase = attempt_phase;
            }
        }
        attempt.absorbed = true;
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
        if cfg!(target_arch = "wasm32") || self.absorbed {
            return;
        }
        let now = executor::now();
        let elapsed_ms = millis(now - self.started);
        let start_offset_ms = self.start_offset.map(millis);
        macro_rules! log_timing {
            ($level:ident, $message:literal) => {
                tracing::$level!(
                    connect_id = self.connect_id.as_deref(),
                    connect_attempt_id = self.attempt_id.as_deref(),
                    transport = self.transport,
                    remote_address = ?self.remote_address,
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
                    error = self.error.as_deref(),
                    $message
                )
            };
        }
        match self.operation {
            Operation::Connect if self.outcome == "ok" => {
                log_timing!(info, "transport connected");
            }
            Operation::Connect => log_timing!(debug, "transport connect finished"),
            Operation::Attempt => log_timing!(info, "transport attempt finished"),
            Operation::Accept => {
                let tls_pending = matches!(self.pending, Some((ConnectPhase::TlsHandshake, _)));
                if self.outcome != "ok" && tls_pending {
                    log_timing!(debug, "transport accept finished");
                } else {
                    log_timing!(info, "transport accept finished");
                }
            }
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

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::time::Duration;

    use super::{ConnectPhase, ConnectTiming};
    use crate::modules::test_support::capture_telemetry;

    #[tokio::test(start_paused = true)]
    async fn an_attempt_reports_its_remote_address_start_offset_and_phase_times() {
        // Arrange: the clock starts well past the process origin
        let (telemetry, _guard) = capture_telemetry();
        tokio::time::advance(Duration::from_secs(10)).await;
        let connect = ConnectTiming::connect();
        tokio::time::advance(Duration::from_millis(100)).await;
        let mut attempt = connect.attempt("QUIC");
        attempt.set_remote_address("127.0.0.1:4433".parse().unwrap());

        // Act
        attempt.enter(ConnectPhase::Dns);
        tokio::time::advance(Duration::from_millis(30)).await;
        attempt.finish(&anyhow::Ok(()));

        // Assert
        let events = telemetry.events("transport attempt finished");
        let remote_address = events[0].field("remote_address").unwrap();
        assert!(remote_address.contains("127.0.0.1:4433"));
        assert_eq!(events[0].field("start_offset_ms"), Some("100"));
        assert_eq!(events[0].field("dns_ms"), Some("30"));
        assert_eq!(events[0].field("elapsed_ms"), Some("30"));
    }
}
