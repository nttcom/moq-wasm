use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use broadcast::selection::{AudioTrack, Selection, VideoTrack};
use clap::ValueEnum;
use mediapack::{Timestamp, loc};
use moqt::TrackObject;
use serde::{Deserialize, Serialize};

use crate::{
    file_writer::{ClosedFile, RecordingFile, suffixed_path},
    pipeline::{FileTracks, Output, Pipeline, capture_timestamp},
    state_sync_task::now_ms,
    upload_task::{Upload, UploadFormat, UploadQueue},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Layout {
    /// The video and the audio in one file.
    Combined,
    /// Each track in its own file, `<stem>-<track>.mp4`.
    PerTrack,
}

/// Audio held while the video has yet to send its first object; one more and the
/// recording starts from the audio.
const MAX_PENDING_AUDIO: usize = 500;

/// A publisher's capture time further than this from the recorder's clock does
/// not place its files on the room's timeline. The earliest file is the room's
/// origin, so one clock far behind would push everyone else's media past the
/// timeline `transcode` composites.
const MAX_CLOCK_SKEW: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy)]
enum VideoInput {
    Off,
    On(loc::VideoCodec),
    /// Listed, but it sent no object before the held audio passed the limit.
    Late(loc::VideoCodec),
}

pub(crate) struct Uploader {
    pub(crate) queue: UploadQueue,
    pub(crate) prefix: object_store::path::Path,
    pub(crate) started_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RecordedFile {
    pub(crate) path: PathBuf,
    pub(crate) key: Option<object_store::path::Path>,
    pub(crate) capture_origin: Option<Timestamp>,
}

pub(crate) struct Recording {
    files: Vec<TrackFile>,
    video: Option<usize>,
    audio: Option<usize>,
    video_input: VideoInput,
    layout: Layout,
    path: PathBuf,
    segment_length: Option<Duration>,
    /// The publisher's capture time of the first object, which the media in the
    /// files is relative to.
    capture_origin: Option<Timestamp>,
    /// Where the files start on the room's timeline: `capture_origin`, or the
    /// recorder's clock when the publisher's is wrong.
    room_origin: Option<Timestamp>,
    pending_audio: VecDeque<TrackObject>,
    uploader: Option<Uploader>,
    closed: Vec<RecordedFile>,
}

struct TrackFile {
    pipeline: Pipeline,
    file: RecordingFile,
    track: Option<String>,
}

impl Recording {
    pub(crate) async fn create(
        selection: &Selection,
        layout: Layout,
        path: PathBuf,
        segment_length: Option<Duration>,
        uploader: Option<Uploader>,
    ) -> Result<Self> {
        let mut recording = Self {
            files: Vec::new(),
            video: None,
            audio: None,
            video_input: VideoInput::Off,
            layout,
            path,
            segment_length,
            capture_origin: None,
            room_origin: None,
            pending_audio: VecDeque::new(),
            uploader,
            closed: Vec::new(),
        };
        if layout == Layout::Combined {
            let tracks = FileTracks {
                video: selection.video.as_ref().map(|video| video.codec),
                audio: None,
            };
            let file = TrackFile::create(tracks, None, &recording.path, segment_length).await?;
            recording.files.push(file);
        }
        if let Some(video) = &selection.video {
            recording.add_video(video).await?;
        }
        if let Some(audio) = &selection.audio {
            recording.add_audio(audio).await?;
        }
        Ok(recording)
    }

    pub(crate) async fn add_video(&mut self, track: &VideoTrack) -> Result<()> {
        let index = match (self.video, self.layout) {
            (Some(index), _) => index,
            (None, Layout::Combined) => 0,
            (None, Layout::PerTrack) => {
                let tracks = FileTracks {
                    video: Some(track.codec),
                    audio: None,
                };
                let file =
                    TrackFile::create(tracks, Some(&track.name), &self.path, self.segment_length)
                        .await?;
                self.files.push(file);
                self.files.len() - 1
            }
        };
        self.files[index].pipeline.add_video(track.codec);
        self.video = Some(index);
        self.video_input = VideoInput::On(track.codec);
        Ok(())
    }

