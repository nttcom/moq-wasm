use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    sync::{Arc, LazyLock, Mutex},
};

use opentelemetry::{
    KeyValue,
    metrics::{Meter, MeterProvider as _},
};
use opentelemetry_sdk::metrics::{
    InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
    data::{AggregatedMetrics, MetricData},
};

use tracing::{
    Dispatch, Level, Subscriber,
    subscriber::{DefaultGuard, NoSubscriber},
};
use tracing_subscriber::fmt::MakeWriter;

use crate::{Dependency, Outcome};

thread_local! {
    static DEPENDENCY_CALLS: RefCell<Vec<(Dependency, Outcome)>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn record_dependency_call(dependency: Dependency, outcome: Outcome) {
    DEPENDENCY_CALLS.with_borrow_mut(|calls| calls.push((dependency, outcome)));
}

/// The calls `count_dependency_call` counted on this thread since the last
/// take. Tasks of a current-thread runtime count on the test's thread.
pub fn take_dependency_calls() -> Vec<(Dependency, Outcome)> {
    DEPENDENCY_CALLS.take()
}

/// A data point of a counter or gauge: its attributes as sorted `key=value`
/// strings, and its value.
pub type MetricPoint = (Vec<String>, i64);

/// A meter whose counters and gauges a test reads back.
pub struct CapturedMetrics {
    exporter: InMemoryMetricExporter,
    provider: SdkMeterProvider,
}

impl Default for CapturedMetrics {
    fn default() -> Self {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        Self { exporter, provider }
    }
}

impl CapturedMetrics {
    pub fn meter(&self) -> Meter {
        self.provider.meter("test")
    }

    /// Exports what was recorded and returns each metric's points, sorted.
    pub fn collect(self) -> BTreeMap<String, Vec<MetricPoint>> {
        self.provider.force_flush().expect("the metrics export");
        let exported = self
            .exporter
            .get_finished_metrics()
            .expect("the exported metrics");
        exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .map(|metric| {
                let mut points: Vec<MetricPoint> = match metric.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => sum
                        .data_points()
                        .map(|point| metric_point(point.attributes(), point.value() as i64))
                        .collect(),
                    AggregatedMetrics::U64(MetricData::Gauge(gauge)) => gauge
                        .data_points()
                        .map(|point| metric_point(point.attributes(), point.value() as i64))
                        .collect(),
                    AggregatedMetrics::I64(MetricData::Gauge(gauge)) => gauge
                        .data_points()
                        .map(|point| metric_point(point.attributes(), point.value()))
                        .collect(),
                    _ => unimplemented!("a metric kind no test reads yet"),
                };
                points.sort();
                (metric.name().to_string(), points)
            })
            .collect()
    }
}

fn metric_point<'a>(attributes: impl Iterator<Item = &'a KeyValue>, value: i64) -> MetricPoint {
    let mut attributes: Vec<String> = attributes
        .map(|attribute| format!("{}={}", attribute.key, attribute.value))
        .collect();
    attributes.sort();
    (attributes, value)
}

/// Keeps `tracing-core` out of its single-dispatcher mode, where a callsite's
/// interest is cached from the default of whichever thread registers it first:
/// a concurrent test without a subscriber would cache `never` and disable the
/// capturing test's spans and events.
static SECOND_DISPATCHER: LazyLock<Dispatch> =
    LazyLock::new(|| Dispatch::new(NoSubscriber::default()));

/// `tracing::subscriber::set_default` for a test that captures spans or
/// events: the callsites it shares with concurrent tests stay enabled for it.
#[expect(
    clippy::disallowed_methods,
    reason = "the wrapper that keeps the second dispatcher"
)]
pub fn set_default(subscriber: impl Subscriber + Send + Sync + 'static) -> DefaultGuard {
    LazyLock::force(&SECOND_DISPATCHER);
    tracing::subscriber::set_default(subscriber)
}

/// The human-readable log of a test, for asserting on events.
#[derive(Clone, Default)]
pub struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    /// Captures the `DEBUG` and higher logs of this thread, which runs every
    /// task of a `#[tokio::test]`, until the guard drops.
    pub fn start() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(Level::DEBUG)
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        (logs, set_default(subscriber))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl io::Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for CapturedLogs {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
