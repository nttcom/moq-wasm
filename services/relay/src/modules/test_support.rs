use std::time::Duration;

pub(crate) mod closed_spans;
pub(crate) mod directory_fixtures;
pub(crate) mod drain_steps;
pub(crate) mod event_spans;
pub(crate) mod in_memory_route_registry;
pub(crate) mod location_strategies;
pub(crate) mod mock_session;
pub(crate) mod namespace_steps;
pub(crate) mod relay_clients;
pub(crate) mod relay_context;
pub(crate) mod relay_harness;
pub(crate) mod running_session_workers;
pub(crate) mod scheduler_steps;
pub(crate) mod scripted_session;
pub(crate) mod send_task_steps;
pub(crate) mod steps;
pub(crate) mod stub_route_registry;
pub(crate) mod track_route_steps;
pub(crate) mod track_steps;

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn ns(path: &str) -> moqt::TrackNamespace {
    if path.is_empty() {
        return moqt::TrackNamespace::default();
    }
    moqt::TrackNamespace::from_fields(path.split('/'))
}

pub(crate) fn ns_path(track_namespace: &moqt::TrackNamespace) -> String {
    track_namespace.utf8_fields().unwrap_or_default().join("/")
}

/// Under a paused clock tokio advances time whenever the runtime is idle, so
/// the timeout fires while network I/O is still pending. Wrap only waits that
/// need no real I/O there.
pub(crate) async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(WAIT_TIMEOUT, future)
        .await
        .expect("the awaited future did not finish within the timeout")
}

/// Runs the relay until its session workers have no queued task left.
pub(crate) async fn settle() {
    let metrics = tokio::runtime::Handle::current().metrics();
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
        if metrics.worker_local_queue_depth(0) == 0 {
            return;
        }
    }
    panic!("the relay keeps running without another message");
}
