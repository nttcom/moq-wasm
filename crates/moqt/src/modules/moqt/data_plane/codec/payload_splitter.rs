use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};

use crate::modules::executor;

#[derive(Debug)]
pub(crate) enum PayloadSplit<H> {
    Object {
        head: H,
        payload: Bytes,
        receive_time: Duration,
    },
    Head {
        head: H,
        payload_len: usize,
    },
    Payload {
        data: Bytes,
        completed_in: Option<Duration>,
    },
}

#[derive(Debug)]
pub(crate) struct PayloadSplitter {
    payload_remaining: usize,
    object_buffered_at: Option<Duration>,
}

impl PayloadSplitter {
    pub(crate) fn after_header(rest: &[u8]) -> Self {
        Self {
            payload_remaining: 0,
            object_buffered_at: (!rest.is_empty()).then(executor::now),
        }
    }

    pub(crate) fn inside_payload(&self) -> bool {
        self.payload_remaining > 0
    }

    pub(crate) fn decode<H, E>(
        &mut self,
        src: &mut BytesMut,
        decode_head: impl FnOnce(&mut BytesMut) -> Result<Option<(H, usize)>, E>,
    ) -> Result<Option<PayloadSplit<H>>, E> {
        if src.is_empty() {
            return Ok(None);
        }
        let buffered_at = *self.object_buffered_at.get_or_insert_with(executor::now);
        if self.payload_remaining > 0 {
            let data = src.split_to(self.payload_remaining.min(src.len())).freeze();
            self.payload_remaining -= data.len();
            let completed_in =
                (self.payload_remaining == 0).then(|| self.complete_object(buffered_at, src));
            return Ok(Some(PayloadSplit::Payload { data, completed_in }));
        }
        let Some((head, payload_len)) = decode_head(src)? else {
            return Ok(None);
        };
        if src.len() < payload_len {
            self.payload_remaining = payload_len;
            return Ok(Some(PayloadSplit::Head { head, payload_len }));
        }
        let payload = Bytes::copy_from_slice(&src[..payload_len]);
        src.advance(payload_len);
        Ok(Some(PayloadSplit::Object {
            head,
            payload,
            receive_time: self.complete_object(buffered_at, src),
        }))
    }

    fn complete_object(&mut self, buffered_at: Duration, src: &BytesMut) -> Duration {
        let decoded_at = executor::now();
        self.object_buffered_at = (!src.is_empty()).then_some(decoded_at);
        decoded_at.saturating_sub(buffered_at)
    }
}
