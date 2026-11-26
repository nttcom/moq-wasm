use std::time::Duration;

use anyhow::{Result, ensure};
use mediapack::{
    Timestamp, VideoSample,
    raw_video::{RawVideoFormat, RawVideoFrame},
};
use tokio::{
    sync::mpsc,
    task::{self, JoinHandle},
};

use super::{Htj2kEncoder, Htj2kEncoderConfig};

/// One 1080p frame takes about 70 ms on one core, so three workers keep up
/// with 30 frames per second.
const WORKERS: usize = 3;
const WORKER_QUEUE_CAPACITY: usize = 2;
/// The proxy is the frame scaled down by this factor in each dimension.
pub const PROXY_SCALE: u32 = 4;
const DECOMPOSITIONS: u8 = 5;
/// About 3 bits per pixel and 44 dB PSNR on the crowd_run test sequence.
const FULL_QSTEP: f32 = 0.016;
/// About 3 Mbps at 480x270 and 30 frames per second on crowd_run.
const PROXY_QSTEP: f32 = 0.12;
/// Each HTJ2K frame decodes on its own, so a group could hold one frame; a
/// group per second keeps the media timeline, which gains a record per
/// group, small.
const GROUP_DURATION: Duration = Duration::from_secs(1);

/// One frame as a full-size and a proxy codestream. Both are keyframes when
/// the frame starts a group.
pub struct EncodedFrame {
    pub full: VideoSample,
    pub proxy: VideoSample,
}

struct Job {
    frame: RawVideoFrame,
    starts_group: bool,
}

/// Encodes each frame into a full-size and a proxy codestream on `WORKERS`
/// blocking threads, and hands the results back in the order the frames
/// were pushed. A group starts with the first frame queued and with the
/// first one `GROUP_DURATION` after the current group's start.
pub struct EncodePipeline {
    job_senders: Vec<mpsc::Sender<Job>>,
    next_worker: usize,
    /// The workers that took a frame, in push order, so the results are read
    /// back in that order.
    order_sender: mpsc::UnboundedSender<usize>,
    order_receiver: mpsc::UnboundedReceiver<usize>,
    /// The worker whose result `next` waits for, kept across a cancelled
    /// `next` so no result is skipped.
    awaited: Option<usize>,
    result_receivers: Vec<mpsc::Receiver<Result<EncodedFrame>>>,
    group_start: Option<Timestamp>,
    _workers: Vec<JoinHandle<()>>,
}

impl EncodePipeline {
    /// Fails when the frame size does not scale down to an even proxy width.
    /// Needs a tokio runtime, whose blocking threads run the encoders.
    pub fn run(format: RawVideoFormat) -> Result<Self> {
        let proxy = proxy_format(format)?;
        let (order_sender, order_receiver) = mpsc::unbounded_channel();
        let mut job_senders = Vec::new();
        let mut result_receivers = Vec::new();
        let mut workers = Vec::new();
        for _ in 0..WORKERS {
            let mut full_encoder = Htj2kEncoder::new(Htj2kEncoderConfig {
                format,
                qstep: FULL_QSTEP,
                decompositions: DECOMPOSITIONS,
            })?;
            let mut proxy_encoder = Htj2kEncoder::new(Htj2kEncoderConfig {
                format: proxy,
                qstep: PROXY_QSTEP,
                decompositions: DECOMPOSITIONS,
            })?;
            let (job_sender, mut job_receiver) = mpsc::channel::<Job>(WORKER_QUEUE_CAPACITY);
            let (result_sender, result_receiver) = mpsc::channel(WORKER_QUEUE_CAPACITY);
            workers.push(task::spawn_blocking(move || {
                while let Some(job) = job_receiver.blocking_recv() {
                    let encoded = encode(&mut full_encoder, &mut proxy_encoder, &job);
                    if result_sender.blocking_send(encoded).is_err() {
                        break;
                    }
                }
            }));
            job_senders.push(job_sender);
            result_receivers.push(result_receiver);
        }
        Ok(Self {
            job_senders,
            next_worker: 0,
            order_sender,
            order_receiver,
            awaited: None,
            result_receivers,
            group_start: None,
            _workers: workers,
        })
    }

    /// Queues the frame on the next worker. Returns false, dropping the
    /// frame, when that worker is still busy with earlier ones.
    pub fn push(&mut self, frame: RawVideoFrame) -> bool {
        let pts = frame.pts;
        let starts_group = self.group_start.is_none_or(|start| {
            pts.saturating_sub(start).micros() >= GROUP_DURATION.as_micros() as u64
        });
        let worker = self.next_worker;
        if self.job_senders[worker]
            .try_send(Job {
                frame,
                starts_group,
            })
            .is_err()
        {
            return false;
        }
        if starts_group {
            self.group_start = Some(pts);
        }
        self.next_worker = (worker + 1) % self.job_senders.len();
        self.order_sender
            .send(worker)
            .expect("the pipeline holds the order receiver");
        true
    }

    /// The oldest frame not yet returned; waits until it is encoded.
    /// Cancel-safe, so it can wait in a `select!` loop.
    pub async fn next(&mut self) -> Option<Result<EncodedFrame>> {
        let worker = match self.awaited {
            Some(worker) => worker,
            None => *self.awaited.insert(self.order_receiver.recv().await?),
        };
        let result = self.result_receivers[worker].recv().await;
        self.awaited = None;
        result
    }
}

