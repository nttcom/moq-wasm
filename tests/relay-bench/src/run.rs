//! What every task of one run shares.

use std::{
    fmt::Display,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context as _;
use moqt::{CertificateVerification, ClientConfig, Version};
use serde::Serialize;
use tokio::time::{Instant, sleep_until, timeout};

use crate::{delivery::Window, histogram::Histogram};

/// How long one connect or request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const LOGGED_ERRORS: u64 = 10;

#[derive(Debug, Clone, Copy)]
pub enum ErrorKind {
    Connect,
    Subscribe,
    Publish,
    StreamReset,
    Read,
}

#[derive(Default, Serialize)]
pub struct Errors {
    pub connect: AtomicU64,
    pub subscribe: AtomicU64,
    pub publish: AtomicU64,
    pub stream_reset: AtomicU64,
    pub read: AtomicU64,
}

pub struct Run {
    pub url: String,
    pub warmup: Duration,
    pub measure: Duration,
    started: Instant,
    /// Set before the first object is published.
    pub window: OnceLock<Window>,
    pub errors: Errors,
    logged_errors: AtomicU64,
    pub latency_us: Histogram,
    pub setup_us: Histogram,
    pub publish_lag_us: Histogram,
    pub delivered: AtomicU64,
    pub duplicated: AtomicU64,
    pub corrupt: AtomicU64,
    pub bytes_delivered: AtomicU64,
}

impl Run {
    pub fn new(url: String, warmup: Duration, measure: Duration) -> Self {
        Self {
            url,
            warmup,
            measure,
            started: Instant::now(),
            window: OnceLock::new(),
            errors: Errors::default(),
            logged_errors: AtomicU64::new(0),
            latency_us: Histogram::default(),
            setup_us: Histogram::default(),
            publish_lag_us: Histogram::default(),
            delivered: AtomicU64::new(0),
            duplicated: AtomicU64::new(0),
            corrupt: AtomicU64::new(0),
            bytes_delivered: AtomicU64::new(0),
        }
    }

    pub fn client_config() -> ClientConfig {
        ClientConfig {
            certificate_verification: CertificateVerification::Disabled,
            versions: vec![Version::Draft18],
            // A session that reconnected by itself would hide the failure.
            follow_go_away: false,
            ..ClientConfig::default()
        }
    }

    pub fn now_ns(&self) -> u64 {
        self.started.elapsed().as_nanos() as u64
    }

    fn instant(&self, ns: u64) -> Instant {
        self.started + Duration::from_nanos(ns)
    }

    /// Fixes the measured window `warmup` from now.
    pub fn open_window(&self) -> Window {
        let start_ns = self.now_ns() + self.warmup.as_nanos() as u64;
        *self.window.get_or_init(|| Window {
            start_ns,
            end_ns: start_ns + self.measure.as_nanos() as u64,
        })
    }

    /// Tells whoever samples the relay when the window starts and ends, and
    /// returns its length as observed.
    pub async fn mark_window(&self, window: Window) -> Duration {
        sleep_until(self.instant(window.start_ns)).await;
        eprintln!("MEASURE_START");
        let start = Instant::now();
        sleep_until(self.instant(window.end_ns)).await;
        eprintln!("MEASURE_END");
        start.elapsed()
    }

    pub fn error(&self, kind: ErrorKind, error: impl Display) {
        let counter = match kind {
            ErrorKind::Connect => &self.errors.connect,
            ErrorKind::Subscribe => &self.errors.subscribe,
            ErrorKind::Publish => &self.errors.publish,
            ErrorKind::StreamReset => &self.errors.stream_reset,
            ErrorKind::Read => &self.errors.read,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        if self.logged_errors.fetch_add(1, Ordering::Relaxed) < LOGGED_ERRORS {
            eprintln!("{kind:?} error: {error}");
        }
    }

    /// Runs one connect or request, counting its failure as `kind`.
    pub async fn request<T, E: Into<anyhow::Error>>(
        &self,
        kind: ErrorKind,
        request: impl Future<Output = Result<T, E>>,
    ) -> anyhow::Result<T> {
        let answer = match timeout(REQUEST_TIMEOUT, request).await {
            Ok(answer) => answer.map_err(Into::into),
            Err(elapsed) => Err(elapsed.into()),
        };
        answer
            .inspect_err(|error| self.error(kind, format!("{error:#}")))
            .with_context(|| format!("{kind:?} failed"))
    }
}
