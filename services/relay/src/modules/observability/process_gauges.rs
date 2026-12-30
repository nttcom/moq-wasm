use std::time::SystemTime;

use opentelemetry::metrics::{Gauge, Meter};
use telemetry::relay_stats::ProcessStats;

use super::relay_token_expiry::seconds_until;

/// The relay-wide values of a snapshot as OTLP gauges, so HyperDX can chart
/// and alert on them.
pub struct ProcessGauges {
    rss: Gauge<u64>,
    cache_tracks: Gauge<u64>,
    cache_objects: Gauge<u64>,
    cache_payload: Gauge<u64>,
    disk_cache_payload: Gauge<u64>,
    disk_cache_max: Gauge<u64>,
    client_sessions: Gauge<u64>,
    draining: Gauge<u64>,
    relay_token_expires_in: Gauge<i64>,
    relay_token_expires_at: Option<u64>,
}

impl ProcessGauges {
    pub fn new(meter: &Meter) -> Self {
        let gauge =
            |name: &'static str, unit: &'static str| meter.u64_gauge(name).with_unit(unit).build();
        Self {
            rss: gauge("relay.process.rss", "By"),
            cache_tracks: gauge("relay.cache.tracks", "{track}"),
            cache_objects: gauge("relay.cache.objects", "{object}"),
            cache_payload: gauge("relay.cache.payload", "By"),
            disk_cache_payload: gauge("relay.disk_cache.payload", "By"),
            disk_cache_max: gauge("relay.disk_cache.max", "By"),
            client_sessions: gauge("relay.client_sessions", "{session}"),
            draining: gauge("relay.draining", "1"),
            relay_token_expires_in: meter
                .i64_gauge("relay.token.expires_in")
                .with_unit("s")
                .build(),
            relay_token_expires_at: None,
        }
    }

    /// Adds the seconds left until `AUTH_RELAY_TOKEN` expires, negative once
    /// it has, to every record. `None` sends no such gauge.
    pub(crate) fn with_relay_token_expiry(mut self, expires_at: Option<u64>) -> Self {
        self.relay_token_expires_at = expires_at;
        self
    }

    pub fn record(&self, process: &ProcessStats) {
        if let Some(rss_bytes) = process.rss_bytes {
            self.rss.record(rss_bytes, &[]);
        }
        self.cache_tracks.record(process.cache_tracks, &[]);
        self.cache_objects.record(process.cache_objects, &[]);
        self.cache_payload.record(process.cache_payload_bytes, &[]);
        self.disk_cache_payload
            .record(process.disk_cache_bytes, &[]);
        self.disk_cache_max
            .record(process.disk_cache_max_bytes, &[]);
        self.client_sessions.record(process.client_sessions, &[]);
        self.draining
            .record(u64::from(process.draining_since_ms.is_some()), &[]);
        if let Some(expires_at) = self.relay_token_expires_at {
            self.relay_token_expires_in
                .record(seconds_until(expires_at, SystemTime::now()), &[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::{
        InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
        data::{AggregatedMetrics, MetricData},
    };
    use telemetry::relay_stats::ProcessStats;

    use super::ProcessGauges;

    fn last_value(exporter: &InMemoryMetricExporter, name: &str) -> Option<u64> {
        let exported = exporter.get_finished_metrics().unwrap();
        let metric = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == name)?;
        match metric.data() {
            AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
                gauge.data_points().last().map(|point| point.value())
            }
            _ => None,
        }
    }

    #[test]
    fn a_snapshot_s_process_stats_become_gauges() {
        // Arrange
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let gauges = ProcessGauges::new(&provider.meter("relay"));
        let process = ProcessStats {
            rss_bytes: None,
            cache_tracks: 3,
            client_sessions: 2,
            draining_since_ms: Some(1),
            ..ProcessStats::default()
        };

        // Act
        gauges.record(&process);
        provider.force_flush().unwrap();

        // Assert: an unknown RSS sends no point rather than 0
        assert_eq!(last_value(&exporter, "relay.cache.tracks"), Some(3));
        assert_eq!(last_value(&exporter, "relay.client_sessions"), Some(2));
        assert_eq!(last_value(&exporter, "relay.draining"), Some(1));
        assert_eq!(last_value(&exporter, "relay.process.rss"), None);
    }

    #[test]
    fn a_passed_relay_token_expiry_is_a_negative_gauge() {
        // Arrange
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let gauges =
            ProcessGauges::new(&provider.meter("relay")).with_relay_token_expiry(Some(1_000));

        // Act
        gauges.record(&ProcessStats::default());
        provider.force_flush().unwrap();

        // Assert
        let exported = exporter.get_finished_metrics().unwrap();
        let expires_in = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == "relay.token.expires_in")
            .and_then(|metric| match metric.data() {
                AggregatedMetrics::I64(MetricData::Gauge(gauge)) => {
                    gauge.data_points().last().map(|point| point.value())
                }
                _ => None,
            });
        assert!(
            expires_in.is_some_and(|seconds| seconds < 0),
            "{expires_in:?}"
        );
    }
}
