use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use broadcast::{
    AudioDelivery, Broadcast, DemandChanges, MediaRendition, MediaSourceConfig, MediaSourceError,
    PushOutcome, TrackKind,
};
use bytes::Bytes;
use mediapack::{AudioLevel, aac::AudioSpecificConfig};
use moqt::{client::PublishTrackOptions, publish::Retention};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use tokio::sync::Notify;

use crate::{
    errors::{announce_error, publish_track_error},
    scope::SessionScope,
    track_writer::TrackWriter,
};

/// An MSF broadcast of media the caller encodes, built by `broadcast` as the
/// browser SDK's is: it publishes the catalog, the LOC tracks and the media
/// timeline, keeps objects for FETCH and answers SUBSCRIBE. Its tracks share
/// the session's origin, so the session's own tracks in the namespace are
/// still answered.
#[pyclass(module = "moq_wasm")]
pub struct MediaBroadcast {
    broadcast: Broadcast,
    scope: SessionScope,
}

impl MediaBroadcast {
    pub(crate) fn new(broadcast: Broadcast, scope: SessionScope) -> Self {
        Self { broadcast, scope }
    }
}

#[pymethods]
impl MediaBroadcast {
    #[pyo3(signature = (name, *, retention_seconds, publish, datagram, priority))]
    #[allow(clippy::too_many_arguments)]
    fn publish_track<'py>(
        &self,
        py: Python<'py>,
        name: String,
        retention_seconds: f64,
        publish: bool,
        datagram: bool,
        priority: u8,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = publish_track_options(retention_seconds, publish, datagram, priority)?;
        let broadcast = self.broadcast.clone();
        let scope = self.scope;
        self.scope.future_into_py(py, async move {
            let writer = broadcast
                .publish_track(&name, options)
                .await
                .map_err(
                    |error| match error.downcast::<moqt::client::PublishTrackError>() {
                        Ok(error) => publish_track_error(error),
                        Err(error) => error.into(),
                    },
                )?;
            Ok(TrackWriter::new_broadcast(writer, scope))
        })
    }

    fn announce<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let broadcast = self.broadcast.clone();
        self.scope.future_into_py(py, async move {
            broadcast.announce().await.map_err(announce_error)?;
            Ok(())
        })
    }

    /// `broadcast::Broadcast::close`: the sources' tracks end with
    /// PUBLISH_DONE after the media pushed before, then the other tracks and
    /// the catalog, then PUBLISH_NAMESPACE_DONE follows unless
    /// `Session.unannounce` withdrew the namespace already, and the session
    /// stops answering for its tracks; later frames raise. Logs a failing
    /// step instead of raising it. A later call awaits the first close and
    /// logs its failure too.
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let closing = self.broadcast.close();
        self.scope.future_into_py(py, async move {
            if let Err(error) = closing.await {
                tracing::debug!(%error, "closing the media broadcast failed");
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        video, audio, *, label, video_bitrate = None, video_framerate = None, cmaf = false,
        on_demand = true, audio_datagrams = false
    ))]
    fn add_source(
        &self,
        video: String,
        audio: Option<String>,
        label: String,
        video_bitrate: Option<u64>,
        video_framerate: Option<u32>,
        cmaf: bool,
        on_demand: bool,
        audio_datagrams: bool,
    ) -> PyResult<MediaSource> {
        let config = MediaSourceConfig {
            video,
            audio,
            label,
            video_bitrate,
            video_framerate,
            video_still_frame_repeat: None,
            cmaf,
            on_demand,
            audio_delivery: if audio_datagrams {
                AudioDelivery::Datagram
            } else {
                AudioDelivery::Subgroup
            },
            audio_dred: false,
        };
        let source = self
            .scope
            .spawning(|| broadcast::MediaSource::new(self.broadcast.clone(), config));
        Ok(MediaSource {
            keyframe_requests: source.keyframe_requests(),
            demands: source.demand_changes(),
            source: Mutex::new(source),
            scope: self.scope,
        })
    }
}

/// One source of a `MediaBroadcast`: a video and an audio track, fed with
/// encoded frames.
#[pyclass(module = "moq_wasm")]
pub struct MediaSource {
    source: Mutex<broadcast::MediaSource>,
    scope: SessionScope,
    keyframe_requests: Arc<Notify>,
    demands: Option<DemandChanges>,
}

impl MediaSource {
    fn with<R>(
        &self,
        call: impl FnOnce(&mut broadcast::MediaSource) -> PyResult<R>,
    ) -> PyResult<R> {
        self.scope.run(|| call(&mut self.source.lock().unwrap()))
    }
}

#[pymethods]
impl MediaSource {
    fn configure_video(&self, codec: &str) -> PyResult<()> {
        self.with(|source| source.configure_video(codec).map_err(py_error))
    }

    fn push_video(&self, data: Vec<u8>, timestamp_micros: u64) -> PyResult<bool> {
        self.with(|source| queued(source.push_video(Bytes::from(data), timestamp_micros)))
    }

