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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::{Buf, BytesMut};

    use super::{PayloadSplit, PayloadSplitter};

    const GAP: Duration = Duration::from_millis(20);

    /// An object here is its payload length in one byte, then the payload.
    fn receive_time(splitter: &mut PayloadSplitter, src: &mut BytesMut) -> Option<Duration> {
        std::iter::from_fn(|| {
            splitter
                .decode(src, |src| {
                    Ok::<_, std::convert::Infallible>(
                        src.has_remaining().then(|| ((), usize::from(src.get_u8()))),
                    )
                })
                .unwrap()
        })
        .find_map(|split| match split {
            PayloadSplit::Object { receive_time, .. } => Some(receive_time),
            PayloadSplit::Payload { completed_in, .. } => completed_in,
            PayloadSplit::Head { .. } => None,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn receive_time_spans_an_object_split_across_reads() {
        // Arrange: the first half of an object arrives, then the rest after GAP.
        // The first advance puts the paused clock past the origin of `now`.
        tokio::time::advance(Duration::from_secs(1)).await;
        let mut splitter = PayloadSplitter::after_header(&[]);
        let mut src = BytesMut::from(&b"\x08key"[..]);
        assert_eq!(receive_time(&mut splitter, &mut src), None);
        tokio::time::advance(GAP).await;
        src.extend_from_slice(b"frame");

        // Act
        let receive_time = receive_time(&mut splitter, &mut src);

        // Assert
        assert_eq!(receive_time, Some(GAP));
    }

    #[tokio::test(start_paused = true)]
    async fn receive_time_of_a_following_object_starts_when_its_first_bytes_arrived() {
        // Arrange: the second object's first byte arrives with the first object
        tokio::time::advance(Duration::from_secs(1)).await;
        let mut splitter = PayloadSplitter::after_header(&[]);
        let mut src = BytesMut::from(&b"\x05first\x06"[..]);
        assert_eq!(receive_time(&mut splitter, &mut src), Some(Duration::ZERO));
        tokio::time::advance(GAP).await;
        src.extend_from_slice(b"second");

        // Act
        let receive_time = receive_time(&mut splitter, &mut src);

        // Assert
        assert_eq!(receive_time, Some(GAP));
    }
}