    pub(crate) async fn end_video(&mut self) -> Result<()> {
        self.video_input = VideoInput::Off;
        if let Some(index) = self.video {
            self.files[index].pipeline.end_video()?;
        }
        let pending = std::mem::take(&mut self.pending_audio);
        self.set_origin(pending.front().and_then(capture_timestamp));
        self.write_pending_audio(pending).await
    }

    pub(crate) async fn add_audio(&mut self, track: &AudioTrack) -> Result<()> {
        if let Some(index) = self.audio {
            return self.files[index].pipeline.add_audio(track.config.clone());
        }
        let index = match self.layout {
            Layout::Combined => {
                self.files[0].pipeline.add_audio(track.config.clone())?;
                0
            }
            Layout::PerTrack => {
                let tracks = FileTracks {
                    video: None,
                    audio: Some(track.config.clone()),
                };
                let file =
                    TrackFile::create(tracks, Some(&track.name), &self.path, self.segment_length)
                        .await?;
                self.files.push(file);
                self.files.len() - 1
            }
        };
        self.audio = Some(index);
        Ok(())
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|file| file.file.path())
    }

    pub(crate) async fn push_video(&mut self, object: &TrackObject) -> Result<()> {
        self.set_origin(capture_timestamp(object));
        let index = self.video.context("video object without a video track")?;
        if let VideoInput::Late(codec) = self.video_input {
            self.files[index].pipeline.add_video(codec);
            self.video_input = VideoInput::On(codec);
        }
        let output = self.files[index]
            .pipeline
            .push_video(object, self.capture_origin)?;
        self.write(index, output).await?;
        let pending = std::mem::take(&mut self.pending_audio);
        self.write_pending_audio(pending).await
    }

    pub(crate) async fn push_audio(&mut self, object: &TrackObject) -> Result<()> {
        if !matches!(self.video_input, VideoInput::On(_)) {
            self.set_origin(capture_timestamp(object));
        }
        match self.capture_origin {
            Some(origin) => self.write_audio(object, origin).await,
            None => {
                self.pending_audio.push_back(object.clone());
                if self.pending_audio.len() > MAX_PENDING_AUDIO {
                    if self
                        .pending_audio
                        .front()
                        .and_then(capture_timestamp)
                        .is_some()
                    {
                        self.stop_waiting_for_video().await?;
                    } else {
                        self.pending_audio.pop_front();
                    }
                }
                Ok(())
            }
        }
    }

    /// Takes `capture` as the origin unless one is already set.
    fn set_origin(&mut self, capture: Option<Timestamp>) {
        let (None, Some(capture)) = (self.capture_origin, capture) else {
            return;
        };
        self.capture_origin = Some(capture);
        let now = Timestamp::from_millis(now_ms());
        let skew = Duration::from_micros(capture.micros().abs_diff(now.micros()));
        self.room_origin = Some(if skew > MAX_CLOCK_SKEW {
            tracing::warn!(
                file_path = %self.path.display(),
                capture_origin_us = capture.micros(),
                "capture time is over an hour off; placed by the recorder's clock"
            );
            now
        } else {
            capture
        });
    }

    async fn stop_waiting_for_video(&mut self) -> Result<()> {
        let video_input = self.video_input;
        self.end_video().await?;
        if let VideoInput::On(codec) = video_input {
            self.video_input = VideoInput::Late(codec);
        }
        Ok(())
    }

    async fn write_pending_audio(&mut self, pending: VecDeque<TrackObject>) -> Result<()> {
        let Some(origin) = self.capture_origin else {
            self.pending_audio = pending;
            return Ok(());
        };
        for audio in pending {
            self.write_audio(&audio, origin).await?;
        }
        Ok(())
    }

    async fn write_audio(&mut self, object: &TrackObject, origin: Timestamp) -> Result<()> {
        if capture_timestamp(object).is_some_and(|capture| capture < origin) {
            return Ok(());
        }
        let index = self.audio.context("audio object without an audio track")?;
        let output = self.files[index]
            .pipeline
            .push_audio(object, Some(origin))?;
        self.write(index, output).await
    }

    async fn write(&mut self, index: usize, output: Output) -> Result<()> {
        if let Some(closed) = self.files[index].write(output).await? {
            let track = self.files[index].track.clone();
            self.close(track.as_deref(), closed);
        }
        Ok(())
    }