    #[pyo3(signature = (name, *, label, bitrate = None, framerate = None))]
    fn add_rendition(
        &self,
        name: &str,
        label: String,
        bitrate: Option<u64>,
        framerate: Option<u32>,
    ) -> PyResult<Rendition> {
        let rendition = self.scope.spawning(|| {
            self.with(|source| Ok(source.add_rendition(name, label, bitrate, framerate)))
        })?;
        Ok(Rendition {
            rendition: Mutex::new(rendition),
            scope: self.scope,
        })
    }

    fn remove_track<'py>(&self, py: Python<'py>, kind: &str) -> PyResult<Bound<'py, PyAny>> {
        let kind = match kind {
            "video" => TrackKind::Video,
            "audio" => TrackKind::Audio,
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown track kind: {other}"
                )));
            }
        };
        let removal = self.with(|source| Ok(source.remove_track(kind)))?;
        self.scope
            .future_into_py(py, async move { Ok(removal.await?) })
    }

    #[pyo3(signature = (codec, sample_rate, channels, *, description = None))]
    fn configure_audio(
        &self,
        codec: &str,
        sample_rate: u32,
        channels: u8,
        description: Option<Vec<u8>>,
    ) -> PyResult<()> {
        self.with(|source| {
            source
                .configure_audio(codec, sample_rate, channels, description.as_deref())
                .map_err(py_error)
        })
    }

    #[pyo3(signature = (data, timestamp_micros, *, level = None, voice_activity = false))]
    fn push_audio(
        &self,
        data: Vec<u8>,
        timestamp_micros: u64,
        level: Option<u8>,
        voice_activity: bool,
    ) -> PyResult<bool> {
        let level = level.map(|level| AudioLevel {
            level,
            voice_activity,
        });
        self.with(|source| queued(source.push_audio(Bytes::from(data), timestamp_micros, level)))
    }

    fn end_audio_group(&self) -> PyResult<bool> {
        self.with(|source| source.end_audio_group().map_err(py_error))
    }

    fn keyframe_request<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let requests = self.keyframe_requests.clone();
        self.scope.future_into_py(py, async move {
            requests.notified().await;
            Ok(())
        })
    }

    fn demand_change<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let next = self
            .demands
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("the source was added with on_demand=False"))?
            .next();
        self.scope.future_into_py(py, async move {
            let demand = next
                .await
                .ok_or_else(|| PyRuntimeError::new_err("the media source stopped publishing"))?;
            Ok(Demand {
                track_name: String::from_utf8_lossy(demand.track_name.as_bytes()).into_owned(),
                wanted: demand.wanted,
            })
        })
    }
}

/// One rendition of a `MediaSource`'s video, fed with encoded frames of the
/// same pictures as the video.
#[pyclass(module = "moq_wasm")]
pub struct Rendition {
    rendition: Mutex<MediaRendition>,
    scope: SessionScope,
}

impl Rendition {
    fn with<R>(&self, call: impl FnOnce(&mut MediaRendition) -> PyResult<R>) -> PyResult<R> {
        self.scope.run(|| call(&mut self.rendition.lock().unwrap()))
    }
}

#[pymethods]
impl Rendition {
    fn configure_video(&self, codec: &str) -> PyResult<()> {
        self.with(|rendition| rendition.configure_video(codec).map_err(py_error))
    }

    fn push_video(&self, data: Vec<u8>, timestamp_micros: u64) -> PyResult<bool> {
        self.with(|rendition| queued(rendition.push_video(Bytes::from(data), timestamp_micros)))
    }
}

/// Raises ValueError for bytes that are no AudioSpecificConfig
/// (ISO/IEC 14496-3 §1.6.2.1).
#[pyfunction]
pub fn check_audio_specific_config(description: &[u8]) -> PyResult<()> {
    AudioSpecificConfig::parse(description)
        .map(drop)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

fn queued(outcome: Result<PushOutcome, MediaSourceError>) -> PyResult<bool> {
    Ok(matches!(outcome.map_err(py_error)?, PushOutcome::Queued))
}

fn py_error(error: MediaSourceError) -> PyErr {
    match error {
        MediaSourceError::InvalidMedia(_) => PyValueError::new_err(error.to_string()),
        _ => PyRuntimeError::new_err(error.to_string()),
    }
}

fn retention(seconds: f64) -> PyResult<Retention> {
    if seconds == 0.0 {
        return Ok(Retention::NewestOnly);
    }
    let duration = Duration::try_from_secs_f64(seconds)
        .map_err(|_| PyValueError::new_err(format!("invalid retention_seconds: {seconds}")))?;
    Ok(Retention::For(duration))
}

pub(crate) fn publish_track_options(
    retention_seconds: f64,
    publish: bool,
    datagram: bool,
    priority: u8,
) -> PyResult<PublishTrackOptions> {
    Ok(PublishTrackOptions {
        retention: retention(retention_seconds)?,
        publish,
        datagram,
        priority,
        on_demand: false,
    })
}

/// Whether a subscriber takes `track_name` (draft-18 §10.10).
#[pyclass(frozen, get_all, module = "moq_wasm")]
pub struct Demand {
    pub track_name: String,
    pub wanted: bool,
}
