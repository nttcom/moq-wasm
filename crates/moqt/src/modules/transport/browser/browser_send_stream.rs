use std::{
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

use async_trait::async_trait;
use bytes::BytesMut;
use js_sys::Uint8Array;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{WebTransportSendStream, WritableStreamDefaultWriter};

use super::{
    browser_stats::BrowserStats,
    js_value::{error_name, error_source, js_error, stream_error_code, web_transport_error},
};
use crate::modules::transport::transport_send_stream::{
    SendFailure, TransportSendError, TransportSendStream, classify_send_failure, stopped_code,
};

#[derive(Debug)]
pub struct BrowserSendStream {
    stream: WebTransportSendStream,
    writer: WritableStreamDefaultWriter,
    /// `writer.closed` while `poll_stopped` waits on it; a STOP_SENDING
    /// rejects it, in Chromium possibly without its code.
    closed: Option<JsFuture>,
    closed_check: Option<JsFuture>,
    stats: Rc<BrowserStats>,
    ended: bool,
}

impl BrowserSendStream {
    pub(crate) fn new(
        stream: WebTransportSendStream,
        stats: Rc<BrowserStats>,
    ) -> anyhow::Result<Self> {
        let writer = stream.get_writer().map_err(js_error)?;
        let closed_check = Some(JsFuture::from(writer.closed()));
        Ok(Self {
            stream,
            writer,
            closed: None,
            closed_check,
            stats,
            ended: false,
        })
    }
}

#[async_trait(?Send)]
impl TransportSendStream for BrowserSendStream {
    async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
        let chunk = Uint8Array::new_with_length(buffer.len() as u32);
        chunk.copy_from(buffer);
        JsFuture::from(self.writer.write_with_chunk(&chunk))
            .await
            .map_err(send_error)?;
        self.stats.add_sent(buffer.len());
        Ok(())
    }

    /// `writer.close()` resolves only once the peer has acknowledged the FIN.
    fn close(&mut self) -> Result<(), TransportSendError> {
        self.ended = true;
        let close = self.writer.close();
        spawn_local(async move {
            if let Err(error) = JsFuture::from(close).await {
                tracing::debug!(?error, "failed to close send stream");
            }
        });
        Ok(())
    }

    async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
        let reason = web_transport_error(error_code).map_err(send_error)?;
        self.ended = true;
        JsFuture::from(self.writer.abort_with_reason(&reason))
            .await
            .map(|_| ())
            .map_err(send_error)
    }

    /// WebTransport's `sendOrder` orders streams the same way as the QUIC
    /// stream priority: a higher value is sent first.
    fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
        js_sys::Reflect::set(
            &self.stream,
            &JsValue::from_str("sendOrder"),
            &JsValue::from(priority),
        )
        .map(|_| ())
        .map_err(send_error)
    }

    fn poll_stopped(&mut self, cx: &mut Context<'_>) -> Poll<Option<u64>> {
        let closed = self
            .closed
            .get_or_insert_with(|| JsFuture::from(self.writer.closed()));
        let polled = Pin::new(closed).poll(cx);
        if polled.is_ready() {
            self.closed = None;
        }
        polled.map(|closed| {
            closed
                .err()
                .and_then(|error| stopped_code(self.ended, send_failure(&error)))
        })
    }

    fn is_stopped(&mut self) -> bool {
        let Some(closed) = self.closed_check.as_mut() else {
            return true;
        };
        let settled = Pin::new(closed)
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready();
        if settled {
            self.closed_check = None;
        }
        settled
    }
}

/// Dropping only releases the JavaScript handles: the session keeps the
/// stream open, neither finished nor reset, so the peer would wait on it.
/// `abort()` without a `WebTransportError` reason resets with code 0.
impl Drop for BrowserSendStream {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let abort = self.writer.abort();
        spawn_local(async move {
            if let Err(error) = JsFuture::from(abort).await {
                tracing::debug!(?error, "failed to reset a dropped send stream");
            }
        });
    }
}

fn send_failure(error: &JsValue) -> SendFailure {
    classify_send_failure(
        stream_error_code(error),
        error_source(error).as_deref(),
        error_name(error).as_deref(),
    )
}

fn send_error(error: JsValue) -> TransportSendError {
    match send_failure(&error) {
        SendFailure::Stopped { code } => TransportSendError::Stopped { code },
        SendFailure::Session => TransportSendError::SessionError {
            reason: format!("{error:?}"),
        },
        SendFailure::Other => TransportSendError::Transport {
            source: js_error(error),
        },
    }
}
