//! Sends the app's `tracing` logs and spans, and player and audio publisher
//! stats it registers, to the observability server's `/api/client-telemetry`,
//! as the browser and Python SDKs' `telemetry` option does. Records under a
//! session carry the session's latest token, so the server files them under
//! its app; others go untokenized.
mod flush_task;
mod report_batches;
mod reporter;
mod session_scope;
mod stats_reports;

use std::sync::Arc;

pub use telemetry::client_report::{
    AudioInputStatValues, AudioPublisherStatValues, PerMediaKind, PlayerStatValues,
};
use telemetry_report::{
    ClientSpan, SpanRecordLayer, carry_scope, continue_trace_from_traceparent, current_scope,
    current_traceparent, log_record, now_ms, random_u64, token_of,
};
use tracing::{Event, Subscriber, level_filters::LevelFilter};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

use flush_task::FlushTask;
use report_batches::ReportBatches;
use reporter::Reporter;
pub(crate) use session_scope::SessionScope;
use stats_reports::StatsRegistry;
pub use stats_reports::StatsReport;

#[derive(Debug, Clone)]
pub struct TelemetryOptions {
    /// The observability server's origin (`https://observability.example`);
    /// reports go to its `/api/client-telemetry`.
    pub url: String,
    /// Names the app in each report; the server rejects every report when it
    /// is empty or over 128 characters.
    pub page: String,
}

/// Owns the task that posts the queued records every 10 s; dropping it stops
/// the task, so await `flush` before the app exits.
pub struct Telemetry {
    reporter: Arc<Reporter>,
    stats: Arc<StatsRegistry>,
    _flush_task: FlushTask,
}

impl Telemetry {
    /// Posts the records queued so far, one report per token, each waiting
    /// 5 s at most. A failed report's records are dropped, not retried.
    pub async fn flush(&self) {
        self.reporter.flush().await;
    }
}

/// Returns a layer that queues each event as a log and each closed INFO or
/// higher span, and the `Telemetry` that posts them. Add it to your
/// `tracing_subscriber::registry()`, filtered to the levels to send, before
/// `connect`: records of the session's `moqt` tasks and of futures passed to
/// `Session::scoped` then carry its token, and requests carry the current
/// span's trace as TRACE_CONTEXT. Panics outside a Tokio runtime.
pub fn layer<S>(options: TelemetryOptions) -> (impl Layer<S>, Telemetry)
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    moqt::executor::set_spawn_wrapper(carry_scope);
    moqt::set_trace_context_provider(current_traceparent);
    moqt::set_trace_context_joiner(continue_trace_from_traceparent);
    let batches = ReportBatches::default();
    let spans = batches.clone();
    let span_layer = SpanRecordLayer {
        now_ms,
        random_byte: || random_u64() as u8,
        emit: move |span: ClientSpan, scope: Option<u64>| spans.push_span(token_of(scope), span),
    };
    let layer = LogLayer(batches.clone()).and_then(span_layer.with_filter(LevelFilter::INFO));
    let stats = Arc::new(StatsRegistry::default());
    let reporter = Arc::new(Reporter::new(
        &options.url,
        options.page,
        batches,
        stats.clone(),
    ));
    let telemetry = Telemetry {
        _flush_task: FlushTask::run(reporter.clone()),
        reporter,
        stats,
    };
    (layer, telemetry)
}