    pub(crate) async fn finish(mut self) -> Result<Vec<RecordedFile>> {
        if self.capture_origin.is_none() {
            self.end_video().await?;
        }
        for mut file in std::mem::take(&mut self.files) {
            let tail = file.pipeline.finish()?;
            let closed = file.file.finish(&tail).await?;
            let metadata = tokio::fs::metadata(&closed.path)
                .await
                .with_context(|| format!("cannot read {}", closed.path.display()))?;
            if metadata.len() == 0 {
                if let Err(error) = tokio::fs::remove_file(&closed.path).await {
                    tracing::warn!(
                        file_path = %closed.path.display(),
                        %error,
                        "cannot remove an empty recording file"
                    );
                }
                continue;
            }
            self.close(file.track.as_deref(), closed);
        }
        Ok(self.closed)
    }

    fn close(&mut self, track: Option<&str>, closed: ClosedFile) {
        let key = self
            .uploader
            .as_ref()
            .map(|uploader| uploader.upload(track, &closed));
        self.closed.push(RecordedFile {
            path: closed.path,
            key,
            capture_origin: self.room_origin,
        });
    }
}

impl Uploader {
    fn upload(&self, track: Option<&str>, closed: &ClosedFile) -> object_store::path::Path {
        let mut key = self.prefix.clone();
        key.extend(track.iter().flat_map(|track| track.split('/')));
        key.extend([format!("{}-{}.mp4", self.started_at_ms, closed.index)]);
        self.queue.upload(Upload {
            path: closed.path.clone(),
            key: key.clone(),
            format: UploadFormat::FragmentedMp4,
        });
        key
    }
}

impl TrackFile {
    async fn create(
        tracks: FileTracks,
        track: Option<&str>,
        path: &Path,
        segment_length: Option<Duration>,
    ) -> Result<Self> {
        let path = match track {
            Some(track) => suffixed_path(path, &track.replace('/', "_")),
            None => path.to_path_buf(),
        };
        Ok(Self {
            pipeline: Pipeline::new(tracks, segment_length)?,
            file: RecordingFile::create(path).await?,
            track: track.map(str::to_string),
        })
    }

