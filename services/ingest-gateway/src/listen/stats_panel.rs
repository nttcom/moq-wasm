use std::{
    collections::HashMap,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use broadcast::{Broadcast, StreamRecord};
use moqt::{TransportStats, executor};
use tokio::task::JoinHandle;

const LABEL_WIDTH: usize = 40;
const BAR_WIDTH: usize = 30;
const REFRESH_INTERVAL: Duration = Duration::from_millis(100);
const DELTA_INTERVAL: Duration = Duration::from_secs(1);
const CLEAR_SCREEN: &str = "\x1b[2J";
const CURSOR_HOME: &str = "\x1b[H";
const CLEAR_BELOW_CURSOR: &str = "\x1b[J";
const CLEAR_TO_LINE_END: &str = "\x1b[K";

#[derive(Clone, Default)]
pub struct ConnectionRegistry {
    connections: Arc<Mutex<Vec<RegisteredConnection>>>,
    next_id: Arc<AtomicU64>,
}

struct RegisteredConnection {
    id: u64,
    label: String,
    broadcast: Broadcast,
}

pub struct Registration {
    registry: ConnectionRegistry,
    id: u64,
}

impl ConnectionRegistry {
    pub fn register(&self, label: String, broadcast: &Broadcast) -> Registration {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.connections.lock().unwrap().push(RegisteredConnection {
            id,
            label,
            broadcast: broadcast.clone(),
        });
        Registration {
            registry: self.clone(),
            id,
        }
    }

    fn snapshot(&self) -> Vec<(u64, StatsRow)> {
        self.connections
            .lock()
            .unwrap()
            .iter()
            .map(|c| {
                let row = StatsRow {
                    label: c.label.clone(),
                    stats: c.broadcast.transport_stats(),
                    previous: None,
                    streams: c.broadcast.streams(),
                };
                (c.id, row)
            })
            .collect()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.registry
            .connections
            .lock()
            .unwrap()
            .retain(|c| c.id != self.id);
    }
}

pub struct StatsPanel {
    _task: JoinHandle<()>,
}

impl StatsPanel {
    pub fn run(registry: ConnectionRegistry) -> Self {
        Self {
            _task: tokio::spawn(async move {
                let mut checkpoints: HashMap<u64, (Instant, TransportStats)> = HashMap::new();
                let mut interval = tokio::time::interval(REFRESH_INTERVAL);
                let _ = write!(std::io::stdout(), "{CLEAR_SCREEN}");
                loop {
                    interval.tick().await;
                    let rows = rows_since_checkpoints(
                        registry.snapshot(),
                        &mut checkpoints,
                        Instant::now(),
                    );
                    let table = render_table(&rows);
                    let mut stdout = std::io::stdout().lock();
                    let _ = write!(stdout, "{CURSOR_HOME}{table}{CLEAR_BELOW_CURSOR}");
                    let _ = stdout.flush();
                }
            }),
        }
    }
}

/// Fills each row's `previous` counters from its connection's checkpoint, renews
/// checkpoints older than `DELTA_INTERVAL`, and forgets ended connections.
fn rows_since_checkpoints(
    snapshot: Vec<(u64, StatsRow)>,
    checkpoints: &mut HashMap<u64, (Instant, TransportStats)>,
    now: Instant,
) -> Vec<StatsRow> {
    checkpoints.retain(|id, _| snapshot.iter().any(|(listed, _)| listed == id));
    snapshot
        .into_iter()
        .map(|(id, mut row)| {
            let checkpoint = checkpoints.get(&id).copied();
            row.previous = checkpoint.map(|(_, stats)| stats);
            if checkpoint.is_none_or(|(at, _)| now.duration_since(at) >= DELTA_INTERVAL) {
                checkpoints.insert(id, (now, row.stats));
            }
            row
        })
        .collect()
}

struct StatsRow {
    label: String,
    stats: TransportStats,
    previous: Option<TransportStats>,
    streams: Vec<StreamRecord>,
}

const HEADER: &str = "connection                                  rtt     cwnd      sent  lost  cong_ev  stream_blocked  data_blocked  max_stream_data";

fn render_table(rows: &[StatsRow]) -> String {
    let mut out = format!(
        "MoQT transport statistics ({} connections){CLEAR_TO_LINE_END}\n{HEADER}{CLEAR_TO_LINE_END}\n",
        rows.len()
    );
    for row in rows {
        out.push_str(&render_row(row));
        out.push_str(CLEAR_TO_LINE_END);
        out.push('\n');
        for line in render_streams(&row.streams) {
            out.push_str(&line);
            out.push_str(CLEAR_TO_LINE_END);
            out.push('\n');
        }
    }
    out
}

fn render_streams(streams: &[StreamRecord]) -> Vec<String> {
    let open = streams.iter().filter(|s| s.is_open()).count();
    let mut lines = vec![format!(
        "    streams: {open} open, {} finished within 5s",
        streams.len() - open
    )];
    let now = executor::now();
    let mut ordered: Vec<&StreamRecord> = streams.iter().collect();
    ordered.sort_by(|a, b| {
        a.track_name
            .cmp(&b.track_name)
            .then(a.group_id.cmp(&b.group_id))
    });
    for stream in ordered {
        let state = match stream.finished_at {
            None => format!(
                "open {:>5.1}s",
                now.saturating_sub(stream.opened_at).as_secs_f64()
            ),
            Some(finished_at) => format!(
                "done {:>5.1}s",
                finished_at.saturating_sub(stream.opened_at).as_secs_f64()
            ),
        };
        let widest_of_track = streams
            .iter()
            .filter(|s| s.track_name == stream.track_name)
            .map(|s| s.bytes)
            .max()
            .unwrap_or(0)
            .max(1);
        let filled = (stream.bytes * BAR_WIDTH as u64 / widest_of_track) as usize;
        lines.push(format!(
            "    {:<12} g{:<16} {state}  {:>4} obj  {:>8.1} KB  {}{}",
            truncate(&stream.track_name, 12),
            stream.group_id,
            stream.object_sent_at.len(),
            stream.bytes as f64 / 1024.0,
            "█".repeat(filled),
            "·".repeat(BAR_WIDTH - filled),
        ));
    }
    lines
}

fn render_row(row: &StatsRow) -> String {
    let stats = row.stats;
    let previous = row.previous.unwrap_or(stats);
    format!(
        "{:<LABEL_WIDTH$}  {:>5.1}ms  {:>5}K  {:>8}  {:>4}  {:>7}  {:>14}  {:>12}  {:>15}",
        truncate(&row.label, LABEL_WIDTH),
        stats.rtt.as_secs_f64() * 1000.0,
        stats.cwnd / 1024,
        counter(stats.sent_packets, previous.sent_packets),
        counter(stats.lost_packets, previous.lost_packets),
        counter(stats.congestion_events, previous.congestion_events),
        counter(
            stats.sent_stream_data_blocked,
            previous.sent_stream_data_blocked
        ),
        counter(stats.sent_data_blocked, previous.sent_data_blocked),
        counter(
            stats.received_max_stream_data,
            previous.received_max_stream_data
        ),
    )
}

fn counter(current: u64, previous: u64) -> String {
    match current.saturating_sub(previous) {
        0 => current.to_string(),
        delta => format!("{current}(+{delta})"),
    }
}

fn truncate(label: &str, width: usize) -> String {
    if label.chars().count() <= width {
        return label.to_string();
    }
    label
        .chars()
        .take(width - 1)
        .chain(std::iter::once('…'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{relay_target::SessionToken, test_support::TestRelay};

    fn stats(lost_packets: u64, sent_stream_data_blocked: u64) -> TransportStats {
        TransportStats {
            rtt: Duration::from_micros(12_345),
            cwnd: 2 * 1024 * 1024,
            sent_packets: 100,
            lost_packets,
            congestion_events: 0,
            sent_stream_data_blocked,
            sent_data_blocked: 0,
            received_max_stream_data: 7,
            ..TransportStats::default()
        }
    }

    #[test]
    fn row_shows_the_increase_since_the_previous_tick_next_to_each_counter() {
        // Arrange
        let row = StatsRow {
            label: "srt 10.0.0.1:5000 live/test".to_string(),
            stats: stats(5, 3),
            previous: Some(stats(2, 3)),
            streams: Vec::new(),
        };

        // Act
        let line = render_row(&row);

        // Assert
        assert!(line.contains("12.3ms"), "{line}");
        assert!(line.contains(" 2048K"), "{line}");
        assert!(line.contains("5(+3)"), "{line}");
        assert!(line.contains("  3  "), "{line}");
    }

    #[test]
    fn stream_lines_scale_each_bar_to_the_largest_stream_of_its_track() {
        // Arrange
        let opened_at = Duration::from_secs(1);
        let streams = vec![
            StreamRecord {
                track_name: "video".to_string(),
                group_id: 7,
                opened_at,
                bytes: 3000,
                object_sent_at: vec![opened_at; 30],
                finished_at: None,
            },
            StreamRecord {
                track_name: "audio".to_string(),
                group_id: 7,
                opened_at,
                bytes: 1000,
                object_sent_at: vec![opened_at; 40],
                finished_at: Some(opened_at),
            },
        ];

        // Act
        let lines = render_streams(&streams);

        // Assert
        assert_eq!(lines[0], "    streams: 1 open, 1 finished within 5s");
        assert!(lines[1].starts_with("    audio        g7"), "{}", lines[1]);
        assert!(lines[1].contains("done"), "{}", lines[1]);
        assert!(lines[1].ends_with(&"█".repeat(30)), "{}", lines[1]);
        assert!(lines[2].contains("open"), "{}", lines[2]);
        assert!(lines[2].ends_with(&"█".repeat(30)), "{}", lines[2]);
    }

    #[test]
    fn table_has_one_line_per_connection_after_the_two_header_lines() {
        // Arrange
        let rows = vec![
            StatsRow {
                label: "a".to_string(),
                stats: stats(0, 0),
                previous: None,
                streams: Vec::new(),
            },
            StatsRow {
                label: "b".to_string(),
                stats: stats(0, 0),
                previous: None,
                streams: Vec::new(),
            },
        ];

        // Act
        let table = render_table(&rows);

        // Assert: two header lines, then one connection line and one stream summary line each
        assert_eq!(table.lines().count(), 6);
    }

    #[test]
    fn checkpoints_of_ended_connections_are_forgotten() {
        // Arrange
        let listed = |id| {
            let row = StatsRow {
                label: "a".to_string(),
                stats: stats(0, 0),
                previous: None,
                streams: Vec::new(),
            };
            (id, row)
        };
        let mut checkpoints = HashMap::new();
        rows_since_checkpoints(vec![listed(1), listed(2)], &mut checkpoints, Instant::now());

        // Act
        rows_since_checkpoints(vec![listed(2)], &mut checkpoints, Instant::now());

        // Assert
        assert_eq!(checkpoints.keys().collect::<Vec<_>>(), [&2]);
    }

    #[tokio::test]
    async fn dropping_the_registration_removes_the_connection() {
        // Arrange
        let relay = TestRelay::spawn("stats-registration").target();
        let session = relay.connect(SessionToken::Default).await.unwrap();
        let broadcast = Broadcast::new(&session.session, vec!["live".to_string()]);
        let registry = ConnectionRegistry::default();
        let registration = registry.register("a".to_string(), &broadcast);

        // Act
        let while_registered = registry.snapshot().len();
        drop(registration);

        // Assert
        assert_eq!(while_registered, 1);
        assert!(registry.snapshot().is_empty());
    }
}
