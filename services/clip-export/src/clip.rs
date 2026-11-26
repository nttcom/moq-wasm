use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use broadcast::MoqtTarget;
use mediapack::MediaEvent;
use serde::Serialize;
use tokio::{sync::watch, task::JoinHandle};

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
    state: watch::Sender<ClipState>,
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

/// The clips this process exported, by id. A clip's broadcast is
/// `<clips namespace>/<id>`.
#[derive(Clone)]
pub(crate) struct ClipRegistry {
    clips_namespace: Vec<String>,
    clips: Arc<Mutex<HashMap<String, Clip>>>,
    next_id: Arc<Mutex<u64>>,
}

impl ClipRegistry {
    pub(crate) fn new(clips_namespace: Vec<String>) -> Self {
        Self {
            clips_namespace,
            clips: Arc::default(),
            next_id: Arc::default(),
        }
    }

    pub(crate) fn state(&self, id: &str) -> Option<ClipState> {
        let clips = self.clips.lock().expect("clip registry lock");
        clips.get(id).map(|clip| clip.state.borrow().clone())
    }

    pub(crate) fn namespace(&self, id: &str) -> Option<Vec<String>> {
        let clips = self.clips.lock().expect("clip registry lock");
        clips.get(id).map(|clip| clip.namespace.clone())
    }

    /// The clip's state now and each time it changes.
    pub(crate) fn watch(&self, id: &str) -> Option<watch::Receiver<ClipState>> {
        let clips = self.clips.lock().expect("clip registry lock");
        clips.get(id).map(|clip| clip.state.subscribe())
    }

    fn set(&self, id: &str, state: ClipState) {
        if let Some(clip) = self.clips.lock().expect("clip registry lock").get(id) {
            clip.state.send_replace(state);
        }
    }

    /// Registers a clip under the next number.
    pub(crate) fn allocate(&self) -> (String, Vec<String>) {
        let mut next = self.next_id.lock().expect("clip id lock");
        loop {
            *next += 1;
            let id = next.to_string();
            if let Some(namespace) = self.insert(&id) {
                return (id, namespace);
            }
        }
    }

    /// Registers a clip under `id` and returns its namespace; `None` when the
    /// id is taken.
    pub(crate) fn insert(&self, id: &str) -> Option<Vec<String>> {
        let mut clips = self.clips.lock().expect("clip registry lock");
        if clips.contains_key(id) {
            return None;
        }
        let namespace = [self.clips_namespace.clone(), vec![id.to_owned()]].concat();
        clips.insert(
            id.to_owned(),
            Clip {
                namespace: namespace.clone(),
                state: watch::Sender::new(ClipState::Exporting {
                    rendered: 0,
                    total: 0,
                }),
                events: None,
            },
        );
        Some(namespace)
    }

    /// The namespace and events of an encoded clip that is not playing.
    fn replayable(&self, id: &str) -> Option<(Vec<String>, Arc<Vec<MediaEvent>>)> {
        let clips = self.clips.lock().expect("clip registry lock");
        let clip = clips.get(id)?;
        let idle = matches!(
            *clip.state.borrow(),
            ClipState::Done | ClipState::Failed { .. }
        );
        Some((
            clip.namespace.clone(),
            clip.events.clone().filter(|_| idle)?,
        ))
    }

    fn store(&self, id: &str, events: Arc<Vec<MediaEvent>>) {
        if let Some(clip) = self.clips.lock().expect("clip registry lock").get_mut(id) {
            clip.events = Some(events);
        }
    }
}

/// Exports the clip registered as `id`.
pub(crate) struct ClipExportTask {
    _handle: JoinHandle<()>,
}

