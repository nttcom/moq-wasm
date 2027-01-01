use std::{
    sync::Arc,
    task::{Context, Poll, Waker},
};

use bytes::Bytes;
use quint_replay::{Step, replay_all};
use serde::Deserialize;
use tokio::{io::ReadBuf, sync::mpsc};

use super::*;
use crate::modules::transport::{
    qmux::{
        frame::Frame,
        session_state::{Command, SessionState},
        stream_id::{Role, StreamKind},
        tasks::qmux_receive_task::test_support::ReceiverHarness,
        transport_parameters::TransportParameters,
    },
    read_error::ReadError,
    transport_connection::{BoxedReceiveStream, TransportClose},
};

const STREAM_WINDOW: u64 = 2;
const CONN_WINDOW: u64 = 1;
const STREAM_ID: u64 = 3;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelState {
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
}

impl quint_replay::Driver for Driver {
    type State = ModelState;

    async fn new(_index: usize, _steps: &[Step<ModelState>]) -> Self {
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

    async fn step(&mut self, _: &ModelState, step: &Step<ModelState>) {
        match step.action.as_str() {
            "push" => {
                let data = Bytes::from(vec![0; step.pick("len")]);
                self.receiver.deliver_frame(Frame::Stream {
                    stream_id: STREAM_ID,
                    offset: step.pick("offset"),
                    data,
                    fin: step.pick("fin"),
                });
            }
            "reset" => {
                self.receiver.deliver_frame(Frame::ResetStream {
                    stream_id: STREAM_ID,
                    error_code: step.pick("errorCode"),
                    final_size: step.pick("finalSize"),
                });
            }
            "read" => {
                let stream = self
                    .stream
                    .as_mut()
                    .expect("read while the handle is alive");
                let waker = Waker::noop().clone();
                let mut cx = Context::from_waker(&waker);
                let mut remaining: usize = step.pick("k");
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
                self.stream
                    .as_mut()
                    .expect("stop while the handle is alive")
                    .stop(step.pick("errorCode"));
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

    async fn check(&mut self, model: &ModelState) {
        let state = self.shared.state.lock().expect("receive stream lock");
        let unread = i64::try_from(state.unread.len()).unwrap();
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
        assert_eq!(model.chunks, unread, "buffered bytes");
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
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
