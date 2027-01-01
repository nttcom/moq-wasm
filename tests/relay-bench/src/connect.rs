//! Connections set up and closed as fast as a fixed concurrency allows.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, ensure};
use moqt::{Endpoint, QUIC, TerminationErrorCode, client::Session};
use tokio::{
    task::JoinSet,
    time::{Instant, timeout},
};

use crate::{
    run::{ErrorKind, Run},
    scenario::Scenario,
};

pub struct Outcome {
    pub measured: Duration,
    /// Sessions whose setup finished in the window.
    pub connections: u64,
}

pub async fn run(run: Arc<Run>, scenario: &Scenario) -> anyhow::Result<Outcome> {
    // An endpoint per worker, so that opening sockets is not what is measured.
    let endpoints = (0..scenario.concurrency)
        .map(|_| Endpoint::<QUIC>::create_client(&Run::client_config()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let window = run.open_window();
    let connections = Arc::new(AtomicU64::new(0));
    let mut workers = JoinSet::new();
    for endpoint in endpoints {
        workers.spawn(connect_repeatedly(
            run.clone(),
            endpoint,
            connections.clone(),
        ));
    }
    let measured = run.mark_window(window).await;
    while let Some(worker) = workers.join_next().await {
        worker.context("a connecting task panicked")?;
    }
    Ok(Outcome {
        measured,
        connections: connections.load(Ordering::Relaxed),
    })
}

/// An attempt is short, so a relay that starts listening between two
/// retransmissions of one handshake is found soon after.
pub async fn wait_until_accepting(url: &str) -> anyhow::Result<()> {
    let endpoint = Endpoint::<QUIC>::create_client(&Run::client_config())?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let connecting = async { endpoint.connect(url).await?.await };
        let failure = match timeout(Duration::from_millis(500), connecting).await {
            Ok(Ok(session)) => {
                Session::new(session).close().await;
                return Ok(());
            }
            Ok(Err(error)) => error,
            Err(elapsed) => elapsed.into(),
        };
        ensure!(
            Instant::now() < deadline,
            "the relay accepted no connection: {failure:#}"
        );
    }
}

async fn connect_repeatedly(run: Arc<Run>, endpoint: Endpoint<QUIC>, connections: Arc<AtomicU64>) {
    let window = *run.window.get().expect("opened before the workers");
    while run.now_ns() < window.end_ns {
        let started = run.now_ns();
        let connecting = async { endpoint.connect(&run.url).await?.await };
        let Ok(session) = run.request(ErrorKind::Connect, connecting).await else {
            continue;
        };
        let done = run.now_ns();
        if window.contains(done) {
            run.setup_us.record((done - started) / 1000);
            connections.fetch_add(1, Ordering::Relaxed);
        }
        // `close` would wait for the endpoint to drain.
        Session::new(session).close_with_error(TerminationErrorCode::NoError, "");
    }
}