impl ClipExportTask {
    pub(crate) fn run(
        program: Program,
        id: String,
        namespace: Vec<String>,
        relays: Relays,
        registry: ClipRegistry,
    ) -> Self {
        let handle = tokio::spawn(async move {
            let label = namespace.join("/");
            tracing::info!(track_namespace = %label, "clip export started");
            let progress_registry = registry.clone();
            let progress_id = id.clone();
            let encoded = encode_program(&relays.fetch, &program, move |rendered, total| {
                progress_registry.set(&progress_id, ClipState::Exporting { rendered, total })
            })
            .await;
            let outcome = match encoded {
                Ok(events) => {
                    let events = Arc::new(events);
                    registry.store(&id, events.clone());
                    play_once(&relays.publish, namespace, &events, &id, &registry).await
                }
                Err(error) => Err(error),
            };
            finish(&registry, &id, &label, outcome);
        });
        Self { _handle: handle }
    }
}

/// Plays an exported clip again under the same namespace.
pub(crate) struct ClipReplayTask {
    _handle: JoinHandle<()>,
}

impl ClipReplayTask {
    /// `None` when the clip is unknown, not encoded or still playing.
    pub(crate) fn run(id: String, target: MoqtTarget, registry: ClipRegistry) -> Option<Self> {
        let (namespace, events) = registry.replayable(&id)?;
        registry.set(&id, ClipState::Ready);
        let handle = tokio::spawn(async move {
            let label = namespace.join("/");
            tracing::info!(track_namespace = %label, "clip replay started");
            let outcome = play_once(&target, namespace, &events, &id, &registry).await;
            finish(&registry, &id, &label, outcome);
        });
        Some(Self { _handle: handle })
    }
}

async fn play_once(
    target: &MoqtTarget,
    namespace: Vec<String>,
    events: &[MediaEvent],
    id: &str,
    registry: &ClipRegistry,
) -> anyhow::Result<()> {
    registry.set(id, ClipState::Ready);
    play(target, namespace, events, || {
        registry.set(id, ClipState::Playing)
    })
    .await
}

fn finish(registry: &ClipRegistry, id: &str, label: &str, outcome: anyhow::Result<()>) {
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

    fn registry() -> ClipRegistry {
        ClipRegistry::new(vec!["anon".to_owned(), "highlights".to_owned()])
    }

    #[test]
    fn numbers_clips_from_one_under_the_namespace() {
        // Arrange
        let registry = registry();

        // Act
        let first = registry.allocate();
        let second = registry.allocate();

        // Assert
        assert_eq!(first.0, "1");
        assert_eq!(second.1, ["anon", "highlights", "2"]);
        assert_eq!(
            registry.state("2"),
            Some(ClipState::Exporting {
                rendered: 0,
                total: 0
            })
        );
    }

    #[test]
    fn registers_an_id_once_and_numbers_past_it() {
        // Arrange
        let registry = registry();
        let job = registry.insert("1");

        // Act
        let again = registry.insert("1");
        let numbered = registry.allocate();

        // Assert
        assert_eq!(
            job,
            Some(vec!["anon".into(), "highlights".into(), "1".into()])
        );
        assert_eq!(again, None);
        assert_eq!(numbered.0, "2");
    }

    #[test]
    fn replays_only_an_encoded_clip_that_is_not_playing() {
        // Arrange
        let registry = registry();
        let (id, _) = registry.allocate();
        let before_encoding = registry.replayable(&id).is_some();
        registry.store(&id, Arc::new(Vec::new()));
        registry.set(&id, ClipState::Playing);
        let while_playing = registry.replayable(&id).is_some();

        // Act
        registry.set(&id, ClipState::Done);

        // Assert
        assert!(!before_encoding && !while_playing);
        assert!(registry.replayable(&id).is_some());
    }

    #[test]
    fn tells_a_watcher_each_new_state() {
        // Arrange
        let registry = registry();
        let (id, _) = registry.allocate();
        let mut watcher = registry.watch(&id).unwrap();
        watcher.mark_unchanged();

        // Act
        registry.set(&id, ClipState::Ready);

        // Assert
        assert!(watcher.has_changed().unwrap());
        assert_eq!(*watcher.borrow_and_update(), ClipState::Ready);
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
