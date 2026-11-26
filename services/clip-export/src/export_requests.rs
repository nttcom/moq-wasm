//! Export requests over MoQT, for an editor that cannot reach this process's
//! HTTP API, such as one on a cloud relay while `clip-export` runs on site:
//! each editor PUBLISHes the track `requests` under
//! `<request namespace>/<editor>`, one group per request, and reads the
//! states of its clips from the track `status` that `clip-export` PUBLISHes
//! in the same namespace, one group per state. A request names its clip
//! `job`; one already taken is ignored, so an editor that publishes its
//! request again changes nothing.

use std::{collections::HashMap, sync::Arc};

use anyhow::{Result, bail};
use bytes::Bytes;
use moqt::client::{
    GroupStartOptions, PublishRequest, PublishTrackOptions, Session, TrackWriter, WatchEvent,
};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::{
    clip::{ClipExportTask, ClipRegistry, ClipReplayTask, ClipState, Relays},
    export::connect,
    program::Program,
};

const REQUESTS_TRACK: &str = "requests";
const STATUS_TRACK: &str = "status";

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ExportRequest {
    Export {
        job: String,
        program: Program,
    },
    /// Plays an exported clip again, as `POST /clips/<id>/play` does.
    Replay {
        job: String,
    },
}

#[derive(Debug, Serialize)]
struct JobStatus<'a> {
    job: &'a str,
    namespace: String,
    #[serde(flatten)]
    state: ClipState,
}

/// Takes the requests of every editor under `prefix` on the relay the clips
/// are played on, until that relay ends the session.
pub(crate) async fn take_requests(
    relays: Relays,
    registry: ClipRegistry,
    prefix: Vec<String>,
) -> Result<()> {
    let session = Arc::new(connect(&relays.publish).await?);
    let watch = session.watch_tracks(&prefix).await?;
    tracing::info!(track_namespace_prefix = %prefix.join("/"), "taking export requests");
    let mut editors: HashMap<Vec<String>, EditorRequestsTask> = HashMap::new();
    while let Some(event) = watch.next().await {
        let WatchEvent::Track(request) = event else {
            continue;
        };
        if request.track() != REQUESTS_TRACK || request.namespace().len() != prefix.len() + 1 {
            if let Err(error) = request.reject().await {
                tracing::debug!(?error, "PUBLISH_ERROR failed");
            }
            continue;
        }
        // An editor that published its requests again replaces its task.
        let namespace = request.namespace().to_vec();
        let task =
            EditorRequestsTask::run(session.clone(), request, relays.clone(), registry.clone());
        editors.insert(namespace, task);
    }
    bail!("the relay ended the request namespace subscription")
}

/// Reads one editor's requests from the start of the current group and
/// reports its clips' states.
struct EditorRequestsTask {
    handle: JoinHandle<()>,
}

impl EditorRequestsTask {
    fn run(
        session: Arc<Session>,
        request: PublishRequest,
        relays: Relays,
        registry: ClipRegistry,
    ) -> Self {
        let handle = tokio::spawn(async move {
            let track_namespace = request.namespace().join("/");
            if let Err(error) = take_editor_requests(&session, request, &relays, &registry).await {
                tracing::warn!(%track_namespace, ?error, "export requests ended");
            }
        });
        Self { handle }
    }
}