fn proxy_format(format: RawVideoFormat) -> Result<RawVideoFormat> {
    ensure!(
        format.width.is_multiple_of(PROXY_SCALE * 2) && format.height.is_multiple_of(PROXY_SCALE),
        "a {}x{} frame does not scale down by {PROXY_SCALE} to an even width",
        format.width,
        format.height
    );
    RawVideoFormat::new(format.width / PROXY_SCALE, format.height / PROXY_SCALE)
}

fn encode(full: &mut Htj2kEncoder, proxy: &mut Htj2kEncoder, job: &Job) -> Result<EncodedFrame> {
    let sample = |data| VideoSample {
        data,
        is_keyframe: job.starts_group,
        pts: job.frame.pts,
        dts: job.frame.pts,
    };
    let small = downscale(&job.frame, proxy.config().format);
    Ok(EncodedFrame {
        full: sample(full.encode(&job.frame)?),
        proxy: sample(proxy.encode(&small)?),
    })
}

/// Averages each `PROXY_SCALE` x `PROXY_SCALE` block of every plane.
fn downscale(frame: &RawVideoFrame, proxy: RawVideoFormat) -> RawVideoFrame {
    let scale = PROXY_SCALE as usize;
    let mut data = Vec::with_capacity(proxy.frame_len());
    let planes = [
        (
            frame.luma(),
            frame.format.width as usize,
            proxy.width as usize,
        ),
        (
            frame.cb(),
            frame.format.chroma_width() as usize,
            proxy.chroma_width() as usize,
        ),
        (
            frame.cr(),
            frame.format.chroma_width() as usize,
            proxy.chroma_width() as usize,
        ),
    ];
    for (plane, width, small_width) in planes {
        for y in 0..proxy.height as usize {
            for x in 0..small_width {
                let sum: u32 = (0..scale)
                    .flat_map(|dy| {
                        let row = (y * scale + dy) * width + x * scale;
                        plane[row..row + scale]
                            .iter()
                            .map(|&value| u32::from(value))
                    })
                    .sum();
                data.push((sum / (scale * scale) as u32) as u8);
            }
        }
    }
    RawVideoFrame {
        format: proxy,
        pts: frame.pts,
        data: data.into(),
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use mediapack::{
        Timestamp,
        htj2k::{Htj2kConfig, Htj2kSampling},
    };

    use super::*;

    fn frame(format: RawVideoFormat, pts_millis: u64) -> RawVideoFrame {
        let data: Vec<u8> = (0..format.frame_len())
            .map(|index| (index % 200) as u8)
            .collect();
        RawVideoFrame {
            format,
            pts: Timestamp::from_millis(pts_millis),
            data: Bytes::from(data),
        }
    }

    #[test]
    fn averages_each_block_of_every_plane() {
        // Arrange
        let format = RawVideoFormat::new(8, 4).unwrap();
        let mut data = vec![0_u8; format.frame_len()];
        data[..32]
            .iter_mut()
            .enumerate()
            .for_each(|(index, value)| {
                *value = if index % 8 < 4 { 10 } else { 30 };
            });
        data[32..48].fill(100);
        data[48..].fill(200);
        let frame = RawVideoFrame {
            format,
            pts: Timestamp::ZERO,
            data: Bytes::from(data),
        };

        // Act
        let small = downscale(&frame, proxy_format(format).unwrap());

        // Assert: 2x1 luma, 1x1 Cb and 1x1 Cr
        assert_eq!(&small.data[..], &[10, 30, 100, 200]);
    }

    #[test]
    fn rejects_a_size_that_does_not_scale_to_an_even_width() {
        // Act / Assert
        assert!(proxy_format(RawVideoFormat::new(1916, 1080).unwrap()).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn returns_the_frames_in_push_order_with_their_group_starts() {
        // Arrange: frames 0.5 s apart, two per worker
        let format = RawVideoFormat::new(64, 32).unwrap();
        let mut pipeline = EncodePipeline::run(format).unwrap();
        let mut pushed = Vec::new();
        for index in 0..WORKERS as u64 * 2 {
            if pipeline.push(frame(format, index * 500)) {
                pushed.push(index * 500);
            }
        }

        // Act
        let mut encoded = Vec::new();
        for _ in 0..pushed.len() {
            encoded.push(pipeline.next().await.unwrap().unwrap());
        }

        // Assert: a group starts every second, on the full and the proxy alike
        let pts: Vec<u64> = encoded
            .iter()
            .map(|frame| frame.full.pts.millis())
            .collect();
        assert_eq!(pts, pushed);
        let starts: Vec<bool> = encoded.iter().map(|frame| frame.full.is_keyframe).collect();
        let expected: Vec<bool> = pushed.iter().map(|millis| millis % 1_000 == 0).collect();
        assert_eq!(starts, expected);
        assert!(
            encoded
                .iter()
                .all(|frame| frame.proxy.is_keyframe == frame.full.is_keyframe)
        );
        assert_eq!(
            Htj2kConfig::from_codestream(&encoded[0].proxy.data).unwrap(),
            Htj2kConfig {
                width: 16,
                height: 8,
                sampling: Htj2kSampling::YCbCr422,
            }
        );
    }
}
