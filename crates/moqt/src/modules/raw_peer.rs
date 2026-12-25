//! A draft-18 or draft-23 client over raw QUIC that sends and reads wire bytes itself, so
//! that a test states what goes on the wire. It frames control messages and
//! nothing else: the test writes each payload as its draft defines it.

use std::{future::poll_fn, pin::Pin, time::Duration};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio::io::ReadBuf;

use crate::{
    CertificateVerification,
    modules::{
        moqt::version::{Version, application_protocols, draft18::codec},
        transport::{
            DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
            connect_target::ConnectTarget,
            connect_timing::ConnectTiming,
            native::native_connection_creator::NativeConnectionCreator,
            read_error::ReadError,
            transport_connection::{BoxedConnection, BoxedReceiveStream, BoxedSendStream},
            transport_connection_creator::TransportConnectionCreator,
        },
    },
};

const DEADLINE: Duration = Duration::from_secs(5);
const SETUP: u64 = 0x2F00;
const AUTHORIZATION_TOKEN_OPTION: u64 = 0x03;
const USE_VALUE: u64 = 0x3;
const CANCELLED: u64 = 0x1;

/// Every method panics when the server does not do its part within 5 s.
pub struct RawPeer {
    version: Version,
    connection: BoxedConnection,
    _endpoint: NativeConnectionCreator,
    _control: (BoxedSendStream, BoxedReceiveStream),
}

impl RawPeer {
    /// Connects to a server on this host with `version` (draft-18 or draft-23)
    /// and exchanges SETUP (draft-23 §6.2).
    pub async fn connect(port: u16, version: Version, authorization_token: Option<&str>) -> Self {
        let endpoint = NativeConnectionCreator::client(
            &CertificateVerification::Disabled,
            application_protocols(&[version]).unwrap(),
            DEFAULT_MAX_CONCURRENT_BIDI_STREAMS,
        )
        .unwrap();
        let target = ConnectTarget::parse(&format!("moqt://127.0.0.1:{port}")).unwrap();
        let connection = within(
            "connect",
            endpoint.create_new_transport(&target, &mut ConnectTiming::connect()),
        )
        .await
        .unwrap();
        let mut options = BytesMut::new();
        if let Some(token) = authorization_token {
            codec::put_vi64(&mut options, AUTHORIZATION_TOKEN_OPTION);
            codec::put_vi64(&mut options, 2 + token.len() as u64);
            codec::put_vi64(&mut options, USE_VALUE);
            codec::put_vi64(&mut options, 0);
            options.put_slice(token.as_bytes());
        }
        let mut control = within("SETUP stream", connection.open_uni()).await.unwrap();
        within("SETUP", control.send(&frame(version, SETUP, &options)))
            .await
            .unwrap();
        let server_control = within("server SETUP stream", connection.accept_uni())
            .await
            .unwrap();
        Self {
            version,
            connection,
            _endpoint: endpoint,
            _control: (control, server_control),
        }
    }

    /// Opens a request stream and sends its first message.
    pub async fn request(&self, message_type: u64, payload: &[u8]) -> RawRequestStream {
        let (send, receive) = within("request stream", self.connection.open_bi())
            .await
            .unwrap();
        let mut request = RawRequestStream {
            send,
            receive: RawReader::new(receive),
            version: self.version,
        };
        request.send(message_type, payload).await;
        request
    }

    /// The next request stream the server opens; `response` reads its request.
    pub async fn accept_request(&self) -> RawRequestStream {
        let (send, receive) = within("server request stream", self.connection.accept_bi())
            .await
            .unwrap();
        RawRequestStream {
            send,
            receive: RawReader::new(receive),
            version: self.version,
        }
    }

    /// The next unidirectional stream the server opens.
    pub async fn accept_data_stream(&self) -> RawDataStream {
        let stream = within("data stream", self.connection.accept_uni())
            .await
            .unwrap();
        RawDataStream(RawReader::new(stream))
    }

    /// Opens a unidirectional stream, sends `bytes` and a FIN.
    pub async fn send_data_stream(&self, bytes: &[u8]) {
        let mut stream = within("data stream", self.connection.open_uni())
            .await
            .unwrap();
        within("data", stream.send(&BytesMut::from(bytes)))
            .await
            .unwrap();
        stream.close().unwrap();
    }

