use anyhow::ensure;
use telemetry::client_report::{ClientReport, MAX_RECORDS};

const MAX_LABEL_CHARS: usize = 128;
const MAX_RENDITIONS_PER_SAMPLE: usize = 16;
const MAX_CLOCK_OFFSET_MS: u64 = 86_400_000;

pub(super) fn parse_report(body: &[u8]) -> anyhow::Result<ClientReport> {
    let report: ClientReport = serde_json::from_slice(body)?;
    ensure!(
        report.logs.len() <= MAX_RECORDS
            && report.stats.len() <= MAX_RECORDS
            && report.publisher_stats.len() <= MAX_RECORDS
            && report.spans.len() <= MAX_RECORDS,
        "a report carries at most {MAX_RECORDS} logs, stats, publisher stats and spans each"
    );
    ensure!(
        report.publisher_stats.iter().all(|stats| {
            stats
                .video
                .as_ref()
                .is_none_or(|video| video.renditions.len() <= MAX_RENDITIONS_PER_SAMPLE)
        }),
        "a publisher stats sample carries at most {MAX_RENDITIONS_PER_SAMPLE} renditions"
    );
    // A malformed id makes the collector reject the whole batch.
    let span_ids = report.spans.iter().flat_map(|span| {
        [
            (Some(&span.trace_id), 32),
            (Some(&span.span_id), 16),
            (span.parent_span_id.as_ref(), 16),
        ]
    });
    let log_ids = report
        .logs
        .iter()
        .flat_map(|log| [(log.trace_id.as_ref(), 32), (log.span_id.as_ref(), 16)]);
    for (id, len) in span_ids
        .chain(log_ids)
        .filter_map(|(id, len)| Some((id?, len)))
    {
        ensure!(
            id.len() == len && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "id {id:?} is not {len} hex digits"
        );
    }
    let player_labels = report
        .stats
        .iter()
        .map(|stats| (&stats.track_namespace, &stats.media_source));
    let publisher_labels = report
        .publisher_stats
        .iter()
        .map(|stats| (&stats.track_namespace, &stats.media_source));
    let stats_labels = player_labels
        .chain(publisher_labels)
        .flat_map(|(track_namespace, media_source)| {
            [
                ("trackNamespace", track_namespace),
                ("mediaSource", media_source),
            ]
        })
        .filter_map(|(name, label)| Some((name, label.as_ref()?)));
    let rendition_labels = report.publisher_stats.iter().flat_map(|stats| {
        stats
            .video
            .iter()
            .flat_map(|video| video.renditions.keys())
            .map(|name| ("rendition", name))
    });
    let required = [("clientId", &report.client_id), ("page", &report.page)];
    for (name, label) in required
        .into_iter()
        .chain(stats_labels)
        .chain(rendition_labels)
    {
        ensure!(
            !label.is_empty() && label.chars().count() <= MAX_LABEL_CHARS,
            "{name} is empty or longer than {MAX_LABEL_CHARS} characters"
        );
    }
    Ok(report)
}

