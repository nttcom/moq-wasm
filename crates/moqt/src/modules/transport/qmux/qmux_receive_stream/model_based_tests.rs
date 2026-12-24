use std::{
    sync::Arc,
    task::{Context, Poll, Waker},
};

use bytes::Bytes;
use serde_json::Value;
use tokio::{io::ReadBuf, sync::mpsc};

use super::*;
use crate::modules::{
    test_support::quint_replay::{Trace, action, boolean, int, nondet, traces, uint, var},
    transport::{
        qmux::{
            frame::Frame,
            session_state::{Command, SessionState},
            stream_id::{Role, StreamKind},
            tasks::qmux_receive_task::test_support::ReceiverHarness,
            transport_parameters::TransportParameters,
        },
        read_error::ReadError,
        transport_connection::{BoxedReceiveStream, TransportClose},
    },
};

const STREAM_WINDOW: u64 = 2;
const CONN_WINDOW: u64 = 1;
const STREAM_ID: u64 = 3;

struct ModelState {
    action: String,
    offset: Option<u64>,
    length: Option<u64>,
    fin: Option<bool>,
    reset_final_size: Option<u64>,
    error_code: Option<u64>,
    k: Option<u64>,
    session_closed: bool,
    failed: bool,
    in_map: bool,
    received: i64,
    consumed: i64,
    advertised: i64,
    final_size: i64,
    reset_code: i64,
    chunks: i64,
    dropped: bool,
    connection_lost: bool,
    stop_sent: bool,
    stop_code: i64,
    last_read: String,
    last_read_code: i64,
    last_read_bytes: i64,
    peer_released: i64,
    conn_received: i64,
    conn_consumed: i64,
    conn_advertised: i64,
    prev_conn_advertised: i64,
}

impl ModelState {
    fn parse(state: &Value) -> Self {
        let s = var(state, "s");
        Self {
            action: action(state).to_owned(),
            offset: nondet(state, "offset").map(uint),
            length: nondet(state, "len").map(uint),
            fin: nondet(state, "fin").map(boolean),
            reset_final_size: nondet(state, "finalSize").map(uint),
            error_code: nondet(state, "errorCode").map(uint),
            k: nondet(state, "k").map(uint),
            session_closed: boolean(&s["sessionClosed"]),
            failed: boolean(&s["failed"]),
            in_map: boolean(&s["inMap"]),
            received: int(&s["received"]),
            consumed: int(&s["consumed"]),
            advertised: int(&s["advertised"]),
            final_size: int(&s["finalSize"]),
            reset_code: int(&s["resetCode"]),
            chunks: int(&s["chunks"]),
            dropped: boolean(&s["dropped"]),
            connection_lost: boolean(&s["connectionLost"]),
            stop_sent: boolean(&s["stopSent"]),
            stop_code: int(&s["stopCode"]),
            last_read: s["lastRead"].as_str().unwrap().to_owned(),
            last_read_code: int(&s["lastReadCode"]),
            last_read_bytes: int(&s["lastReadBytes"]),
            peer_released: int(&s["peerReleased"]),
            conn_received: int(&s["connReceived"]),
            conn_consumed: int(&s["connConsumed"]),
            conn_advertised: int(&s["connAdvertised"]),
            prev_conn_advertised: int(&s["prevConnAdvertised"]),
        }
    }
}

struct Driver {
    session: Arc<SessionState>,
    receiver: ReceiverHarness,
    shared: Arc<ReceiveShared>,
    stream: Option<BoxedReceiveStream>,
    commands: mpsc::UnboundedReceiver<Command>,
    emitted_stop_code: Option<u64>,
    last_read: String,
    last_read_code: i64,
    last_read_bytes: i64,
}

