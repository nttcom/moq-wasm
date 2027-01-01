//! The write loop's state for a transport that keeps the chunks it takes.

use bytes::Bytes;

use crate::modules::transport::transport_send_stream::SHARED_PIECE_MIN_LEN;

/// What a stream has left to write. A write may cut the last chunk, the
/// payload, anywhere, and quinn counts only the length of the pieces it holds
/// against its send window while each keeps the whole allocation. A short rest
/// is therefore copied. So once a payload is written, quinn counts at least a
/// quarter of every allocation over 64 KiB it keeps.
pub(crate) struct UnwrittenChunks<'a> {
    chunks: &'a mut [Bytes],
    /// The length of the allocation the last chunk shares, `None` once the
    /// last chunk is a copy too short to be copied again.
    shared_allocation_len: Option<usize>,
}

impl<'a> UnwrittenChunks<'a> {
    pub(crate) fn new(chunks: &'a mut [Bytes]) -> Self {
        let shared_allocation_len = chunks.last().map(Bytes::len);
        Self {
            chunks,
            shared_allocation_len,
        }
    }

    /// The chunks to offer the next write, `None` once no byte is left: quinn
    /// makes even an empty chunk wait for flow control credit.
    pub(crate) fn rest(&mut self) -> Option<&mut [Bytes]> {
        let unwritten = self.chunks.iter().any(|chunk| !chunk.is_empty());
        unwritten.then_some(&mut *self.chunks)
    }

