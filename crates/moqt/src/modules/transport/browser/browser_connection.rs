use std::{rc::Rc, time::Duration};

use crate::modules::transport::transport_connection::{BoxedReceiveStream, BoxedSendStream};
use anyhow::Context;
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use js_sys::Uint8Array;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    ReadableStreamDefaultReader, WebTransport, WebTransportBidirectionalStream,
    WebTransportCloseInfo, WebTransportDatagramDuplexStream, WebTransportStats, WritableStream,
    WritableStreamDefaultWriter,
};

use super::{
    browser_receive_stream::BrowserReceiveStream,
    browser_send_stream::BrowserSendStream,
    browser_stats::BrowserStats,
    js_value::{js_error, read_next},
};
use crate::modules::transport::{
    application_protocol::NegotiatedProtocol,
    transport_addresses::TransportAddresses,
    transport_connection::{DatagramDelivery, TransportClose, TransportConnection},
    transport_stats::TransportStats,
};

#[derive(Debug)]
pub struct BrowserConnection {
    transport: WebTransport,
    incoming_bi_streams: ReadableStreamDefaultReader,
    incoming_uni_streams: ReadableStreamDefaultReader,
    datagram_reader: ReadableStreamDefaultReader,
    datagram_writer: Option<WritableStreamDefaultWriter>,
    stats: Rc<BrowserStats>,
}

impl BrowserConnection {
    pub(crate) fn new(transport: WebTransport) -> anyhow::Result<Self> {
        let incoming_bi_streams =
            ReadableStreamDefaultReader::new(&transport.incoming_bidirectional_streams())
                .map_err(js_error)?;
        let incoming_uni_streams =
            ReadableStreamDefaultReader::new(&transport.incoming_unidirectional_streams())
                .map_err(js_error)?;
        let datagrams = transport.datagrams();
        let datagram_reader =
            ReadableStreamDefaultReader::new(&datagrams.readable()).map_err(js_error)?;
        let datagram_writer = datagram_writable(&datagrams)
            .map(|writable| writable.get_writer())
            .transpose()
            .map_err(js_error)?;
        Ok(Self {
            transport,
            incoming_bi_streams,
            incoming_uni_streams,
            datagram_reader,
            datagram_writer,
            stats: Rc::default(),
        })
    }

    fn split_bi(
        &self,
        stream: WebTransportBidirectionalStream,
    ) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let send_stream = BrowserSendStream::new(stream.writable(), self.stats.clone())?;
        let receive_stream = BrowserReceiveStream::new(&stream.readable(), self.stats.clone())?;
        Ok((Box::new(send_stream), Box::new(receive_stream)))
    }
}

impl Drop for BrowserConnection {
    fn drop(&mut self) {
        // A JS WebTransport outlives its last Rust handle, unlike quinn's connection.
        self.transport.close();
    }
}

#[async_trait(?Send)]
impl TransportConnection for BrowserConnection {
    async fn closed(&self) -> TransportClose {
        let close = match JsFuture::from(self.transport.closed()).await {
            Ok(close_info) => TransportClose {
                code: js_sys::Reflect::get(&close_info, &JsValue::from_str("closeCode"))
                    .ok()
                    .and_then(|code| code.as_f64())
                    .map(|code| code as u32),
                reason: js_sys::Reflect::get(&close_info, &JsValue::from_str("reason"))
                    .ok()
                    .and_then(|reason| reason.as_string())
                    .unwrap_or_default(),
            },
            Err(error) => TransportClose {
                code: None,
                reason: format!("{error:?}"),
            },
        };
        tracing::info!(transport_close = ?close, "WebTransport connection closed");
        close
    }

    fn close(&self, code: u32, reason: &str) {
        let close_info = WebTransportCloseInfo::new();
        close_info.set_close_code(code);
        close_info.set_reason(reason);
        self.transport.close_with_close_info(&close_info);
        tracing::info!(
            error_code = code,
            error_reason = reason,
            "WebTransport connection close requested"
        );
    }