    async fn write(&mut self, output: Output) -> Result<Option<ClosedFile>> {
        let mut closed = None;
        if let Some(tail) = output.previous_file_tail {
            closed = Some(self.file.rotate(&tail).await?);
            tracing::info!(file_path = %self.file.path().display(), "recording into a new file");
        }
        self.file.write(&output.data).await?;
        if output.group_complete {
            self.file.flush().await?;
        }
        Ok(closed)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mediapack::{MediaEvent, loc::VideoCodec};
    use object_store::{ObjectStoreExt, memory::InMemory};

    use crate::upload_task::UploadTask;

    use super::*;
    use crate::test_support::{
        audio_samples, demux, first_video_capture, fixture, opus_config, opus_object, scratch_dir,
        video_samples,
    };

    fn video_track() -> VideoTrack {
        VideoTrack {
            name: "video/profile_1".to_string(),
            codec: VideoCodec::H264,
        }
    }

    fn selection() -> Selection {
        Selection {
            video: Some(video_track()),
            audio: Some(AudioTrack {
                name: "audio".to_string(),
                config: opus_config(),
            }),
        }
    }

    async fn record(layout: Layout, dir: &Path, uploader: Option<Uploader>) -> Vec<PathBuf> {
        let fixture = fixture();
        let video_capture = first_video_capture(&fixture.video[0]);
        let mut recording =
            Recording::create(&selection(), layout, dir.join("rec.mp4"), None, uploader)
                .await
                .unwrap();
        let paths = recording.paths().map(Path::to_path_buf).collect();
        recording.push_video(&fixture.video[0]).await.unwrap();
        recording
            .push_audio(&opus_object(1, 0, video_capture + 30_000))
            .await
            .unwrap();
        recording.push_video(&fixture.video[1]).await.unwrap();
        recording.finish().await.unwrap();
        paths
    }

    #[tokio::test]
    async fn per_track_layout_writes_each_track_to_its_own_file_on_one_timeline() {
        // Arrange
        let dir = scratch_dir();

        // Act
        let paths = record(Layout::PerTrack, &dir, None).await;

        // Assert: the audio keeps its 30 ms offset to the video in the other file
        assert_eq!(
            paths,
            [
                dir.join("rec-video_profile_1.mp4"),
                dir.join("rec-audio.mp4")
            ]
        );
        let video = demux(&std::fs::read(&paths[0]).unwrap());
        let audio = demux(&std::fs::read(&paths[1]).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(video_samples(&video)[0].pts, Timestamp::ZERO);
        assert!(audio_samples(&video).is_empty());
        assert!(video_samples(&audio).is_empty());
        assert_eq!(audio_samples(&audio)[0].pts, Timestamp::from_millis(30));
        assert!(audio.contains(&MediaEvent::AudioConfig(opus_config())));
    }

    async fn record_combined(
        audio_before: &[TrackObject],
        audio_after: &[TrackObject],
    ) -> Vec<MediaEvent> {
        let fixture = fixture();
        let dir = scratch_dir();
        let mut recording = Recording::create(
            &selection(),
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();
        for audio in audio_before {
            recording.push_audio(audio).await.unwrap();
        }
        recording.push_video(&fixture.video[0]).await.unwrap();
        for audio in audio_after {
            recording.push_audio(audio).await.unwrap();
        }
        recording.push_video(&fixture.video[1]).await.unwrap();
        recording.finish().await.unwrap();
        let recorded = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        recorded
    }

    #[tokio::test]
    async fn audio_captured_before_the_first_video_object_is_dropped() {
        // Arrange: the audio subscription starts one group before the video's
        let start = first_video_capture(&fixture().video[0]);
        let audio = [
            opus_object(0, 0, start - 40_000),
            opus_object(0, 1, start - 20_000),
            opus_object(1, 0, start),
            opus_object(1, 1, start + 20_000),
        ];

        // Act
        let recorded = record_combined(&[], &audio).await;

        // Assert
        let pts: Vec<_> = audio_samples(&recorded)
            .iter()
            .map(|sample| sample.pts)
            .collect();
        assert_eq!(pts, [Timestamp::ZERO, Timestamp::from_millis(20)]);
    }

    #[tokio::test]
    async fn audio_arriving_before_the_first_video_object_keeps_its_offset() {
        // Arrange: the audio of the video's first group overtakes its keyframe
        let start = first_video_capture(&fixture().video[0]);

        // Act
        let recorded = record_combined(&[opus_object(1, 0, start + 30_000)], &[]).await;

        // Assert
        assert_eq!(video_samples(&recorded)[0].pts, Timestamp::ZERO);
        assert_eq!(audio_samples(&recorded)[0].pts, Timestamp::from_millis(30));
    }

    fn audio_outlasting_the_wait_for_video(end: u64) -> Vec<TrackObject> {
        let count = MAX_PENDING_AUDIO as u64 + 1;
        (0..count)
            .map(|index| opus_object(1, index, end - (count - index) * 20_000))
            .collect()
    }

    #[tokio::test]
    async fn a_camera_that_sends_no_frame_loses_no_audio() {
        // Arrange: more audio than is held while waiting for the camera's first frame
        let start = first_video_capture(&fixture().video[0]);
        let audio = audio_outlasting_the_wait_for_video(start);
        let dir = scratch_dir();
        let mut recording = Recording::create(
            &selection(),
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();

        // Act
        for audio in &audio {
            recording.push_audio(audio).await.unwrap();
        }
        recording.finish().await.unwrap();

        // Assert: every frame is written, from the first one
        let recorded = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        let recorded = audio_samples(&recorded);
        assert_eq!(recorded.len(), audio.len());
        assert_eq!(recorded[0].pts, Timestamp::ZERO);
    }

    async fn record_a_camera_slower_than_the_wait(layout: Layout, dir: &Path) -> Vec<RecordedFile> {
        let fixture = fixture();
        let start = first_video_capture(&fixture.video[0]);
        let mut recording =
            Recording::create(&selection(), layout, dir.join("rec.mp4"), None, None)
                .await
                .unwrap();
        for audio in audio_outlasting_the_wait_for_video(start) {
            recording.push_audio(&audio).await.unwrap();
        }
        for object in &fixture.video {
            recording.push_video(object).await.unwrap();
        }
        recording.finish().await.unwrap()
    }

    #[tokio::test]
    async fn a_camera_slower_than_the_wait_joins_the_combined_recording_in_the_next_file() {
        // Arrange
        let dir = scratch_dir();

        // Act
        let files = record_a_camera_slower_than_the_wait(Layout::Combined, &dir).await;

        // Assert: the video follows on the audio's timeline
        let next = demux(&std::fs::read(dir.join("rec-2.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(files.len(), 2);
        let video = video_samples(&next);
        assert_eq!(video.len(), video_samples(&fixture().events).len());
        assert_eq!(video[0].pts, Timestamp::from_millis(10_020));
    }

    #[tokio::test]
    async fn a_camera_slower_than_the_wait_is_recorded_in_its_own_file() {
        // Arrange
        let dir = scratch_dir();

        // Act
        let files = record_a_camera_slower_than_the_wait(Layout::PerTrack, &dir).await;

        // Assert
        let video = demux(&std::fs::read(dir.join("rec-video_profile_1.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(files.len(), 2);
        let video = video_samples(&video);
        assert_eq!(video.len(), video_samples(&fixture().events).len());
        assert_eq!(video[0].pts, Timestamp::from_millis(10_020));
    }

    #[tokio::test]
    async fn an_audio_track_listed_after_the_recording_started_joins_the_combined_file() {
        // Arrange: the first catalog listed the audio track without its configuration
        let fixture = fixture();
        let start = first_video_capture(&fixture.video[0]);
        let dir = scratch_dir();
        let video_only = Selection {
            audio: None,
            ..selection()
        };
        let mut recording = Recording::create(
            &video_only,
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();

        // Act: the next catalog lists it before the first video object arrives
        recording
            .add_audio(&selection().audio.unwrap())
            .await
            .unwrap();
        recording.push_video(&fixture.video[0]).await.unwrap();
        recording
            .push_audio(&opus_object(1, 0, start + 20_000))
            .await
            .unwrap();
        recording.push_video(&fixture.video[1]).await.unwrap();
        let paths: Vec<_> = recording.paths().map(Path::to_path_buf).collect();
        recording.finish().await.unwrap();

        // Assert
        let recorded = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(paths, [dir.join("rec.mp4")]);
        assert!(recorded.contains(&MediaEvent::AudioConfig(opus_config())));
        assert_eq!(video_samples(&recorded).len(), 2);
        assert_eq!(audio_samples(&recorded)[0].pts, Timestamp::from_millis(20));
    }

    async fn record_mute_and_unmute(layout: Layout, dir: &Path) -> Vec<PathBuf> {
        let fixture = fixture();
        let start = first_video_capture(&fixture.video[0]);
        let (last, earlier) = fixture.video.split_last().unwrap();
        let mut recording =
            Recording::create(&selection(), layout, dir.join("rec.mp4"), None, None)
                .await
                .unwrap();
        recording.push_video(&earlier[0]).await.unwrap();
        recording
            .push_audio(&opus_object(1, 0, start + 20_000))
            .await
            .unwrap();
        for object in &earlier[1..] {
            recording.push_video(object).await.unwrap();
        }
        recording
            .add_audio(&selection().audio.unwrap())
            .await
            .unwrap();
        recording
            .push_audio(&opus_object(last.group_id, 0, start + 1_000_000))
            .await
            .unwrap();
        recording.push_video(last).await.unwrap();
        let paths = recording.paths().map(Path::to_path_buf).collect();
        recording.finish().await.unwrap();
        paths
    }

    #[tokio::test]
    async fn audio_listed_again_after_it_ended_resumes_in_the_combined_file() {
        // Arrange
        let dir = scratch_dir();

        // Act
        let paths = record_mute_and_unmute(Layout::Combined, &dir).await;

        // Assert: one file with every video sample, and the audio on both sides of the gap
        let recorded = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(paths, [dir.join("rec.mp4")]);
        assert_eq!(
            video_samples(&recorded).len(),
            video_samples(&fixture().events).len()
        );
        let audio: Vec<_> = audio_samples(&recorded)
            .iter()
            .map(|sample| sample.pts)
            .collect();
        assert_eq!(
            audio,
            [Timestamp::from_millis(20), Timestamp::from_millis(1_000)]
        );
    }

    #[tokio::test]
    async fn audio_listed_again_after_it_ended_goes_on_in_its_own_file() {
        // Arrange
        let dir = scratch_dir();

        // Act
        let paths = record_mute_and_unmute(Layout::PerTrack, &dir).await;

        // Assert: no second audio file
        let audio = demux(&std::fs::read(dir.join("rec-audio.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            paths,
            [
                dir.join("rec-video_profile_1.mp4"),
                dir.join("rec-audio.mp4")
            ]
        );
        let audio: Vec<_> = audio_samples(&audio)
            .iter()
            .map(|sample| sample.pts)
            .collect();
        assert_eq!(
            audio,
            [Timestamp::from_millis(20), Timestamp::from_millis(1_000)]
        );
    }

    async fn record_camera_off_and_on(layout: Layout, dir: &Path) -> Vec<PathBuf> {
        let fixture = fixture();
        let start = first_video_capture(&fixture.video[0]);
        let (first_group, second_group): (Vec<_>, Vec<_>) = fixture
            .video
            .iter()
            .partition(|object| object.group_id == 1);
        let mut recording =
            Recording::create(&selection(), layout, dir.join("rec.mp4"), None, None)
                .await
                .unwrap();
        for object in first_group {
            recording.push_video(object).await.unwrap();
        }
        recording.end_video().await.unwrap();
        for index in 0..2 {
            recording
                .push_audio(&opus_object(5, index, start + 20_000 * (index + 1)))
                .await
                .unwrap();
        }
        recording.add_video(&video_track()).await.unwrap();
        for object in second_group {
            recording.push_video(object).await.unwrap();
        }
        let paths = recording.paths().map(Path::to_path_buf).collect();
        recording.finish().await.unwrap();
        paths
    }

    #[tokio::test]
    async fn video_listed_again_after_it_ended_resumes_in_the_combined_file() {
        // Arrange
        let dir = scratch_dir();

        // Act
        let paths = record_camera_off_and_on(Layout::Combined, &dir).await;

        // Assert: one file with every video sample and the audio recorded while the camera was off
        let recorded = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(paths, [dir.join("rec.mp4")]);
        assert_eq!(
            video_samples(&recorded).len(),
            video_samples(&fixture().events).len()
        );
        let audio: Vec<_> = audio_samples(&recorded)
            .iter()
            .map(|sample| sample.pts)
            .collect();
        assert_eq!(
            audio,
            [Timestamp::from_millis(20), Timestamp::from_millis(40)]
        );
    }

    #[tokio::test]
    async fn video_listed_again_after_it_ended_goes_on_in_its_own_file() {
        // Arrange
        let dir = scratch_dir();

        // Act
        let paths = record_camera_off_and_on(Layout::PerTrack, &dir).await;

        // Assert: no second video file
        let video = demux(&std::fs::read(dir.join("rec-video_profile_1.mp4")).unwrap());
        let audio = demux(&std::fs::read(dir.join("rec-audio.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            paths,
            [
                dir.join("rec-video_profile_1.mp4"),
                dir.join("rec-audio.mp4")
            ]
        );
        assert_eq!(
            video_samples(&video).len(),
            video_samples(&fixture().events).len()
        );
        assert_eq!(audio_samples(&audio).len(), 2);
    }

    #[tokio::test]
    async fn finish_returns_every_file_written_with_the_capture_origin() {
        // Arrange: an audio-only start, so the camera's first keyframe rotates into a second file
        let fixture = fixture();
        let start = first_video_capture(&fixture.video[0]);
        let dir = scratch_dir();
        let audio_only = Selection {
            video: None,
            ..selection()
        };
        let mut recording = Recording::create(
            &audio_only,
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();
        recording
            .push_audio(&opus_object(1, 0, start - 1_000_000))
            .await
            .unwrap();
        recording.add_video(&video_track()).await.unwrap();
        for object in &fixture.video {
            recording.push_video(object).await.unwrap();
        }

        // Act
        let files = recording.finish().await.unwrap();

        // Assert: both files on the first audio object's origin
        std::fs::remove_dir_all(&dir).unwrap();
        let capture_origin = Some(Timestamp::from_micros(start - 1_000_000));
        assert_eq!(
            files,
            [
                RecordedFile {
                    path: dir.join("rec.mp4"),
                    key: None,
                    capture_origin,
                },
                RecordedFile {
                    path: dir.join("rec-2.mp4"),
                    key: None,
                    capture_origin,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_capture_origin_far_from_the_recorders_clock_is_replaced_by_the_clock() {
        // Arrange: a publisher whose clock is 7 hours behind
        let dir = scratch_dir();
        let audio_only = Selection {
            video: None,
            ..selection()
        };
        let mut recording = Recording::create(
            &audio_only,
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();
        let before_ms = now_ms();
        let capture_us = (before_ms - 7 * 60 * 60 * 1000) * 1000;

        // Act
        for (object_id, capture_us) in [(0, capture_us), (1, capture_us + 20_000)] {
            recording
                .push_audio(&opus_object(1, object_id, capture_us))
                .await
                .unwrap();
        }
        let files = recording.finish().await.unwrap();

        // Assert: placed on the recorder's clock, with the media still on the publisher's timeline
        let recorded = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        let origin_ms = files[0].capture_origin.unwrap().millis();
        assert!(
            (before_ms..=now_ms()).contains(&origin_ms),
            "origin {origin_ms} ms"
        );
        let pts: Vec<_> = audio_samples(&recorded)
            .iter()
            .map(|sample| sample.pts)
            .collect();
        assert_eq!(pts, [Timestamp::ZERO, Timestamp::from_millis(20)]);
    }

    #[tokio::test]
    async fn a_recording_without_video_starts_with_the_audio_and_adds_the_video_at_its_keyframe() {
        // Arrange: a participant who joined with the camera off
        let fixture = fixture();
        let start = first_video_capture(&fixture.video[0]);
        let dir = scratch_dir();
        let audio_only = Selection {
            video: None,
            ..selection()
        };
        let mut recording = Recording::create(
            &audio_only,
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();

        // Act: audio 1 s before the camera's first keyframe; the camera turns on between two audio frames
        recording
            .push_audio(&opus_object(1, 0, start - 1_000_000))
            .await
            .unwrap();
        recording.add_video(&video_track()).await.unwrap();
        recording
            .push_audio(&opus_object(1, 1, start - 980_000))
            .await
            .unwrap();
        for object in &fixture.video {
            recording.push_video(object).await.unwrap();
        }
        recording
            .push_audio(&opus_object(2, 0, start + 20_000))
            .await
            .unwrap();
        let paths: Vec<_> = recording.paths().map(Path::to_path_buf).collect();
        recording.finish().await.unwrap();

        // Assert: the audio-only file ends at the first keyframe, the next one holds both tracks on the audio's timeline
        let first = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        let next = demux(&std::fs::read(dir.join("rec-2.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(paths, [dir.join("rec-2.mp4")]);
        assert!(video_samples(&first).is_empty());
        let first_audio: Vec<_> = audio_samples(&first)
            .iter()
            .map(|sample| sample.pts)
            .collect();
        assert_eq!(first_audio, [Timestamp::ZERO, Timestamp::from_millis(20)]);
        let video = video_samples(&next);
        assert_eq!(video.len(), video_samples(&fixture.events).len());
        assert!(video[0].is_keyframe);
        assert_eq!(video[0].pts, Timestamp::from_millis(1_000));
        assert_eq!(audio_samples(&next)[0].pts, Timestamp::from_millis(1_020));
    }

    #[tokio::test]
    async fn audio_held_for_a_video_that_ended_before_its_first_object_is_written() {
        // Arrange: one audio frame held while no video object has arrived
        let start = first_video_capture(&fixture().video[0]);
        let dir = scratch_dir();
        let mut recording = Recording::create(
            &selection(),
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();
        recording
            .push_audio(&opus_object(1, 0, start))
            .await
            .unwrap();

        // Act: the camera turns off before its first keyframe, then another audio frame arrives
        recording.end_video().await.unwrap();
        recording
            .push_audio(&opus_object(1, 1, start + 20_000))
            .await
            .unwrap();
        recording.finish().await.unwrap();

        // Assert: the held frame sets the origin
        let recorded = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        let audio: Vec<_> = audio_samples(&recorded)
            .iter()
            .map(|sample| sample.pts)
            .collect();
        assert_eq!(audio, [Timestamp::ZERO, Timestamp::from_millis(20)]);
        assert!(video_samples(&recorded).is_empty());
    }

    #[tokio::test]
    async fn combined_layout_writes_both_tracks_into_one_file() {
        // Arrange
        let dir = scratch_dir();

        // Act
        let paths = record(Layout::Combined, &dir, None).await;

        // Assert
        assert_eq!(paths, [dir.join("rec.mp4")]);
        let recorded = demux(&std::fs::read(&paths[0]).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(video_samples(&recorded).len(), 2);
        assert_eq!(audio_samples(&recorded).len(), 1);
    }

    #[tokio::test]
    async fn per_track_finish_leaves_out_a_track_that_never_wrote_media() {
        // Arrange: audio is listed but only video objects arrive
        let fixture = fixture();
        let dir = scratch_dir();
        let mut recording = Recording::create(
            &selection(),
            Layout::PerTrack,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();
        recording.push_video(&fixture.video[0]).await.unwrap();
        recording.push_video(&fixture.video[1]).await.unwrap();

        // Act
        let files = recording.finish().await.unwrap();

        // Assert: only the video file is returned and the empty audio file is gone
        let audio_exists = dir.join("rec-audio.mp4").exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            files
                .iter()
                .map(|file| file.path.as_path())
                .collect::<Vec<_>>(),
            [dir.join("rec-video_profile_1.mp4").as_path()]
        );
        assert!(!audio_exists);
    }

    #[tokio::test]
    async fn combined_finish_leaves_out_a_file_without_media() {
        // Arrange: only a non-keyframe arrives, so the pipeline drops it
        let fixture = fixture();
        let dir = scratch_dir();
        let mut recording = Recording::create(
            &selection(),
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();
        recording.push_video(&fixture.video[1]).await.unwrap();

        // Act
        let files = recording.finish().await.unwrap();

        // Assert
        let file_exists = dir.join("rec.mp4").exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(files.is_empty());
        assert!(!file_exists);
    }

    #[tokio::test]
    async fn finish_writes_audio_held_while_the_camera_never_sent_a_frame() {
        // Arrange: audio is held waiting for a video object that never arrives
        let start = first_video_capture(&fixture().video[0]);
        let dir = scratch_dir();
        let mut recording = Recording::create(
            &selection(),
            Layout::Combined,
            dir.join("rec.mp4"),
            None,
            None,
        )
        .await
        .unwrap();
        recording
            .push_audio(&opus_object(1, 0, start))
            .await
            .unwrap();

        // Act
        let files = recording.finish().await.unwrap();

        // Assert: the held audio is written on its own origin
        let recorded = demux(&std::fs::read(dir.join("rec.mp4")).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(audio_samples(&recorded).len(), 1);
        assert_eq!(audio_samples(&recorded)[0].pts, Timestamp::ZERO);
    }

    #[tokio::test]
    async fn uploads_each_track_under_its_own_key_and_deletes_the_local_files() {
        // Arrange
        let dir = scratch_dir();
        let store = Arc::new(InMemory::new());
        let task = UploadTask::run(store.clone(), None);
        let uploader = Uploader {
            queue: task.queue(),
            prefix: object_store::path::Path::from("recordings/anon/live"),
            started_at_ms: 1_700_000_000_000,
        };

        // Act
        let paths = record(Layout::PerTrack, &dir, Some(uploader)).await;
        task.finish().await;

        // Assert: a `/` in the track name nests the key
        let video = store
            .get(&"recordings/anon/live/video/profile_1/1700000000000-1.mp4".into())
            .await
            .unwrap();
        let audio = store
            .get(&"recordings/anon/live/audio/1700000000000-1.mp4".into())
            .await
            .unwrap();
        let video = demux(&video.bytes().await.unwrap());
        let audio = demux(&audio.bytes().await.unwrap());
        assert!(paths.iter().all(|path| !path.exists()));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(video_samples(&video).len(), 2);
        assert_eq!(audio_samples(&audio).len(), 1);
    }
}
