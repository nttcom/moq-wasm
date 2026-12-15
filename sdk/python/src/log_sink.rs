use std::sync::{
    Mutex, OnceLock,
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

static RECORDS: OnceLock<Mutex<mpsc::Receiver<LogSinkMessage>>> = OnceLock::new();
static RECORD_SENDER: OnceLock<Mutex<mpsc::SyncSender<LogSinkMessage>>> = OnceLock::new();
static STOPPED: AtomicBool = AtomicBool::new(false);
/// Set when `stop_log_sink` found the queue full: the drain reads without
/// waiting until the queue is empty.
static STOP_PENDING: AtomicBool = AtomicBool::new(false);
static DROPPED: AtomicU64 = AtomicU64::new(0);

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
    let (record_sender, record_receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
    let stop_sender = record_sender.clone();
    let span_sender = record_sender.clone();
    let span_layer = spans.then(|| {
        SpanRecordLayer {
            now_ms,
            random_byte: || random_u64() as u8,
            emit: move |record: ClientSpan, scope: Option<u64>| {
                queue(&span_sender, "span", record.to_json(), token_of(scope));
            },
        }
        .with_filter(LevelFilter::INFO)
    });
    let subscriber = tracing_subscriber::registry()
        .with(LogLayer(record_sender).with_filter(level))
        .with(span_layer);
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|_| PyRuntimeError::new_err("the log sink is already set"))?;
    let _ = RECORDS.set(Mutex::new(record_receiver));
    let _ = RECORD_SENDER.set(Mutex::new(stop_sender));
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
    let records = RECORDS
        .get()
        .ok_or_else(|| PyRuntimeError::new_err("call set_log_sink first"))?;
    Ok(py.detach(|| {
        if STOPPED.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let records = records.lock().unwrap();
        let received = if STOP_PENDING.load(Ordering::Relaxed) {
            records.try_recv().ok()
        } else {
            records.recv().ok()
        };
        let first = match received {
            Some(LogSinkMessage::Record(record)) => record,
            Some(LogSinkMessage::Stop) | None => {
                STOPPED.store(true, Ordering::Relaxed);
                return Vec::new();
            }
        };
        let dropped = DROPPED.swap(0, Ordering::Relaxed);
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
        for message in records.try_iter().take(MAX_BATCH - batch.len()) {
            match message {
                LogSinkMessage::Record(record) => batch.push(record),
                LogSinkMessage::Stop => {
                    STOPPED.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        batch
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
    let sender = RECORD_SENDER
        .get()
        .ok_or_else(|| PyRuntimeError::new_err("call set_log_sink first"))?;
    match sender.lock().unwrap().try_send(LogSinkMessage::Stop) {
        Ok(()) => Ok(()),
        Err(mpsc::TrySendError::Full(_)) => {
            STOP_PENDING.store(true, Ordering::Relaxed);
            Ok(())
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            Err(PyRuntimeError::new_err("the log sink is stopped"))
        }
    }
}

fn queue(
    sender: &mpsc::SyncSender<LogSinkMessage>,
    kind: &'static str,
    json: String,
    token: Option<String>,
) {
    if sender
        .try_send(LogSinkMessage::Record(LogSinkRecord { kind, json, token }))
        .is_err()
    {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

struct LogLayer(mpsc::SyncSender<LogSinkMessage>);

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let token = token_of(current_scope());
        queue(&self.0, "log", log_record(event, now_ms()).to_json(), token);
    }
}