impl Drop for EditorRequestsTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn take_editor_requests(
    session: &Session,
    request: PublishRequest,
    relays: &Relays,
    registry: &ClipRegistry,
) -> Result<()> {
    let namespace = request.namespace().to_vec();
    let subscription = request
        .accept_current_group(GroupStartOptions::default())
        .await?;
    let status = Arc::new(
        session
            .publish_track(
                &namespace,
                STATUS_TRACK,
                PublishTrackOptions {
                    publish: true,
                    ..PublishTrackOptions::default()
                },
            )
            .await?,
    );
    let mut reports: HashMap<String, StatusReportTask> = HashMap::new();
    while let Some(object) = subscription.next().await? {
        match serde_json::from_slice(&object.payload) {
            Ok(ExportRequest::Export { job, program }) => {
                if !valid_job(&job) || program.segments.is_empty() {
                    tracing::warn!(track_namespace = %namespace.join("/"), "invalid export request");
                    continue;
                }
                // A request taken before, by this editor's earlier PUBLISH
                // too, is reported but not exported again.
                if let Some(clip_namespace) = registry.insert(&job) {
                    tracing::info!(track_namespace = %clip_namespace.join("/"), "export requested");
                    ClipExportTask::run(
                        program,
                        job.clone(),
                        clip_namespace,
                        relays.clone(),
                        registry.clone(),
                    );
                }
                reports
                    .entry(job.clone())
                    .or_insert_with(|| StatusReportTask::run(job, status.clone(), registry));
            }
            Ok(ExportRequest::Replay { job }) => {
                if ClipReplayTask::run(job, relays.publish.clone(), registry.clone()).is_none() {
                    tracing::warn!(track_namespace = %namespace.join("/"), "replay of a clip that is not replayable");
                }
            }
            Err(error) => {
                tracing::warn!(track_namespace = %namespace.join("/"), %error, "unreadable export request");
            }
        }
    }
    Ok(())
}

/// A job names its clip's namespace element.
fn valid_job(job: &str) -> bool {
    !job.is_empty() && !job.contains('/')
}

/// Writes each state of one clip to its editor's `status` track.
struct StatusReportTask {
    handle: JoinHandle<()>,
}

impl StatusReportTask {
    fn run(job: String, status: Arc<TrackWriter>, registry: &ClipRegistry) -> Self {
        let clip = registry.namespace(&job).zip(registry.watch(&job));
        let handle = tokio::spawn(async move {
            let Some((clip_namespace, mut states)) = clip else {
                return;
            };
            loop {
                let state = states.borrow_and_update().clone();
                let report = JobStatus {
                    job: &job,
                    namespace: clip_namespace.join("/"),
                    state,
                };
                let payload = serde_json::to_vec(&report).expect("a job status serializes");
                if let Err(error) = status.write_group(Bytes::from(payload)).await {
                    tracing::warn!(track_namespace = %clip_namespace.join("/"), ?error, "clip status not written");
                }
                if states.changed().await.is_err() {
                    return;
                }
            }
        });
        Self { handle }
    }
}

impl Drop for StatusReportTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_a_job_that_can_name_a_namespace_element() {
        // Act / Assert
        assert!(valid_job("a1b2-C3_d4"));
        assert!(!valid_job(""));
        assert!(!valid_job("cam/1"));
    }

    #[test]
    fn reads_an_export_and_a_replay_request() {
        // Act
        let export: ExportRequest = serde_json::from_value(serde_json::json!({
            "kind": "export",
            "job": "j1",
            "program": { "segments": [], "overlays": [] }
        }))
        .unwrap();
        let replay: ExportRequest =
            serde_json::from_value(serde_json::json!({ "kind": "replay", "job": "j1" })).unwrap();

        // Assert
        assert!(matches!(export, ExportRequest::Export { job, .. } if job == "j1"));
        assert!(matches!(replay, ExportRequest::Replay { job } if job == "j1"));
    }

    #[test]
    fn reports_a_state_with_its_job_and_clip() {
        // Act
        let json = serde_json::to_value(JobStatus {
            job: "j1",
            namespace: "anon/highlights/j1".to_owned(),
            state: ClipState::Exporting {
                rendered: 1,
                total: 2,
            },
        })
        .unwrap();

        // Assert
        assert_eq!(
            json,
            serde_json::json!({
                "job": "j1",
                "namespace": "anon/highlights/j1",
                "state": "exporting",
                "rendered": 1,
                "total": 2
            })
        );
    }
}