impl Driver {
    fn new() -> Self {
        let local = TransportParameters {
            initial_max_data: CONN_WINDOW,
            initial_max_stream_data_uni: STREAM_WINDOW,
            initial_max_streams_uni: 2,
            ..TransportParameters::default()
        };
        let (commands_sender, commands) = mpsc::unbounded_channel();
        let session = Arc::new(SessionState::new(Role::Client, local, commands_sender));
        let mut receiver = ReceiverHarness::new(session.clone());
        receiver.deliver_frame(Frame::TransportParameters(TransportParameters::default()));
        assert!(!session.is_closed(), "setup parameters are accepted");
        receiver.deliver_frame(Frame::Stream {
            stream_id: STREAM_ID,
            offset: 0,
            data: Bytes::new(),
            fin: false,
        });
        assert!(!session.is_closed(), "setup stream opens");
        let stream = receiver
            .take_unidirectional()
            .expect("the opened stream is delivered");
        let shared = session
            .receive_streams
            .lock()
            .expect("receive streams lock")
            .get(&STREAM_ID)
            .expect("the opened stream is registered")
            .clone();
        let mut driver = Self {
            session,
            receiver,
            shared,
            stream: Some(stream),
            commands,
            emitted_stop_code: None,
            last_read: "none".to_owned(),
            last_read_code: -1,
            last_read_bytes: 0,
        };
        driver.drain_commands();
        driver
    }

    fn drain_commands(&mut self) {
        while let Ok(command) = self.commands.try_recv() {
            if let Command::Frame(Frame::StopSending {
                stream_id,
                error_code,
            }) = command
            {
                assert_eq!(stream_id, STREAM_ID, "STOP_SENDING stream");
                assert!(self.emitted_stop_code.is_none(), "STOP_SENDING sent twice");
                self.emitted_stop_code = Some(error_code);
            }
        }
    }

    fn step(&mut self, after: &ModelState) {
        match after.action.as_str() {
            "push" => {
                let offset = after.offset.expect("push picks an offset");
                let length = after.length.expect("push picks a length");
                let fin = after.fin.expect("push picks fin");
                let data = Bytes::from(vec![0; usize::try_from(length).unwrap()]);
                self.receiver.deliver_frame(Frame::Stream {
                    stream_id: STREAM_ID,
                    offset,
                    data,
                    fin,
                });
            }
            "reset" => {
                let final_size = after.reset_final_size.expect("reset picks a final size");
                let error_code = after.error_code.expect("reset picks an error code");
                self.receiver.deliver_frame(Frame::ResetStream {
                    stream_id: STREAM_ID,
                    error_code,
                    final_size,
                });
            }
            "read" => {
                let k = usize::try_from(after.k.expect("read picks k")).unwrap();
                let stream = self
                    .stream
                    .as_mut()
                    .expect("read while the handle is alive");
                let waker = Waker::noop().clone();
                let mut cx = Context::from_waker(&waker);
                let mut remaining = k;
                let mut bytes_read = 0;
                let mut reset_code = None;
                let mut no_data = "pending";
                while remaining > 0 {
                    let mut buffer = vec![0; remaining];
                    let mut read_buf = ReadBuf::new(&mut buffer);
                    match stream.poll_read(&mut cx, &mut read_buf) {
                        Poll::Ready(Ok(())) => {
                            let read = read_buf.filled().len();
                            if read == 0 {
                                no_data = "eof";
                                break;
                            }
                            bytes_read += read;
                            remaining -= read;
                        }
                        Poll::Ready(Err(ReadError::Reset(code))) => {
                            reset_code = Some(code);
                            break;
                        }
                        Poll::Ready(Err(ReadError::ConnectionLost)) => {
                            no_data = "lost";
                            break;
                        }
                        Poll::Ready(Err(other)) => panic!("unexpected read error {other}"),
                        Poll::Pending => {
                            no_data = "pending";
                            break;
                        }
                    }
                }
                if let Some(code) = reset_code {
                    self.last_read = "reset".to_owned();
                    self.last_read_code = i64::try_from(code).unwrap();
                    self.last_read_bytes = 0;
                } else if bytes_read > 0 {
                    self.last_read = "data".to_owned();
                    self.last_read_code = -1;
                    self.last_read_bytes = i64::try_from(bytes_read).unwrap();
                } else {
                    self.last_read = no_data.to_owned();
                    self.last_read_code = -1;
                    self.last_read_bytes = 0;
                }
            }
            "stop" => {
                let error_code = after.error_code.expect("stop picks an error code");
                self.stream
                    .as_mut()
                    .expect("stop while the handle is alive")
                    .stop(error_code);
            }
            "dropHandle" => {
                drop(self.stream.take().expect("dropHandle drops the handle"));
            }
            "connectionLost" => {
                self.session.set_closed(TransportClose {
                    code: None,
                    reason: "transport lost".to_string(),
                });
            }
            "stutter" => {}
            other => panic!("unknown action {other}"),
        }
        self.drain_commands();
    }

