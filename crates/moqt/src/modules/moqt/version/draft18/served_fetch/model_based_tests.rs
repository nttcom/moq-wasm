use std::{
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use serde_json::Value;
use tokio::task::JoinHandle;

use super::{FetchProgress, fetch_steps::FetchStep};
use crate::{
    RequestErrorCode, Session, SessionEvent, TrackName, TrackNamespace,
    fetch::FetchHandler,
    modules::{
        moqt::{
            control_plane::{
                control_messages::messages::{
                    fetch::{Fetch, FetchParams},
                    parameters::location::Location,
                },
                error_codes::DataStreamResetCode,
            },
            data_plane::{
                object::{
                    canonical_object::{ForwardingPreference, Object},
                    object_status::ObjectStatus,
                },
                stream::fetch_data_sender::FetchDataSender,
            },
            domains::connection::Connection,
            version::{
                self, Version,
                draft18::{ControlChannel, messages},
            },
        },
        test_support::{
            accept_in_memory, in_memory_transports,
            model_traces::{Trace, action, boolean, tag, traces, var},
            next_event, within,
        },
        transport::{
            application_protocol::NegotiatedProtocol,
            connect_target::ConnectTarget,
            transport_addresses::TransportAddresses,
            transport_connection::{
                BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery,
                TransportClose, TransportConnection,
            },
            transport_send_stream::{TransportSendError, TransportSendStream},
            transport_stats::TransportStats,
        },
    },
    object::GroupOrder,
};

const SETTLED: Duration = Duration::from_millis(1);
const STOP_CODE: u64 = 0x1;

/// The model's `State`, each sum type by its tag.
#[derive(Debug, PartialEq)]
struct State<'a> {
    entry: &'a str,
    attached: bool,
    half: &'a str,
    resp: &'a str,
    sender: &'a str,
    report: &'a str,
    answer: &'a str,
    peer_stopped: bool,
    peer_stopped_data: bool,
    noticed: bool,
}

fn model_state(state: &Value) -> State<'_> {
    let s = var(state, "s");
    State {
        entry: tag(&s["entry"]),
        attached: boolean(&s["attached"]),
        half: tag(&s["half"]),
        resp: tag(&s["resp"]),
        sender: tag(&s["sender"]),
        report: tag(&s["report"]),
        answer: tag(&s["answer"]),
        peer_stopped: boolean(&s["peerStopped"]),
        peer_stopped_data: boolean(&s["peerStoppedData"]),
        noticed: boolean(&s["noticed"]),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Fin,
    Reset,
}

/// How the server's code ended one of its send streams: the first `close`
/// or `reset` the transport accepted. The wire shows less: the transport
/// itself resets a stream the peer stopped (RFC 9000 §3.5).
type StreamEnd = Arc<Mutex<Option<End>>>;

#[derive(Debug, Default)]
struct ServerStreams {
    accepted_bi: Mutex<Vec<StreamEnd>>,
    opened_uni: Mutex<Vec<StreamEnd>>,
}

impl ServerStreams {
    fn record(streams: &Mutex<Vec<StreamEnd>>, inner: BoxedSendStream) -> BoxedSendStream {
        let end = StreamEnd::default();
        streams.lock().unwrap().push(end.clone());
        Box::new(RecordedSendStream { inner, end })
    }

    /// `None` before the stream is opened, `Some(None)` while it is open.
    fn end(streams: &Mutex<Vec<StreamEnd>>, index: usize) -> Option<Option<End>> {
        let streams = streams.lock().unwrap();
        streams.get(index).map(|end| *end.lock().unwrap())
    }
}

#[derive(Debug)]
struct RecordedSendStream {
    inner: BoxedSendStream,
    end: StreamEnd,
}

impl RecordedSendStream {
    fn ended(
        &self,
        result: Result<(), TransportSendError>,
        end: End,
    ) -> Result<(), TransportSendError> {
        if result.is_ok() {
            let previous = self.end.lock().unwrap().replace(end);
            assert_eq!(previous, None, "the transport accepted a second end");
        }
        result
    }
}

#[async_trait]
impl TransportSendStream for RecordedSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        self.inner.send(buffer).await
    }

    fn close(&mut self) -> Result<(), TransportSendError> {
        let closed = self.inner.close();
        self.ended(closed, End::Fin)
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        let reset = self.inner.reset(error_code).await;
        self.ended(reset, End::Reset)
    }

    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        self.inner.set_priority(priority)
    }

    fn poll_stopped(&mut self, cx: &mut Context<'_>) -> Poll<Option<u64>> {
        self.inner.poll_stopped(cx)
    }

    fn is_stopped(&mut self) -> bool {
        self.inner.is_stopped()
    }
}

/// The server's transport, recording its FETCH request stream (the first it
/// accepts) and its response stream (the second it opens, after the control
/// stream).
#[derive(Debug)]
struct RecordingTransport {
    inner: BoxedConnection,
    streams: Arc<ServerStreams>,
}