    async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let stream: WebTransportBidirectionalStream =
            JsFuture::from(self.transport.create_bidirectional_stream())
                .await
                .map_err(js_error)?
                .unchecked_into();
        self.split_bi(stream)
    }

    /// The browser's WebTransport API cannot tell whether the peer's stream
    /// limit allows a stream now, so this waits as `open_bi` does.
    async fn try_open_bi(&self) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
        self.open_bi().await.map(Some)
    }

    async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
        let stream = read_next(&self.incoming_bi_streams)
            .await
            .map_err(js_error)?
            .context("incoming bidirectional streams ended")?;
        self.split_bi(stream.unchecked_into())
    }

    async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
        let stream = JsFuture::from(self.transport.create_unidirectional_stream())
            .await
            .map_err(js_error)?;
        Ok(Box::new(BrowserSendStream::new(
            stream.unchecked_into(),
            self.stats.clone(),
        )?))
    }

    async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
        let stream = read_next(&self.incoming_uni_streams)
            .await
            .map_err(js_error)?
            .context("incoming unidirectional streams ended")?;
        Ok(Box::new(BrowserReceiveStream::new(
            &stream.unchecked_into(),
            self.stats.clone(),
        )?))
    }

    /// The write settles later, so a datagram counts as sent.
    fn send_datagram(&self, bytes: BytesMut) -> anyhow::Result<DatagramDelivery> {
        let writer = self
            .datagram_writer
            .as_ref()
            .context("this browser exposes no datagram writer")?;
        let write = writer.write_with_chunk(&Uint8Array::from(&bytes[..]));
        let stats = self.stats.clone();
        spawn_local(async move {
            match JsFuture::from(write).await {
                Ok(_) => stats.add_sent(bytes.len()),
                Err(error) => tracing::warn!(?error, "failed to send datagram"),
            }
        });
        Ok(DatagramDelivery::Sent)
    }

    async fn receive_datagram(&self) -> anyhow::Result<BytesMut> {
        let datagram = read_next(&self.datagram_reader)
            .await
            .map_err(js_error)?
            .context("datagram stream ended")?;
        let datagram = Uint8Array::from(datagram).to_vec();
        self.stats.add_received(datagram.len());
        Ok(BytesMut::from(Bytes::from(datagram)))
    }

    fn stats(&self) -> TransportStats {
        refresh_rtt(&self.transport, &self.stats);
        self.stats.snapshot()
    }

    fn addresses(&self) -> TransportAddresses {
        TransportAddresses::default()
    }

    fn negotiated_protocol(&self) -> NegotiatedProtocol {
        NegotiatedProtocol::WebTransport {
            protocol: selected_protocol(&self.transport),
        }
    }
}

/// Starts one `WebTransport.getStats()` call unless a refresh is already in
/// flight; its `smoothedRtt` replaces the cached one when it resolves. Browsers
/// without `getStats` and rejected promises leave the cached value alone.
fn refresh_rtt(transport: &WebTransport, stats: &Rc<BrowserStats>) {
    let has_get_stats = js_sys::Reflect::get(transport, &JsValue::from_str("getStats"))
        .ok()
        .is_some_and(|method| method.is_function());
    if !has_get_stats || !stats.begin_rtt_refresh() {
        return;
    }
    let promise = transport.get_stats();
    let stats = stats.clone();
    spawn_local(async move {
        if let Ok(value) = JsFuture::from(promise).await {
            let value: WebTransportStats = value.unchecked_into();
            if let Some(ms) = value.get_smoothed_rtt()
                && ms.is_finite()
                && ms > 0.0
            {
                stats.set_rtt(Duration::from_secs_f64(ms / 1_000.0));
            }
        }
        stats.end_rtt_refresh();
    });
}

/// Reads `WebTransport.protocol`, which web-sys does not expose. `None` when
/// the server selected no subprotocol (`""`) or the browser lacks the attribute.
fn selected_protocol(transport: &WebTransport) -> Option<String> {
    js_sys::Reflect::get(transport, &JsValue::from_str("protocol"))
        .ok()?
        .as_string()
        .filter(|protocol| !protocol.is_empty())
}

/// The WebTransport spec replaced `datagrams.writable` with
/// `datagrams.createWritable()`; Safari only has the new form, Chrome has
/// both. Without either, datagrams cannot be sent but the session still works.
fn datagram_writable(datagrams: &WebTransportDatagramDuplexStream) -> Option<WritableStream> {
    let create_writable =
        js_sys::Reflect::get(datagrams, &JsValue::from_str("createWritable")).ok()?;
    if let Ok(create_writable) = create_writable.dyn_into::<js_sys::Function>() {
        return create_writable
            .call0(datagrams)
            .ok()?
            .dyn_into::<WritableStream>()
            .ok();
    }
    js_sys::Reflect::get(datagrams, &JsValue::from_str("writable"))
        .ok()?
        .dyn_into::<WritableStream>()
        .ok()
}
