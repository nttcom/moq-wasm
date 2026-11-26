use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use broadcast::MoqtTarget;
use mediapack::MediaEvent;
use serde::Serialize;
use tokio::task::JoinHandle;

use crate::{
    export::{encode_program, play},
    program::Program,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum ClipState {
    /// `rendered` of the clip's `total` frames are composited; both are 0
    /// while the segments are fetched.
    Exporting {
        rendered: u64,
        total: u64,
    },
    /// Encoded; the clip plays once its broadcast has a subscriber.
    Ready,
    Playing,
    Done,
    Failed {
        error: String,
    },
}

struct Clip {
    namespace: Vec<String>,
    state: ClipState,
    /// The encoded clip, kept so it can be played again.
    events: Option<Arc<Vec<MediaEvent>>>,
}

/// The relay the cameras' `full` tracks are FETCHed from and the one the
/// clips are played on: the same relay, or an on-site and a cloud relay.
#[derive(Clone)]
pub(crate) struct Relays {
    pub(crate) fetch: MoqtTarget,
    pub(crate) publish: MoqtTarget,
}

/// The clips this process exported, by id.
#[derive(Clone, Default)]
pub(crate) struct ClipRegistry {
    clips: Arc<Mutex<HashMap<u64, Clip>>>,
    next_id: Arc<Mutex<u64>>,
}

impl ClipRegistry {
    pub(crate) fn state(&self, id: u64) -> Option<ClipState> {
        let clips = self.clips.lock().expect("clip registry lock");
        clips.get(&id).map(|clip| clip.state.clone())
    }

    fn set(&self, id: u64, state: ClipState) {
        if let Some(clip) = self.clips.lock().expect("clip registry lock").get_mut(&id) {
            clip.state = state;
        }
    }

    fn allocate(&self, clips_namespace: &[String]) -> (u64, Vec<String>) {
        let mut next = self.next_id.lock().expect("clip id lock");
        *next += 1;
        let namespace = [clips_namespace.to_vec(), vec![next.to_string()]].concat();
        self.clips.lock().expect("clip registry lock").insert(
            *next,
            Clip {
                namespace: namespace.clone(),
                state: ClipState::Exporting {
                    rendered: 0,
                    total: 0,
                },
                events: None,
            },
        );
        (*next, namespace)
    }

    /// The namespace and events of an encoded clip that is not playing.
    fn replayable(&self, id: u64) -> Option<(Vec<String>, Arc<Vec<MediaEvent>>)> {
        let clips = self.clips.lock().expect("clip registry lock");
        let clip = clips.get(&id)?;
        let idle = matches!(clip.state, ClipState::Done | ClipState::Failed { .. });
        Some((
            clip.namespace.clone(),
            clip.events.clone().filter(|_| idle)?,
        ))
    }

    fn store(&self, id: u64, events: Arc<Vec<MediaEvent>>) {
        if let Some(clip) = self.clips.lock().expect("clip registry lock").get_mut(&id) {
            clip.events = Some(events);
        }
    }
}

/// Exports one clip: `id` names it in the registry and its broadcast is
/// `<clips namespace>/<id>`.
pub(crate) struct ClipExportTask {
    pub(crate) id: u64,
    pub(crate) namespace: Vec<String>,
    _handle: JoinHandle<()>,
}

impl ClipExportTask {
    pub(crate) fn run(
        program: Program,
        clips_namespace: &[String],
        relays: Relays,
        registry: ClipRegistry,
    ) -> Self {
        let (id, namespace) = registry.allocate(clips_namespace);
        let clip_namespace = namespace.clone();
        let handle = tokio::spawn(async move {
            let label = clip_namespace.join("/");
            tracing::info!(track_namespace = %label, "clip export started");
            let progress_registry = registry.clone();
            let encoded = encode_program(&relays.fetch, &program, move |rendered, total| {
                progress_registry.set(id, ClipState::Exporting { rendered, total })
            })
            .await;
            let outcome = match encoded {
                Ok(events) => {
                    let events = Arc::new(events);
                    registry.store(id, events.clone());
                    play_once(&relays.publish, clip_namespace, &events, id, &registry).await
                }
                Err(error) => Err(error),
            };
            finish(&registry, id, &label, outcome);
        });
        Self {
            id,
            namespace,
            _handle: handle,
        }
    }
}

/// Plays an exported clip again under the same namespace.
pub(crate) struct ClipReplayTask {
    _handle: JoinHandle<()>,
}

impl ClipReplayTask {
    /// `None` when the clip is unknown, not encoded or still playing.
    pub(crate) fn run(id: u64, target: MoqtTarget, registry: ClipRegistry) -> Option<Self> {
        let (namespace, events) = registry.replayable(id)?;
        registry.set(id, ClipState::Ready);
        let handle = tokio::spawn(async move {
            let label = namespace.join("/");
            tracing::info!(track_namespace = %label, "clip replay started");
            let outcome = play_once(&target, namespace, &events, id, &registry).await;
            finish(&registry, id, &label, outcome);
        });
        Some(Self { _handle: handle })
    }
}

async fn play_once(
    target: &MoqtTarget,
    namespace: Vec<String>,
    events: &[MediaEvent],
    id: u64,
    registry: &ClipRegistry,
) -> anyhow::Result<()> {
    registry.set(id, ClipState::Ready);
    play(target, namespace, events, || {
        registry.set(id, ClipState::Playing)
    })
    .await
}

fn finish(registry: &ClipRegistry, id: u64, label: &str, outcome: anyhow::Result<()>) {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_clips_from_one_under_the_namespace() {
        // Arrange
        let registry = ClipRegistry::default();
        let root = ["anon".to_owned(), "highlights".to_owned()];

        // Act
        let first = registry.allocate(&root);
        let second = registry.allocate(&root);

        // Assert
        assert_eq!(first.0, 1);
        assert_eq!(second.1, ["anon", "highlights", "2"]);
        assert_eq!(
            registry.state(2),
            Some(ClipState::Exporting {
                rendered: 0,
                total: 0
            })
        );
    }

    #[test]
    fn replays_only_an_encoded_clip_that_is_not_playing() {
        // Arrange
        let registry = ClipRegistry::default();
        let (id, _) = registry.allocate(&["clips".to_owned()]);
        let before_encoding = registry.replayable(id).is_some();
        registry.store(id, Arc::new(Vec::new()));
        registry.set(id, ClipState::Playing);
        let while_playing = registry.replayable(id).is_some();

        // Act
        registry.set(id, ClipState::Done);

        // Assert
        assert!(!before_encoding && !while_playing);
        assert!(registry.replayable(id).is_some());
    }

    #[test]
    fn serializes_a_state_with_its_name() {
        // Act
        let json = serde_json::to_value(ClipState::Exporting {
            rendered: 3,
            total: 9,
        })
        .unwrap();

        // Assert
        assert_eq!(
            json,
            serde_json::json!({ "state": "exporting", "rendered": 3, "total": 9 })
        );
    }
}