#[async_trait]
impl TransportConnection for RecordingTransport {
    async fn closed(&self) -> TransportClose {
        self.inner.closed().await
    }

    fn close(&self, code: u32, reason: &str) {
        self.inner.close(code, reason);
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        self.inner.open_bi().await
    }

    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        self.inner.try_open_bi().await
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let (send, receive) = self.inner.accept_bi().await?;
        Ok((
            ServerStreams::record(&self.streams.accepted_bi, send),
            receive,
        ))
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        let send = self.inner.open_uni().await?;
        Ok(ServerStreams::record(&self.streams.opened_uni, send))
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        self.inner.accept_uni().await
    }

    fn send_datagram(&self, bytes: BytesMut) -> anyhow::Result<DatagramDelivery> {
        self.inner.send_datagram(bytes)
    }

    async fn receive_datagram(&self) -> anyhow::Result<BytesMut> {
        self.inner.receive_datagram().await
    }

    fn stats(&self) -> TransportStats {
        self.inner.stats()
    }

    fn addresses(&self) -> TransportAddresses {
        self.inner.addresses()
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        self.inner.negotiated_protocol()
    }
}

struct Driver {
    /// The requester is the bare transport, so that it stops exactly the
    /// streams the model's `peerStop` stops.
    transport: BoxedConnection,
    _control: (version::ControlChannel, version::ControlReceiver),
    _request_sender: BoxedSendStream,
    request_receiver: BoxedReceiveStream,
    response_receiver: Option<BoxedReceiveStream>,
    streams: Arc<ServerStreams>,
    server: Session,
    connection: Arc<Connection>,
    handler: FetchHandler,
    answering: Option<JoinHandle<anyhow::Result<()>>>,
    answer: &'static str,
    attached: bool,
    sender: Option<Arc<FetchDataSender>>,
    sender_dropped: bool,
    reported: bool,
    peer_stopped: bool,
    peer_stopped_data: bool,
}

impl Driver {
    async fn new() -> Self {
        let streams = Arc::new(ServerStreams::default());
        let (transport, server_transport) =
            in_memory_transports(Version::Draft18, |source| source).await;
        let server_transport: BoxedConnection = Box::new(RecordingTransport {
            inner: server_transport,
            streams: streams.clone(),
        });
        let target = ConnectTarget::parse("moqt://localhost").unwrap();
        let (connected, server) = within(async {
            tokio::join!(
                version::connect(&transport, &[Version::Draft18], None, &target),
                accept_in_memory(server_transport, Version::Draft18)
            )
        })
        .await;
        let control = connected.unwrap();
        let (mut request_sender, request_receiver) = transport.open_bi().await.unwrap();
        let fetch = messages::encode_fetch(&Fetch {
            request_id: control.0.take_request_id().await,
            subscriber_priority: 128,
            group_order: GroupOrder::Ascending,
            fetch_params: FetchParams::Standalone {
                track_namespace: TrackNamespace::from(["ns"]),
                track_name: TrackName::from("track"),
                start_location: Location {
                    group_id: 0,
                    object_id: 0,
                },
                end_location: Location {
                    group_id: 1,
                    object_id: 0,
                },
            },
            authorization_tokens: vec![],
            fill_timeout: None,
            trace_context: None,
        })
        .unwrap();
        request_sender.send(&fetch).await.unwrap();
        let SessionEvent::Fetch(handler) = next_event(&server).await else {
            panic!("expected FETCH");
        };
        let connection = server.publisher().session.connection();
        ControlChannel::of(&connection).fetch_steps.hold();
        Self {
            transport,
            _control: control,
            _request_sender: request_sender,
            request_receiver,
            response_receiver: None,
            streams,
            server,
            connection,
            handler,
            answering: None,
            answer: "AUnanswered",
            attached: false,
            sender: None,
            sender_dropped: false,
            reported: false,
            peer_stopped: false,
            peer_stopped_data: false,
        }
    }

    fn channel(&self) -> &ControlChannel {
        ControlChannel::of(&self.connection)
    }

    fn sender(&self) -> Arc<FetchDataSender> {
        self.sender.clone().expect("the model has a live sender")
    }

