use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use serde_json::json;
use telemetry_report::{
    ClientSpan, SpanRecordLayer, carry_scope, continue_trace_from_traceparent, current_scope,
    current_traceparent, log_record, now_ms, random_u64, token_of,
};
use tracing::{Event, Subscriber, level_filters::LevelFilter};
use tracing_subscriber::{
    Layer,
    layer::{Context, SubscriberExt},
};

const MAX_BATCH: usize = 256;
const QUEUE_CAPACITY: usize = 16 * MAX_BATCH;

struct LogSinkRecord {
    kind: &'static str,
    json: String,
    token: Option<String>,
}

enum LogSinkMessage {
    Record(LogSinkRecord),
    Stop,
}

static QUEUE: OnceLock<Arc<LogQueue>> = OnceLock::new();

/// The bounded queue from the `tracing` layers to the thread that drains it.
struct LogQueue {
    sender: mpsc::SyncSender<LogSinkMessage>,
    receiver: Mutex<mpsc::Receiver<LogSinkMessage>>,
    /// Set by `stop`: the drain reads without waiting until the queue is
    /// empty. The `Stop` message wakes a drain that is already waiting.
    stopping: AtomicBool,
    stopped: AtomicBool,
    dropped: AtomicU64,
}

impl LogQueue {
    fn new() -> Self {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        Self {
            sender,
            receiver: Mutex::new(receiver),
            stopping: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
        }
    }

    fn push(&self, kind: &'static str, json: String, token: Option<String>) {
        if self
            .sender
            .try_send(LogSinkMessage::Record(LogSinkRecord { kind, json, token }))
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Never blocks, also with the queue full and nothing draining it.
    fn stop(&self) {
        // Set before the send: a full queue refuses the Stop, and a drain that
        // empties it must then find the flag instead of waiting for a record.
        self.stopping.store(true, Ordering::SeqCst);
        let _ = self.sender.try_send(LogSinkMessage::Stop);
    }

    /// Blocks until a record or `stop` arrives; empty after the stop.
    fn next_batch(&self) -> Vec<LogSinkRecord> {
        if self.stopped.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let receiver = self.receiver.lock().unwrap();
        let received = if self.stopping.load(Ordering::SeqCst) {
            receiver.try_recv().ok()
        } else {
            receiver.recv().ok()
        };
        let first = match received {
            Some(LogSinkMessage::Record(record)) => record,
            Some(LogSinkMessage::Stop) | None => {
                self.stopped.store(true, Ordering::Relaxed);
                return Vec::new();
            }
        };
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        let dropped = (dropped > 0).then(|| LogSinkRecord {
            kind: "log",
            json: json!({
                "timeMs": now_ms(),
                "level": "warn",
                "target": "moq_wasm::log_sink",
                "message": "log records dropped",
                "fields": { "count": dropped },
            })
            .to_string(),
            token: None,
        });
        let mut batch: Vec<LogSinkRecord> =
            dropped.into_iter().chain(std::iter::once(first)).collect();
        for message in receiver.try_iter().take(MAX_BATCH - batch.len()) {
            match message {
                LogSinkMessage::Record(record) => batch.push(record),
                LogSinkMessage::Stop => {
                    self.stopped.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        batch
    }
}

/// Installs the process-wide `tracing` subscriber that queues every event at
/// `level` (`error`, `warn`, `info`, `debug` or `trace`) or above as a log
/// record, and, with `spans`, every closed INFO or higher span as a span
/// record, which then carries the trace of the requests that send
/// TRACE_CONTEXT. `wait_log_records` takes them. Fails when the level is
/// unknown or a subscriber is already set: it can be installed once.
#[pyfunction]
pub fn set_log_sink(level: &str, spans: bool) -> PyResult<()> {
    let level: LevelFilter = level
        .parse()
        .map_err(|_| PyValueError::new_err(format!("unknown log level: {level}")))?;
    let queue = Arc::new(LogQueue::new());
    let span_queue = queue.clone();
    let span_layer = spans.then(|| {
        SpanRecordLayer {
            now_ms,
            random_byte: || random_u64() as u8,
            emit: move |record: ClientSpan, scope: Option<u64>| {
                span_queue.push("span", record.to_json(), token_of(scope));
            },
        }
        .with_filter(LevelFilter::INFO)
    });
    let subscriber = tracing_subscriber::registry()
        .with(LogLayer(queue.clone()).with_filter(level))
        .with(span_layer);
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|_| PyRuntimeError::new_err("the log sink is already set"))?;
    let _ = QUEUE.set(queue);
    moqt::executor::set_spawn_wrapper(carry_scope);
    if spans {
        moqt::set_trace_context_provider(current_traceparent);
        moqt::set_trace_context_joiner(continue_trace_from_traceparent);
    }
    Ok(())
}

/// The records queued since the last call, as `(kind, json, token)` with
/// `kind` `log` or `span` and the token of the session the record belongs to,
/// led by a `log records dropped` warning when the queue was
/// full meanwhile; blocks without holding the GIL until a record or
/// `stop_log_sink` arrives, and returns an empty list after the stop. Fails
/// before `set_log_sink`.
#[pyfunction]
pub fn wait_log_records(py: Python<'_>) -> PyResult<Vec<(&'static str, String, Option<String>)>> {
    let queue = installed_queue()?;
    Ok(py.detach(|| {
        queue
            .next_batch()
            .into_iter()
            .map(|record| (record.kind, record.json, record.token))
            .collect()
    }))
}

/// Wakes `wait_log_records` so the thread that drains records exits after
/// delivering the queued ones. Never blocks: with the queue full, the drain
/// stops waiting for records and returns `[]` once the queue is empty. Fails
/// before `set_log_sink`.
#[pyfunction]
pub fn stop_log_sink() -> PyResult<()> {
    installed_queue()?.stop();
    Ok(())
}

fn installed_queue() -> PyResult<&'static Arc<LogQueue>> {
    QUEUE
        .get()
        .ok_or_else(|| PyRuntimeError::new_err("call set_log_sink first"))
}

struct LogLayer(Arc<LogQueue>);

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let token = token_of(current_scope());
        self.0
            .push("log", log_record(event, now_ms()).to_json(), token);
    }
}

#[cfg(test)]
mod tests {
    use super::{LogQueue, QUEUE_CAPACITY};

    #[test]
    fn stopping_a_full_queue_returns_at_once_and_ends_the_drain_after_its_records() {
        // Arrange: one record more than the queue holds, with nothing draining it
        let queue = LogQueue::new();
        for _ in 0..=QUEUE_CAPACITY {
            queue.push("log", "{}".to_string(), None);
        }

        // Act
        queue.stop();
        let batches: Vec<_> = std::iter::from_fn(|| {
            let batch = queue.next_batch();
            (!batch.is_empty()).then_some(batch)
        })
        .collect();

        // Assert: every queued record is delivered, led by the warning for the dropped one
        assert!(batches[0][0].json.contains("log records dropped"));
        let delivered: usize = batches.iter().map(Vec::len).sum();
        assert_eq!(delivered, QUEUE_CAPACITY + 1);
        assert!(queue.next_batch().is_empty());
    }
}