/// Replaces every record time more than a day from `now_ms` by `now_ms`.
pub(super) fn bound_record_times(report: &mut ClientReport, now_ms: u64) {
    // The collector inserts the records of all its senders in one batch, and
    // ClickHouse rejects a batch spread over too many daily partitions.
    let off = |time_ms: u64| time_ms.abs_diff(now_ms) > MAX_CLOCK_OFFSET_MS;
    let times = report
        .logs
        .iter_mut()
        .map(|log| &mut log.time_ms)
        .chain(report.stats.iter_mut().map(|stats| &mut stats.time_ms))
        .chain(
            report
                .publisher_stats
                .iter_mut()
                .map(|stats| &mut stats.time_ms),
        );
    for time_ms in times {
        if off(*time_ms) {
            *time_ms = now_ms;
        }
    }
    for span in &mut report.spans {
        // Both ends move together, so the span cannot end before it starts.
        if off(span.start_time_ms) || off(span.end_time_ms) {
            span.start_time_ms = now_ms;
            span.end_time_ms = now_ms;
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use telemetry::client_report::{ClientService, MAX_RECORDS};

    use super::{MAX_CLOCK_OFFSET_MS, MAX_RENDITIONS_PER_SAMPLE, bound_record_times, parse_report};

    fn time_around(now_ms: u64) -> impl Strategy<Value = u64> {
        let edge = MAX_CLOCK_OFFSET_MS as i64;
        prop_oneof![
            Just(0),
            Just(u64::MAX),
            any::<u64>(),
            (-edge - 2..=edge + 2).prop_map(move |offset| now_ms.saturating_add_signed(offset)),
            prop_oneof![
                Just(-edge - 1),
                Just(-edge),
                Just(0),
                Just(edge),
                Just(edge + 1)
            ]
            .prop_map(move |offset| now_ms.saturating_add_signed(offset)),
        ]
    }

    proptest! {
        #[test]
        fn record_times_end_up_within_a_day_of_now(
            (now_ms, times) in (MAX_CLOCK_OFFSET_MS * 2..u64::MAX / 2)
                .prop_flat_map(|now_ms| (Just(now_ms), prop::array::uniform5(time_around(now_ms))))
        ) {
            // Arrange
            let [log, player, publisher, start, end] = times;
            let body = json!({
                "clientId": "c1",
                "page": "p",
                "logs": [{ "timeMs": log, "level": "warn", "target": "moqt", "message": "m" }],
                "stats": [{ "timeMs": player, "values": {} }],
                "publisherStats": [{ "timeMs": publisher }],
                "spans": [{
                    "traceId": "0123456789abcdef0123456789abcdef",
                    "spanId": "0123456789abcdef",
                    "name": "s",
                    "startTimeMs": start,
                    "endTimeMs": end,
                }],
            });
            let mut report = parse_report(body.to_string().as_bytes()).unwrap();

            // Act
            bound_record_times(&mut report, now_ms);

            // Assert
            let span = &report.spans[0];
            let outputs = [
                report.logs[0].time_ms,
                report.stats[0].time_ms,
                report.publisher_stats[0].time_ms,
                span.start_time_ms,
                span.end_time_ms,
            ];
            let in_range = |time_ms: u64| time_ms.abs_diff(now_ms) <= MAX_CLOCK_OFFSET_MS;
            for output in outputs {
                prop_assert!(in_range(output), "{output} is off {now_ms}");
            }
            for (input, output) in times.iter().zip(outputs).take(3) {
                if in_range(*input) {
                    prop_assert_eq!(output, *input);
                }
            }
            if in_range(start) && in_range(end) {
                prop_assert_eq!((span.start_time_ms, span.end_time_ms), (start, end));
            }
            if end >= start {
                prop_assert!(span.end_time_ms >= span.start_time_ms);
            }
        }
    }

    #[test]
    fn a_report_reads_the_stats_it_knows_and_ignores_the_rest() {
        // Arrange
        let body = json!({
            "clientId": "c1",
            "page": "live-viewer",
            "stats": [{ "timeMs": 1, "values": { "bufferMs": 120.5, "videoDrops": "0/0", "maxArrivalGapMs": { "video": 40 }, "arrivalDelayMs": { "audio": 8, "video": 2254 } } }],
        });

        // Act
        let report = parse_report(body.to_string().as_bytes()).unwrap();

        // Assert
        let values = &report.stats[0].values;
        assert_eq!(values.buffer_ms, Some(120.5));
        assert_eq!(values.viewer_delay_ms, None);
        assert_eq!(values.max_arrival_gap_ms.video, Some(40.0));
        assert_eq!(values.arrival_delay_ms.audio, Some(8.0));
        assert_eq!(values.arrival_delay_ms.video, Some(2254.0));
        assert!(report.logs.is_empty());
    }

    #[test]
    fn a_report_names_its_client_service_and_defaults_to_the_browser() {
        // Arrange
        let cli = json!({ "clientId": "c1", "page": "subscribe", "service": "moq-cli" });
        let browser = json!({ "clientId": "c1", "page": "live-viewer" });

        // Act
        let cli = parse_report(cli.to_string().as_bytes()).unwrap();
        let browser = parse_report(browser.to_string().as_bytes()).unwrap();

        // Assert
        assert_eq!(cli.service, ClientService::MoqCli);
        assert_eq!(browser.service, ClientService::Browser);
    }

    #[test]
    fn a_report_of_an_unknown_service_is_rejected() {
        // Arrange
        let body = json!({ "clientId": "c1", "page": "p", "service": "relay" });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_report_with_too_many_logs_is_rejected() {
        // Arrange
        let log = json!({ "timeMs": 1, "level": "warn", "target": "moqt", "message": "m" });
        let body = json!({ "clientId": "c1", "page": "p", "logs": vec![log; MAX_RECORDS + 1] });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_span_with_a_malformed_trace_id_is_rejected() {
        // Arrange
        let span = json!({ "traceId": "xyz", "spanId": "0123456789abcdef", "name": "s", "startTimeMs": 1, "endTimeMs": 2 });
        let body = json!({ "clientId": "c1", "page": "p", "spans": [span] });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_log_with_a_malformed_span_id_is_rejected() {
        // Arrange
        let log = json!({ "timeMs": 1, "level": "info", "target": "moqt", "message": "m", "traceId": "0123456789abcdef0123456789abcdef", "spanId": "xyz" });
        let body = json!({ "clientId": "c1", "page": "p", "logs": [log] });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_track_namespace_over_the_label_limit_is_rejected() {
        // Arrange
        let stats = json!({ "timeMs": 1, "trackNamespace": "n".repeat(129), "values": {} });
        let body = json!({ "clientId": "c1", "page": "p", "stats": [stats] });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_publisher_s_media_source_over_the_label_limit_is_rejected() {
        // Arrange
        let stats = json!({ "timeMs": 1, "mediaSource": "s".repeat(129), "audio": {} });
        let body = json!({ "clientId": "c1", "page": "p", "publisherStats": [stats] });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_publisher_s_rendition_name_over_the_label_limit_is_rejected() {
        // Arrange
        let mut renditions = serde_json::Map::new();
        renditions.insert("r".repeat(129), json!({}));
        let stats = json!({ "timeMs": 1, "video": { "renditions": renditions } });
        let body = json!({ "clientId": "c1", "page": "p", "publisherStats": [stats] });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_publisher_s_sample_with_more_than_16_renditions_is_rejected() {
        // Arrange
        let renditions: serde_json::Map<String, serde_json::Value> = (0
            ..=MAX_RENDITIONS_PER_SAMPLE)
            .map(|index| (format!("r{index}"), json!({})))
            .collect();
        let stats = json!({ "timeMs": 1, "video": { "renditions": renditions } });
        let body = json!({ "clientId": "c1", "page": "p", "publisherStats": [stats] });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_publisher_s_sample_with_16_renditions_is_accepted() {
        // Arrange
        let renditions: serde_json::Map<String, serde_json::Value> = (0..MAX_RENDITIONS_PER_SAMPLE)
            .map(|index| (format!("r{index}"), json!({})))
            .collect();
        let stats = json!({ "timeMs": 1, "video": { "renditions": renditions } });
        let body = json!({ "clientId": "c1", "page": "p", "publisherStats": [stats] });

        // Act
        let report = parse_report(body.to_string().as_bytes()).unwrap();

        // Assert
        let video = report.publisher_stats[0].video.as_ref().unwrap();
        assert_eq!(video.renditions.len(), MAX_RENDITIONS_PER_SAMPLE);
    }

    #[test]
    fn a_report_without_a_client_id_is_rejected() {
        // Arrange
        let body = json!({ "clientId": "", "page": "p" });

        // Act / Assert
        assert!(parse_report(body.to_string().as_bytes()).is_err());
    }
}