    async fn step(&mut self, action: &str, after: &State<'_>) {
        match action {
            "appOkWrite" => {
                let handler = self.handler.clone();
                let end_location = Location {
                    group_id: 1,
                    object_id: 0,
                };
                self.answering = Some(tokio::spawn(async move {
                    handler.ok(false, end_location).await
                }));
            }
            "appOkAdvance" => self.channel().fetch_steps.release(FetchStep::OkAdvance),
            "appError" => {
                let answered = within(
                    self.handler
                        .error(RequestErrorCode::InternalError, "refused".to_string()),
                )
                .await;
                self.answer = match answered {
                    Ok(()) | Err(TransportSendError::Stopped { .. }) => "AError",
                    Err(_) => "AFailed",
                };
            }
            "openResponse" => {
                let created = within(
                    self.server
                        .publisher()
                        .create_fetch_stream(self.handler.request_id),
                )
                .await;
                if let Ok(sender) = created {
                    self.attached = true;
                    self.sender = Some(Arc::new(sender));
                    let response = within(self.transport.accept_uni()).await;
                    self.response_receiver = Some(response.unwrap());
                }
            }
            "closeResponse" => {
                let sender = self.sender();
                tokio::spawn(async move { sender.close().await });
            }
            "resetResponse" => {
                let sender = self.sender();
                tokio::spawn(async move { sender.reset(DataStreamResetCode::Cancelled).await });
            }
            "dropResponse" => {
                let sender = self.sender.take().and_then(Arc::into_inner);
                drop(sender.expect("only the driver holds the live sender"));
                self.sender_dropped = true;
            }
            "sendObjectStopped" => {
                let sent = within(self.sender().send_object(&object())).await;
                assert!(sent.is_err(), "the peer stopped the response");
            }
            "reportEnded" => {
                self.channel().fetch_steps.release(FetchStep::ReportEnded);
                self.reported = true;
            }
            "peerStop" => {
                self.request_receiver.stop(STOP_CODE);
                if after.peer_stopped_data {
                    let response = self.response_receiver.as_mut();
                    response.expect("an open response").stop(STOP_CODE);
                }
                self.peer_stopped = true;
                self.peer_stopped_data = after.peer_stopped_data;
            }
            "noticeStop" => self.channel().fetch_steps.release(FetchStep::NoticeStop),
            other => panic!("unknown action {other}"),
        }
        tokio::time::sleep(SETTLED).await;
        if let Some(answering) = self.answering.take_if(|answering| answering.is_finished()) {
            self.answer = match answering.await.unwrap() {
                Ok(()) => "AOk",
                Err(_) => "AFailed",
            };
        }
    }

    fn observe(&self) -> State<'static> {
        let held = self.channel().fetch_steps.held();
        let fetch = self
            .channel()
            .requests()
            .incoming
            .get(&self.handler.fetch.request_id)
            .map(|stream| (stream.fetch.progress, stream.fetch.response().is_some()));
        State {
            entry: match fetch {
                None => "ERemoved",
                Some((FetchProgress::Open, _)) => "EDelivered",
                Some((FetchProgress::OkSent, _)) => "EOkSent",
                Some((FetchProgress::ResponseEnded, _)) => "EResponseEnded",
            },
            attached: fetch.map_or(self.attached, |(_, attached)| attached),
            half: match ServerStreams::end(&self.streams.accepted_bi, 0).flatten() {
                None => "HOpen",
                Some(End::Fin) => "HFin",
                Some(End::Reset) => "HReset",
            },
            resp: match ServerStreams::end(&self.streams.opened_uni, 1) {
                None => "RNone",
                Some(None) => "ROpen",
                Some(Some(End::Fin)) => "RFin",
                Some(Some(End::Reset)) => "RReset",
            },
            sender: match &self.sender {
                _ if self.sender_dropped => "DDropped",
                None => "DNone",
                Some(sender) if sender.has_ended() => "DEnded",
                Some(_) => "DLive",
            },
            report: if held.contains(&FetchStep::ReportEnded) {
                "ReportPending"
            } else if self.reported {
                "Reported"
            } else {
                "NoReport"
            },
            answer: if held.contains(&FetchStep::OkAdvance) {
                "AOkWritten"
            } else if self.answering.is_some() {
                "an answer neither written nor finished"
            } else {
                self.answer
            },
            peer_stopped: self.peer_stopped,
            peer_stopped_data: self.peer_stopped_data,
            noticed: self.peer_stopped && !held.contains(&FetchStep::NoticeStop),
        }
    }
}

fn object() -> Object {
    Object {
        location: Location {
            group_id: 0,
            object_id: 0,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: 128,
        status: ObjectStatus::Normal,
        extension_headers: Default::default(),
        payload: Bytes::from_static(b"o"),
        ends_group: false,
    }
}

async fn replay(trace: &Trace) {
    let mut driver = Driver::new().await;
    assert_eq!(driver.observe(), model_state(&trace.states[0]), "init");
    for (step, state) in trace.states.iter().enumerate().skip(1) {
        let action = action(state);
        eprintln!("{} step {step}: {action}", trace.path.display());
        let after = model_state(state);
        driver.step(action, &after).await;
        assert_eq!(driver.observe(), after, "after {action}");
    }
    driver.channel().fetch_steps.pass();
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let traces = traces();

    // Act / Assert
    for trace in &traces {
        replay(trace).await;
    }
}
