use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use telemetry_report::{
    ClientSpan, SpanRecordLayer, carry_scope, continue_trace_from_traceparent, current_scope,
    current_traceparent, log_record, now_ms, random_u64, token_of,
};
use tokio::sync::{mpsc, watch};

use crate::errors::MoqError;
use tracing::{Event, Subscriber, level_filters::LevelFilter};
use tracing_subscriber::{
    Layer,
    layer::{Context, SubscriberExt},
};

const QUEUE_CAPACITY: usize = 4096;

/// The least severe events `set_log_sink` queues.
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    fn filter(self) -> LevelFilter {
        match self {
            Self::Error => LevelFilter::ERROR,
            Self::Warn => LevelFilter::WARN,
            Self::Info => LevelFilter::INFO,
            Self::Debug => LevelFilter::DEBUG,
            Self::Trace => LevelFilter::TRACE,
        }
    }
}

/// What a `LogRecord` holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum LogRecordKind {
    Log,
    Span,
}

/// One queued log or span record.
#[derive(Clone, uniffi::Record)]
pub struct LogRecord {
    pub kind: LogRecordKind,
    /// The record as JSON, as the observability server receives it.
    pub json: String,
    /// The token of the session the record belongs to, when any.
    pub token: Option<String>,
}

impl fmt::Debug for LogRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LogRecord")
            .field("kind", &self.kind)
            .field("json", &self.json)
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

struct LogQueue {
    sender: mpsc::Sender<LogRecord>,
    dropped: AtomicU64,
    stopped: watch::Sender<bool>,
}

impl LogQueue {
    /// Never blocks, also with the queue full and nothing draining it.
    fn push(&self, record: LogRecord) {
        // A closed stream takes nothing more, or a logging app would never
        // reach its end.
        if *self.stopped.borrow() {
            return;
        }
        if self.sender.try_send(record).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Records from `set_log_sink`, read with `next`; dropping it stops reading.
#[derive(uniffi::Object)]
pub struct LogStream {
    queue: Arc<LogQueue>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<LogRecord>>,
    stopped: watch::Receiver<bool>,
}

#[uniffi::export]
impl LogStream {
    /// The next record, or `None` after `close`. A full queue produces a
    /// `log records dropped` warning before the records that follow.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn next(&self) -> Option<LogRecord> {
        let mut receiver = self.receiver.lock().await;
        let mut stopped = self.stopped.clone();
        loop {
            let dropped = self.queue.dropped.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                return Some(dropped_warning(dropped));
            }
            match receiver.try_recv() {
                Ok(record) => return Some(record),
                Err(mpsc::error::TryRecvError::Disconnected) => return None,
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            if *stopped.borrow() {
                return None;
            }
            tokio::select! {
                record = receiver.recv() => return record,
                _ = stopped.changed() => {}
            }
        }
    }

    /// Stops the stream; queued records are still delivered, then `next`
    /// returns `None`.
    pub fn close(&self) {
        self.queue.stopped.send_replace(true);
    }
}

fn dropped_warning(count: u64) -> LogRecord {
    LogRecord {
        kind: LogRecordKind::Log,
        json: serde_json::json!({
            "timeMs": now_ms(),
            "level": "warn",
            "target": "moq_wasm_mobile::log_sink",
            "message": "log records dropped",
            "fields": { "count": count },
        })
        .to_string(),
        token: None,
    }
}

/// Installs the process-wide `tracing` subscriber that queues every event at
/// `level` or above as a log record and, with `spans`, every closed INFO or
/// higher span as a span record. It can be installed once; a second call
/// fails with `MoqError::Logging`.
#[uniffi::export]
pub fn set_log_sink(level: LogLevel, spans: bool) -> Result<Arc<LogStream>, MoqError> {
    let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
    let (stopped_sender, stopped_receiver) = watch::channel(false);
    let queue = Arc::new(LogQueue {
        sender,
        dropped: AtomicU64::new(0),
        stopped: stopped_sender,
    });
    let span_queue = queue.clone();
    let span_layer = spans.then(|| {
        SpanRecordLayer {
            now_ms,
            random_byte: || random_u64() as u8,
            emit: move |record: ClientSpan, scope: Option<u64>| {
                span_queue.push(LogRecord {
                    kind: LogRecordKind::Span,
                    json: record.to_json(),
                    token: token_of(scope),
                });
            },
        }
        .with_filter(LevelFilter::INFO)
    });
    let subscriber = tracing_subscriber::registry()
        .with(LogLayer(queue.clone()).with_filter(level.filter()))
        .with(span_layer);
    tracing::subscriber::set_global_default(subscriber).map_err(|_| MoqError::Logging {
        reason: "the log sink is already set".to_string(),
    })?;
    moqt::executor::set_spawn_wrapper(carry_scope);
    if spans {
        moqt::set_trace_context_provider(current_traceparent);
        moqt::set_trace_context_joiner(continue_trace_from_traceparent);
    }
    Ok(Arc::new(LogStream {
        queue,
        receiver: tokio::sync::Mutex::new(receiver),
        stopped: stopped_receiver,
    }))
}

struct LogLayer(Arc<LogQueue>);

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        self.0.push(LogRecord {
            kind: LogRecordKind::Log,
            json: log_record(event, now_ms()).to_json(),
            token: token_of(current_scope()),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_debug_form_of_a_log_record_hides_the_token() {
        // Arrange
        let record = LogRecord {
            kind: LogRecordKind::Log,
            json: "{}".to_string(),
            token: Some("secret.jwt.value".to_string()),
        };

        // Act
        let debug = format!("{record:?}");

        // Assert
        assert!(!debug.contains("secret"), "{debug}");
        assert!(debug.contains("<hidden>"), "{debug}");
    }

    #[tokio::test]
    async fn a_closed_stream_ends_after_the_records_queued_before() {
        // Arrange: a record queued before `close`, and one logged after it
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let (stopped_sender, stopped) = watch::channel(false);
        let queue = Arc::new(LogQueue {
            sender,
            dropped: AtomicU64::new(0),
            stopped: stopped_sender,
        });
        let stream = LogStream {
            queue: queue.clone(),
            receiver: tokio::sync::Mutex::new(receiver),
            stopped,
        };
        let record = |json: &str| LogRecord {
            kind: LogRecordKind::Log,
            json: json.to_string(),
            token: None,
        };
        queue.push(record("before"));

        // Act
        stream.close();
        queue.push(record("after"));

        // Assert
        assert_eq!(
            stream.next().await.map(|record| record.json).as_deref(),
            Some("before")
        );
        assert!(stream.next().await.is_none());
    }
}