    /// The code the server closes the connection with.
    pub async fn closed_code(&self) -> Option<u32> {
        within("close", self.connection.closed()).await.code
    }
}

pub struct RawRequestStream {
    send: BoxedSendStream,
    receive: RawReader,
    version: Version,
}

impl RawRequestStream {
    pub async fn send(&mut self, message_type: u64, payload: &[u8]) {
        within(
            "request",
            self.send.send(&frame(self.version, message_type, payload)),
        )
        .await
        .unwrap();
    }

    /// The type and payload of the next message on the request stream.
    pub async fn response(&mut self) -> (u64, Bytes) {
        let message_type = self.receive.vi64().await;
        let length = match self.version {
            Version::Draft18 => self.receive.u16().await as usize,
            _ => self.receive.vi64().await as usize,
        };
        while self.receive.buffered.len() < length {
            assert!(self.receive.fill().await.unwrap(), "truncated response");
        }
        (
            message_type,
            self.receive.buffered.split_to(length).freeze(),
        )
    }

    /// Every message left up to the stream's FIN.
    pub async fn rest(&mut self) -> Vec<(u64, Bytes)> {
        let mut messages = Vec::new();
        while !self.receive.buffered.is_empty()
            || within("stream end", self.receive.fill()).await.unwrap()
        {
            messages.push(self.response().await);
        }
        messages
    }

    /// draft-23 §6.4.2.3: resets the request stream and stops it.
    pub async fn cancel(&mut self) {
        within("cancel", self.send.reset(CANCELLED)).await.unwrap();
        self.receive.stream.stop(CANCELLED);
    }
}

pub struct RawDataStream(RawReader);

impl RawDataStream {
    /// The stream type and, for a FETCH_HEADER (0x5), its Request ID.
    pub async fn header(&mut self) -> (u64, u64) {
        (self.0.vi64().await, self.0.vi64().await)
    }

    /// What follows the header up to the FIN, or the code of the reset.
    pub async fn read_to_end(&mut self) -> Result<Bytes, u64> {
        loop {
            match self.0.fill().await {
                Ok(true) => {}
                Ok(false) => return Ok(self.0.buffered.split().freeze()),
                Err(ReadError::Reset(code)) => return Err(code),
                Err(error) => panic!("data stream failed: {error}"),
            }
        }
    }

    /// Sends STOP_SENDING.
    pub fn stop(&mut self) {
        self.0.stream.stop(CANCELLED);
    }
}

struct RawReader {
    stream: BoxedReceiveStream,
    buffered: BytesMut,
}

impl RawReader {
    fn new(stream: BoxedReceiveStream) -> Self {
        Self {
            stream,
            buffered: BytesMut::new(),
        }
    }

    /// Reads more into the buffer; `false` at the FIN.
    async fn fill(&mut self) -> Result<bool, ReadError> {
        let mut chunk = [0; 4096];
        let mut read = ReadBuf::new(&mut chunk);
        within(
            "read",
            poll_fn(|cx| Pin::new(&mut self.stream).poll_read(cx, &mut read)),
        )
        .await?;
        self.buffered.put_slice(read.filled());
        Ok(!read.filled().is_empty())
    }

    async fn u16(&mut self) -> u16 {
        while self.buffered.len() < 2 {
            assert!(self.fill().await.unwrap(), "stream ended inside a length");
        }
        self.buffered.get_u16()
    }

    async fn vi64(&mut self) -> u64 {
        loop {
            let mut unread = &self.buffered[..];
            let before = unread.len();
            if let Ok(value) = codec::get_vi64(&mut unread) {
                let consumed = before - unread.len();
                self.buffered.advance(consumed);
                return value;
            }
            assert!(self.fill().await.unwrap(), "stream ended inside a vi64");
        }
    }
}

fn frame(version: Version, message_type: u64, payload: &[u8]) -> BytesMut {
    let mut message = BytesMut::new();
    codec::put_vi64(&mut message, message_type);
    match version {
        Version::Draft18 => message.put_u16(payload.len().try_into().unwrap()),
        _ => codec::put_vi64(&mut message, payload.len() as u64),
    }
    message.put_slice(payload);
    message
}

async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(DEADLINE, future)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}
