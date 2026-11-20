use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use broadcast::MoqtTarget;
use moqt::object::Location;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::export::export_clip;

/// A location of the camera's `full` track, as the editor shows it.
#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) struct ClipPoint {
    pub(crate) group: u64,
    pub(crate) object: u64,
}

impl From<ClipPoint> for Location {
    fn from(point: ClipPoint) -> Self {
        Location {
            group_id: point.group,
            object_id: point.object,
        }
    }
}

/// `POST /clips`: the frames from `start` through `end` of the camera
/// broadcast `namespace`, both included.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ClipRequest {
    pub(crate) namespace: String,
    pub(crate) start: ClipPoint,
    pub(crate) end: ClipPoint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum ClipState {
    Exporting,
    /// Encoded; the clip plays once its broadcast has a subscriber.
    Ready,
    Playing,
    Done,
    Failed {
        error: String,
    },
}

/// The clips this process exported, by id.
#[derive(Clone, Default)]
pub(crate) struct ClipRegistry {
    clips: Arc<Mutex<HashMap<u64, ClipState>>>,
    next_id: Arc<Mutex<u64>>,
}

impl ClipRegistry {
    pub(crate) fn state(&self, id: u64) -> Option<ClipState> {
        self.clips
            .lock()
            .expect("clip registry lock")
            .get(&id)
            .cloned()
    }

    pub(crate) fn set(&self, id: u64, state: ClipState) {
        self.clips
            .lock()
            .expect("clip registry lock")
            .insert(id, state);
    }

    fn allocate(&self) -> u64 {
        let mut next = self.next_id.lock().expect("clip id lock");
        *next += 1;
        self.set(*next, ClipState::Exporting);
        *next
    }
}

/// Exports one clip: `id` names it in the registry and its broadcast is
/// `<camera namespace>/clips/<id>`.
pub(crate) struct ClipExportTask {
    pub(crate) id: u64,
    pub(crate) namespace: Vec<String>,
    _handle: JoinHandle<()>,
}

impl ClipExportTask {
    pub(crate) fn run(request: ClipRequest, target: MoqtTarget, registry: ClipRegistry) -> Self {
        let id = registry.allocate();
        let camera: Vec<String> = request
            .namespace
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        let namespace = [camera.clone(), vec!["clips".to_owned(), id.to_string()]].concat();
        let clip_namespace = namespace.clone();
        let handle = tokio::spawn(async move {
            let label = clip_namespace.join("/");
            tracing::info!(track_namespace = %label, "clip export started");
            let outcome = export_clip(&target, &camera, &request, clip_namespace, |state| {
                registry.set(id, state)
            })
            .await;
            match outcome {
                Ok(()) => {
                    registry.set(id, ClipState::Done);
                    tracing::info!(track_namespace = %label, "clip played");
                }
                Err(error) => {
                    tracing::warn!(track_namespace = %label, ?error, "clip export failed");
                    registry.set(
                        id,
                        ClipState::Failed {
                            error: format!("{error:#}"),
                        },
                    );
                }
            }
        });
        Self {
            id,
            namespace,
            _handle: handle,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_clips_from_one_and_starts_them_exporting() {
        // Arrange
        let registry = ClipRegistry::default();

        // Act
        let ids = [registry.allocate(), registry.allocate()];

        // Assert
        assert_eq!(ids, [1, 2]);
        assert_eq!(registry.state(2), Some(ClipState::Exporting));
    }

    #[test]
    fn serializes_a_state_with_its_name() {
        // Act
        let json = serde_json::to_value(ClipState::Failed {
            error: "no frames".to_owned(),
        })
        .unwrap();

        // Assert
        assert_eq!(
            json,
            serde_json::json!({ "state": "failed", "error": "no frames" })
        );
    }
}
