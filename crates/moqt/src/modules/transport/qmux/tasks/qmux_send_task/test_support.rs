use std::collections::{HashMap, VecDeque};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use tokio::sync::mpsc;

use super::{Flow, SendStreamState, Sender};
use crate::modules::{
    executor,
    transport::qmux::{
        frame::{Frame, stream_frame_overhead},
        message_transport::MessageSink,
        session_state::{Command, SessionState},
        stream_id::StreamKind,
    },
};

struct NullSink;

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl MessageSink for NullSink {
    async fn send(&mut self, _message: Bytes) -> anyhow::Result<()> {
        Ok(())
    }

    async fn close(&mut self, _reason: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

pub(crate) struct StreamView {
    pub(crate) offset: u64,
    pub(crate) queue_bytes: usize,
    pub(crate) max_stream_data: u64,
    pub(crate) fin_pending: bool,
}

pub(crate) struct SenderSnapshot {
    pub(crate) peer_max_data: u64,
    pub(crate) sent_total: u64,
    pub(crate) stream_max_stream_data: Option<u64>,
    pub(crate) reset_final_size: Option<u64>,
}

/// Drives the send task's per-record pieces one model action at a time.
pub(crate) struct SenderHarness {
    sender: Option<Sender<NullSink>>,
    snapshot: Option<SenderSnapshot>,
}

impl SenderHarness {
    pub(crate) fn new(
        session: std::sync::Arc<SessionState>,
        commands: mpsc::UnboundedReceiver<Command>,
    ) -> Self {
        let closed = session.closed();
        Self {
            sender: Some(Sender {
                sink: NullSink,
                session,
                commands,
                closed,
                peer: None,
                peer_max_data: 0,
                sent_total: 0,
                streams: HashMap::new(),
                finishing: Vec::new(),
                control: VecDeque::new(),
                next_ping: 1,
                last_ping_at: executor::now(),
                served: 0,
                data_blocked_reported: false,
                granted_bidirectional: 0,
                granted_unidirectional: 0,
            }),
            snapshot: None,
        }
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.sender.is_some()
    }

    pub(crate) fn handle_queued(&mut self) {
        loop {
            let command = {
                let sender = self.sender.as_mut().expect("sender alive");
                sender.commands.try_recv().ok()
            };
            let Some(command) = command else {
                break;
            };
            let flow = futures::executor::block_on(
                self.sender.as_mut().expect("sender alive").handle(command),
            );
            assert!(
                matches!(flow, Flow::Continue),
                "the model has no Close/Stop"
            );
        }
    }

    pub(crate) fn refresh(&mut self) {
        self.sender.as_mut().expect("sender alive").refresh();
    }

    /// Runs the send task's `grant_released_streams` for peer uni streams and
    /// returns the MAX_STREAMS frame it queues, if any.
    pub(crate) fn grant_released_uni(&mut self) -> Vec<Frame> {
        let sender = self.sender.as_mut().expect("sender alive");
        sender.control.clear();
        sender.grant_released_streams(StreamKind::Unidirectional);
        sender.control.drain(..).collect()
    }

    pub(crate) fn granted_unidirectional(&self) -> u64 {
        self.sender
            .as_ref()
            .expect("sender alive")
            .granted_unidirectional
    }

    fn stream_state(&self, stream_id: u64) -> &SendStreamState {
        self.sender
            .as_ref()
            .expect("sender alive")
            .streams
            .get(&stream_id)
            .expect("the stream is present")
    }

    /// Sends exactly `k` stream bytes in one `append_stream_data` call by
    /// setting the record bound to the frames for those bytes.
    pub(crate) fn transmit(&mut self, stream_id: u64, k: usize) -> Vec<Frame> {
        let (queue, offset, max_stream_data, peer_max_data, sent_total) = {
            let stream = self.stream_state(stream_id);
            let sender = self.sender.as_ref().expect("sender alive");
            (
                stream.queue.iter().map(Bytes::len).collect::<Vec<_>>(),
                stream.offset,
                stream.max_stream_data,
                sender.peer_max_data,
                sender.sent_total,
            )
        };
        let mut chunks = queue;
        let mut offset = offset;
        let mut sent_total = sent_total;
        let mut remaining = k;
        let mut max = 0;
        while remaining > 0 {
            let chunk = chunks.first_mut().expect("the queue has bytes");
            let credit = (max_stream_data - offset).min(peer_max_data - sent_total) as usize;
            let length = (*chunk).min(credit);
            assert!(length > 0, "the model transmits only sendable bytes");
            let take = length.min(remaining);
            max += stream_frame_overhead(stream_id, offset, length) + take;
            offset += take as u64;
            sent_total += take as u64;
            remaining -= take;
            if take == *chunk {
                chunks.remove(0);
            } else {
                *chunk -= take;
            }
        }
        let mut record = BytesMut::new();
        self.sender
            .as_mut()
            .expect("sender alive")
            .append_stream_data(&mut record, max);
        let frames = Frame::decode_record(record.freeze()).expect("encoded stream frames decode");
        let sent: usize = frames
            .iter()
            .map(|frame| match frame {
                Frame::Stream { data, .. } => data.len(),
                other => panic!("unexpected frame in stream data record: {other:?}"),
            })
            .sum();
        assert_eq!(
            sent, k,
            "append_stream_data sent {sent} bytes instead of {k}"
        );
        frames
    }

    pub(crate) fn transmit_fin(&mut self, stream_id: u64) -> Vec<Frame> {
        let offset = self.stream_state(stream_id).offset;
        let overhead = stream_frame_overhead(stream_id, offset, 0);
        let mut record = BytesMut::new();
        self.sender
            .as_mut()
            .expect("sender alive")
            .append_stream_data(&mut record, overhead + 1);
        let frames = Frame::decode_record(record.freeze()).expect("the FIN frame decodes");
        assert!(
            matches!(
                frames.as_slice(),
                [Frame::Stream {
                    data,
                    fin: true,
                    ..
                }] if data.is_empty()
            ),
            "transmitFin sends an empty FIN frame: {frames:?}"
        );
        frames
    }

    /// What `send_record` does once the record is written.
    pub(crate) fn written(&mut self) {
        self.sender.as_mut().expect("sender alive").fins_written();
    }

    pub(crate) fn is_finishing(&self) -> bool {
        self.sender
            .as_ref()
            .is_some_and(|sender| !sender.finishing.is_empty())
    }

    pub(crate) fn stop(&mut self, stream_id: u64) -> SenderSnapshot {
        let sender = self.sender.take().expect("sender alive");
        let snapshot = SenderSnapshot {
            peer_max_data: sender.peer_max_data,
            sent_total: sender.sent_total,
            stream_max_stream_data: sender
                .streams
                .get(&stream_id)
                .map(|stream| stream.max_stream_data),
            reset_final_size: reset_final_size(&sender.control),
        };
        self.snapshot = Some(SenderSnapshot {
            peer_max_data: snapshot.peer_max_data,
            sent_total: snapshot.sent_total,
            stream_max_stream_data: snapshot.stream_max_stream_data,
            reset_final_size: snapshot.reset_final_size,
        });
        snapshot
    }

    pub(crate) fn stream_view(&self, stream_id: u64) -> Option<StreamView> {
        let sender = self.sender.as_ref()?;
        let stream = sender.streams.get(&stream_id)?;
        Some(StreamView {
            offset: stream.offset,
            queue_bytes: stream.queue.iter().map(Bytes::len).sum(),
            max_stream_data: stream.max_stream_data,
            fin_pending: stream.fin_pending,
        })
    }

    pub(crate) fn peer_max_data(&self) -> u64 {
        match &self.sender {
            Some(sender) => sender.peer_max_data,
            None => self.snapshot.as_ref().expect("stopped").peer_max_data,
        }
    }

    pub(crate) fn sent_total(&self) -> u64 {
        match &self.sender {
            Some(sender) => sender.sent_total,
            None => self.snapshot.as_ref().expect("stopped").sent_total,
        }
    }

    pub(crate) fn stopped_stream_max_stream_data(&self) -> Option<u64> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.stream_max_stream_data)
    }

    pub(crate) fn reset_final_size(&self) -> Option<u64> {
        match &self.sender {
            Some(sender) => reset_final_size(&sender.control),
            None => self.snapshot.as_ref().expect("stopped").reset_final_size,
        }
    }
}

fn reset_final_size(control: &VecDeque<Frame>) -> Option<u64> {
    control.iter().rev().find_map(|frame| match frame {
        Frame::ResetStream { final_size, .. } => Some(*final_size),
        _ => None,
    })
}