    /// Takes what a write left of `rest`, whose first `whole` chunks it took
    /// entirely.
    pub(crate) fn advance(&mut self, whole: usize) {
        self.chunks = &mut std::mem::take(&mut self.chunks)[whole..];
        let (Some(allocation_len), [last]) = (self.shared_allocation_len, &mut *self.chunks) else {
            return;
        };
        // A copy is either short, and kept from here on, or under a quarter of
        // what it replaces, so copying stays linear in the payload however
        // often the write is cut.
        if last.len() < SHARED_PIECE_MIN_LEN || 4 * last.len() < allocation_len {
            *last = Bytes::copy_from_slice(last);
            self.shared_allocation_len = (last.len() >= SHARED_PIECE_MIN_LEN).then_some(last.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use proptest::{prelude::*, sample::select};
    use tokio::sync::oneshot;

    use super::*;
    use crate::modules::test_support::{within, written_uni_stream};

    /// The stream receive window of `server_transport_config`.
    const PEER_STREAM_WINDOW: usize = 1 << 20;

    struct ReportsDrop {
        data: Vec<u8>,
        _dropped: oneshot::Sender<()>,
    }

    impl AsRef<[u8]> for ReportsDrop {
        fn as_ref(&self) -> &[u8] {
            &self.data
        }
    }

    #[tokio::test]
    async fn a_cut_payload_is_freed_once_what_was_written_of_it_is_acknowledged() {
        for (scheme, path) in [("moqt", ""), ("https", "/moq")] {
            // Arrange: the peer reads nothing, so its window ends about 1 KiB
            // before the payload does
            let mut stream = written_uni_stream("cut-payload", scheme, path).await;
            let (dropped_sender, dropped_receiver) = oneshot::channel();
            let mut chunks = [Bytes::from_owner(ReportsDrop {
                data: vec![0; PEER_STREAM_WINDOW + 1024],
                _dropped: dropped_sender,
            })];

            // Act / Assert: the allocation goes although the rest is unwritten
            within(async {
                tokio::select! {
                    _ = dropped_receiver => {}
                    sent = stream.sender.send_chunks(&mut chunks) => {
                        panic!("{scheme}: the peer took the whole payload: {sent:?}")
                    }
                }
            })
            .await;

            // Act / Assert: with no credit left, an empty chunk still goes through
            within(stream.sender.send_chunks(&mut [Bytes::new()]))
                .await
                .unwrap();
        }
    }

    #[test]
    fn a_rest_under_16_kib_is_copied_although_it_is_over_a_quarter_of_its_chunk() {
        // Arrange: a piece of a session's read buffer
        let read_buffer = Bytes::from(vec![0; 64 * 1024]);
        let mut chunks = [read_buffer.slice(..20_000)];
        let mut unwritten = UnwrittenChunks::new(&mut chunks);

        // Act: a write leaves 8 000 bytes
        drop(unwritten.rest().unwrap()[0].split_to(12_000));
        unwritten.advance(0);

        // Assert: nothing of the stream's holds the read buffer any more
        assert!(read_buffer.is_unique());
    }

    const HEAD: &[u8] = b"object head";

    #[derive(Clone, Copy, Debug)]
    enum Cut {
        /// The write takes this many bytes.
        Take(usize),
        /// The write leaves this many bytes.
        Leave(usize),
        /// The write leaves a quarter of the payload, give or take a byte.
        LeaveQuarter(isize),
    }

    fn boundary_len() -> impl Strategy<Value = usize> {
        prop_oneof![
            select(vec![
                1, 1024, 16_383, 16_384, 16_385, 65_535, 65_536, 65_537, 262_145,
            ]),
            1..1_000_000_usize,
        ]
    }

    fn cut() -> impl Strategy<Value = Cut> {
        prop_oneof![
            boundary_len().prop_map(Cut::Take),
            boundary_len().prop_map(Cut::Leave),
            (-1..=1_isize).prop_map(Cut::LeaveQuarter),
        ]
    }

    /// Takes up to `limit` bytes off `chunks` as quinn's `write_chunks` does,
    /// and returns how many chunks it took entirely.
    fn write(chunks: &mut [Bytes], mut limit: usize, pieces: &mut Vec<Bytes>) -> usize {
        let mut whole = 0;
        for chunk in chunks {
            if chunk.len() > limit {
                if limit > 0 {
                    pieces.push(chunk.split_to(limit));
                }
                break;
            }
            limit -= chunk.len();
            pieces.push(std::mem::take(chunk));
            whole += 1;
        }
        whole
    }

    fn addresses(bytes: &Bytes) -> Range<usize> {
        bytes.as_ptr() as usize..bytes.as_ptr() as usize + bytes.len()
    }

    proptest! {
        #[test]
        fn cut_writes_keep_the_bytes_and_bound_what_stays_allocated(
            payload_len in boundary_len(),
            cuts in prop::collection::vec(cut(), 0..12),
        ) {
            // Arrange
            let head = Bytes::from_static(HEAD);
            let payload: Bytes = (0..payload_len).map(|index| (index % 251) as u8).collect();
            let expected = [HEAD, &payload[..]].concat();
            // `pieces` and `allocations` keep every address in use.
            let mut allocations = vec![addresses(&head), addresses(&payload)];
            let mut copies = Vec::new();
            let mut pieces = Vec::new();
            let mut chunks = [head, payload];
            let mut unwritten = UnwrittenChunks::new(&mut chunks);
            let mut cuts = cuts.into_iter();

            // Act
            while let Some(rest) = unwritten.rest() {
                let left: usize = rest.iter().map(Bytes::len).sum();
                let limit = match cuts.next() {
                    Some(Cut::Take(len)) => len,
                    Some(Cut::Leave(len)) => left.saturating_sub(len),
                    Some(Cut::LeaveQuarter(off)) => {
                        left.saturating_sub((payload_len / 4).saturating_add_signed(off))
                    }
                    None => left,
                };
                let whole = write(rest, limit.max(1), &mut pieces);
                let kept = rest[whole..].last().map(addresses);
                unwritten.advance(whole);
                let now = unwritten.rest().and_then(|rest| rest.last().cloned());
                if let (Some(kept), Some(now)) = (kept, now)
                    && addresses(&now) != kept
                {
                    allocations.push(addresses(&now));
                    copies.push(now);
                }
            }

            // Assert: the same bytes in order, and no more copied than the payload
            prop_assert!(pieces.concat() == expected);
            prop_assert!(copies.iter().map(Bytes::len).sum::<usize>() <= payload_len);
            // Assert: from each piece on, quinn counts a quarter of the piece's
            // allocation, unless that is at most 64 KiB
            let mut counted = 0;
            for piece in pieces.iter().rev().filter(|piece| !piece.is_empty()) {
                counted += piece.len();
                let address = piece.as_ptr() as usize;
                let allocation = allocations.iter().find(|range| range.contains(&address));
                let allocation_len = allocation.unwrap().len();
                prop_assert!(
                    allocation_len <= 64 * 1024 || 4 * counted >= allocation_len,
                    "{counted} counted of {allocation_len} allocated"
                );
            }
        }
    }
}