struct LogLayer(ReportBatches);

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        self.0
            .push_log(token_of(current_scope()), log_record(event, now_ms()));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use serde_json::Value;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::{
        ConnectOptions,
        test_support::{FakeTelemetryServer, TestRelay},
    };

    fn report_with<'a>(reports: &'a [Value], message: &str) -> &'a Value {
        reports
            .iter()
            .find(|report| {
                report["logs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|log| log["message"] == message)
            })
            .unwrap_or_else(|| panic!("no report holds {message:?}: {reports:?}"))
    }

    fn install(server: &FakeTelemetryServer) -> (tracing::subscriber::DefaultGuard, Telemetry) {
        let (layer, telemetry) = layer(TelemetryOptions {
            url: format!("{}/", server.url),
            page: "test-app".to_string(),
        });
        let subscriber = tracing_subscriber::registry().with(layer);
        (telemetry_otlp::testing::set_default(subscriber), telemetry)
    }

    #[tokio::test]
    async fn a_log_under_a_session_is_posted_with_its_token_and_one_outside_without() {
        // Arrange
        let mut server = FakeTelemetryServer::spawn(200).await;
        let (_guard, telemetry) = install(&server);
        let relay = TestRelay::spawn("telemetry-session-token");
        let session = relay
            .connect_with(ConnectOptions {
                token: Some("session-token".to_string()),
                ..ConnectOptions::default()
            })
            .await;

        // Act
        tokio::spawn(session.scoped(async { tracing::info!("inside the session") }))
            .await
            .unwrap();
        tracing::info!("outside any session");
        telemetry.flush().await;

        // Assert: the session's connect span carries its token as well
        let reports = server.reports();
        let inside = report_with(&reports, "inside the session");
        assert_eq!(inside["token"], "session-token");
        assert_eq!(inside["service"], "rust");
        assert_eq!(inside["page"], "test-app");
        let session_spans: Vec<_> = inside["spans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|span| &span["name"])
            .collect();
        assert!(
            session_spans.contains(&&Value::from("moqt.session.connect")),
            "{inside}"
        );
        assert_eq!(
            report_with(&reports, "outside any session")["token"],
            Value::Null
        );
    }

    #[tokio::test]
    async fn a_span_under_a_session_is_posted_with_its_token() {
        // Arrange
        let mut server = FakeTelemetryServer::spawn(200).await;
        let (_guard, telemetry) = install(&server);
        let token = Arc::new(Mutex::new("token".to_string()));
        let scope = SessionScope::new(Some(&token));

        // Act
        scope
            .scoped(async {
                tracing::info_span!("request")
                    .in_scope(|| tracing::debug_span!("detail").in_scope(|| {}));
            })
            .await;
        telemetry.flush().await;

        // Assert: the DEBUG span is not sent
        let reports = server.reports();
        let [report] = reports.as_slice() else {
            panic!("{reports:?}");
        };
        assert_eq!(report["token"], "token");
        let names: Vec<_> = report["spans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|span| span["name"].clone())
            .collect();
        assert_eq!(names, vec!["request"]);
    }

    #[tokio::test]
    async fn a_log_after_a_token_refresh_carries_the_new_token() {
        // Arrange
        let mut server = FakeTelemetryServer::spawn(200).await;
        let (_guard, telemetry) = install(&server);
        let token = Arc::new(Mutex::new("first".to_string()));
        let scope = SessionScope::new(Some(&token));
        *token.lock().unwrap() = "second".to_string();

        // Act
        scope.scoped(async { tracing::info!("refreshed") }).await;
        telemetry.flush().await;

        // Assert
        assert_eq!(
            report_with(&server.reports(), "refreshed")["token"],
            "second"
        );
    }

    #[tokio::test]
    async fn a_token_the_server_rejected_is_left_out_of_later_reports() {
        // Arrange
        let mut server = FakeTelemetryServer::spawn(401).await;
        let (_guard, telemetry) = install(&server);
        let token = Arc::new(Mutex::new("rejected".to_string()));
        let scope = SessionScope::new(Some(&token));
        scope.scoped(async { tracing::info!("first") }).await;
        telemetry.flush().await;

        // Act
        scope.scoped(async { tracing::info!("second") }).await;
        telemetry.flush().await;

        // Assert
        let reports = server.reports();
        assert_eq!(report_with(&reports, "first")["token"], "rejected");
        assert_eq!(report_with(&reports, "second")["token"], Value::Null);
    }

    #[tokio::test]
    async fn player_and_publisher_stats_are_posted_under_the_session_token() {
        // Arrange
        let mut server = FakeTelemetryServer::spawn(200).await;
        let (_guard, telemetry) = install(&server);
        let relay = TestRelay::spawn("telemetry-stats");
        let session = relay
            .connect_with(ConnectOptions {
                token: Some("session-token".to_string()),
                ..ConnectOptions::default()
            })
            .await;
        let namespace = ["anon".to_string(), "room".to_string()];
        let _player =
            telemetry.report_player_stats(&session, &namespace, "camera", || PlayerStatValues {
                viewer_delay_ms: Some(120.0),
                received_kbps: PerMediaKind {
                    video: Some(1500.0),
                    audio: None,
                },
                audio_breaks: Some(2.0),
                ..Default::default()
            });
        let _publisher = telemetry.report_publisher_stats(&session, &namespace, "mic", || {
            AudioPublisherStatValues {
                encoded_kbps: Some(64.0),
                input: AudioInputStatValues {
                    frames_per_second: Some(100.0),
                    sample_rate: Some(48_000.0),
                    number_of_channels: Some(1.0),
                    min_level_dbov: Some(-40.0),
                    mean_level_dbov: Some(-20.0),
                },
            }
        });

        // Act
        telemetry.flush().await;

        // Assert
        let reports = server.reports();
        let report = reports
            .iter()
            .find(|report| !report["stats"].as_array().unwrap().is_empty())
            .unwrap_or_else(|| panic!("no report holds stats: {reports:?}"));
        assert_eq!(report["token"], "session-token");
        let stats = report["stats"].as_array().unwrap();
        assert_eq!(stats.len(), 1);
        assert!(stats[0]["timeMs"].is_u64());
        assert_eq!(stats[0]["trackNamespace"], "anon/room");
        assert_eq!(stats[0]["mediaSource"], "camera");
        assert_eq!(stats[0]["values"]["viewerDelayMs"], 120.0);
        assert_eq!(stats[0]["values"]["receivedKbps"]["video"], 1500.0);
        assert_eq!(stats[0]["values"]["audioBreaks"], 2.0);
        let publisher = report["publisherStats"].as_array().unwrap();
        assert_eq!(publisher.len(), 1);
        assert!(publisher[0]["timeMs"].is_u64());
        assert_eq!(publisher[0]["trackNamespace"], "anon/room");
        assert_eq!(publisher[0]["mediaSource"], "mic");
        assert_eq!(publisher[0]["audio"]["encodedKbps"], 64.0);
        assert_eq!(publisher[0]["audio"]["input"]["framesPerSecond"], 100.0);
        assert_eq!(publisher[0]["audio"]["input"]["sampleRate"], 48_000.0);
        assert_eq!(publisher[0]["audio"]["input"]["numberOfChannels"], 1.0);
        assert_eq!(publisher[0]["audio"]["input"]["minLevelDbov"], -40.0);
        assert_eq!(publisher[0]["audio"]["input"]["meanLevelDbov"], -20.0);
    }

    #[tokio::test]
    async fn each_flush_samples_again_until_the_report_is_dropped() {
        // Arrange
        let mut server = FakeTelemetryServer::spawn(200).await;
        let (_guard, telemetry) = install(&server);
        let relay = TestRelay::spawn("telemetry-stats-sampling");
        let session = relay.connect().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let sampled = calls.clone();
        let report = telemetry.report_player_stats(&session, &[], "camera", move || {
            let call = sampled.fetch_add(1, Ordering::Relaxed) + 1;
            PlayerStatValues {
                viewer_delay_ms: Some(call as f64),
                ..Default::default()
            }
        });

        // Act
        telemetry.flush().await;
        telemetry.flush().await;
        drop(report);
        telemetry.flush().await;

        // Assert
        let reports = server.reports();
        let stats: Vec<_> = reports
            .iter()
            .filter_map(|report| report["stats"].as_array()?.first())
            .collect();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0]["values"]["viewerDelayMs"], 1.0);
        assert_eq!(stats[1]["values"]["viewerDelayMs"], 2.0);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn a_panicking_stats_closure_is_removed_and_others_still_report() {
        // Arrange
        let mut server = FakeTelemetryServer::spawn(200).await;
        let (_guard, telemetry) = install(&server);
        let relay = TestRelay::spawn("telemetry-stats-panic");
        let session = relay.connect().await;
        let panicking_calls = Arc::new(AtomicUsize::new(0));
        let panicking = panicking_calls.clone();
        let _panicking = telemetry.report_player_stats(&session, &[], "camera", move || {
            panicking.fetch_add(1, Ordering::Relaxed);
            panic!("stats failed");
        });
        let healthy_calls = Arc::new(AtomicUsize::new(0));
        let healthy = healthy_calls.clone();
        let _healthy = telemetry.report_player_stats(&session, &[], "screen", move || {
            let call = healthy.fetch_add(1, Ordering::Relaxed) + 1;
            PlayerStatValues {
                viewer_delay_ms: Some(call as f64),
                ..Default::default()
            }
        });

        // Act
        telemetry.flush().await;
        telemetry.flush().await;

        // Assert: the panicking closure ran once and the healthy one kept reporting
        assert_eq!(panicking_calls.load(Ordering::Relaxed), 1);
        assert_eq!(healthy_calls.load(Ordering::Relaxed), 2);
        let reports = server.reports();
        let stats: Vec<_> = reports
            .iter()
            .filter_map(|report| report["stats"].as_array()?.first())
            .collect();
        assert_eq!(stats.len(), 2);
        assert!(stats.iter().all(|stats| stats["mediaSource"] == "screen"));
        assert_eq!(stats[0]["values"]["viewerDelayMs"], 1.0);
        assert_eq!(stats[1]["values"]["viewerDelayMs"], 2.0);
        let warnings = reports
            .iter()
            .flat_map(|report| report["logs"].as_array().unwrap())
            .filter(|log| log["message"] == "stats sample closure panicked")
            .count();
        assert_eq!(warnings, 1);
    }

    #[tokio::test]
    async fn dropping_a_report_whose_closure_owns_another_ends_both() {
        // Arrange
        let mut server = FakeTelemetryServer::spawn(200).await;
        let (_guard, telemetry) = install(&server);
        let relay = TestRelay::spawn("telemetry-stats-nested");
        let session = relay.connect().await;
        let inner =
            telemetry.report_player_stats(&session, &[], "inner", PlayerStatValues::default);
        let outer = telemetry.report_player_stats(&session, &[], "outer", move || {
            let _owned = &inner;
            PlayerStatValues::default()
        });

        // Act
        drop(outer);
        telemetry.flush().await;

        // Assert
        let reports = server.reports();
        assert!(
            reports
                .iter()
                .all(|report| report["stats"].as_array().unwrap().is_empty()),
            "{reports:?}"
        );
    }
}