    fn check(&self, model: &ModelState) {
        let state = self.shared.state.lock().expect("receive stream lock");
        let chunks: i64 = state
            .chunks
            .iter()
            .map(|chunk| i64::try_from(chunk.len()).unwrap())
            .sum();
        let received = i64::try_from(state.received).unwrap();
        let consumed = i64::try_from(state.consumed).unwrap();
        let advertised = i64::try_from(state.advertised).unwrap();
        let final_size = state
            .final_size
            .map_or(-1, |size| i64::try_from(size).unwrap());
        let reset_code = state
            .reset_code
            .map_or(-1, |code| i64::try_from(code).unwrap());
        let connection_lost = state.connection_lost;
        let abandoned = state.abandoned;
        drop(state);

        let in_map = self
            .session
            .receive_streams
            .lock()
            .expect("receive streams lock")
            .contains_key(&STREAM_ID);
        let closed = {
            let closed = self.session.closed();
            closed.borrow().clone()
        };
        let failed = closed
            .as_ref()
            .is_some_and(|close| close.reason.starts_with("protocol violation by the peer"));
        let session_closed = self.session.is_closed();
        let emitted_stop = self
            .emitted_stop_code
            .map(|code| i64::try_from(code).unwrap());

        assert_eq!(model.in_map, in_map, "the receive-stream map entry");
        assert_eq!(model.received, received, "received");
        assert_eq!(model.consumed, consumed, "consumed");
        assert_eq!(model.advertised, advertised, "advertised");
        assert_eq!(model.final_size, final_size, "finalSize");
        assert_eq!(model.reset_code, reset_code, "resetCode");
        assert_eq!(model.chunks, chunks, "buffered chunks");
        assert_eq!(model.connection_lost, connection_lost, "connectionLost");
        assert_eq!(model.dropped, abandoned, "abandoned");
        assert_eq!(model.dropped, self.stream.is_none(), "dropped handle");
        assert_eq!(model.stop_sent, emitted_stop.is_some(), "STOP_SENDING sent");
        assert_eq!(
            model.stop_code,
            emitted_stop.unwrap_or(-1),
            "STOP_SENDING code"
        );
        assert_eq!(
            model.peer_released,
            i64::try_from(
                self.session
                    .released_peer_streams(StreamKind::Unidirectional)
            )
            .unwrap(),
            "released peer streams"
        );
        assert_eq!(
            model.conn_received,
            i64::try_from(self.receiver.connection_received()).unwrap(),
            "connection received"
        );
        assert_eq!(
            model.conn_consumed,
            i64::try_from(self.session.consumed_total()).unwrap(),
            "connection consumed"
        );
        assert_eq!(
            model.conn_advertised,
            i64::try_from(self.session.connection_window_end()).unwrap(),
            "connection advertised"
        );
        assert_eq!(model.failed, failed, "failed");
        assert_eq!(model.session_closed, session_closed, "sessionClosed");
        assert_eq!(model.last_read, self.last_read, "lastRead");
        assert_eq!(model.last_read_code, self.last_read_code, "lastReadCode");
        assert_eq!(model.last_read_bytes, self.last_read_bytes, "lastReadBytes");
        let _ = model.prev_conn_advertised;
    }
}

fn replay(trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(ModelState::parse).collect();
    let mut driver = Driver::new();
    driver.check(&states[0]);
    for (index, pair) in states.windows(2).enumerate() {
        eprintln!(
            "{} step {}: {}",
            trace.path.display(),
            index + 1,
            pair[1].action
        );
        driver.step(&pair[1]);
        driver.check(&pair[1]);
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace);
    }
}
