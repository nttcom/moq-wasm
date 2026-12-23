use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use telemetry::client_report::{
    AudioPublisherStatValues, PlayerStatValues, PlayerStats, PublisherStats,
};
use telemetry_report::{now_ms, token_of};

use super::{SessionScope, Telemetry, report_batches::ReportBatches};
use crate::Session;

type PlayerSample = Arc<dyn Fn() -> PlayerStatValues + Send + Sync>;
type PublisherSample = Arc<dyn Fn() -> AudioPublisherStatValues + Send + Sync>;

#[derive(Clone)]
enum Registration {
    Player {
        scope: SessionScope,
        track_namespace: String,
        media_source: String,
        sample: PlayerSample,
    },
    Publisher {
        scope: SessionScope,
        track_namespace: String,
        media_source: String,
        sample: PublisherSample,
    },
}

#[derive(Default)]
struct Registrations {
    next_id: u64,
    entries: BTreeMap<u64, Registration>,
}

/// The stats closures of one `Telemetry`, keyed by registration id.
#[derive(Default)]
pub(super) struct StatsRegistry(Mutex<Registrations>);

impl StatsRegistry {
    fn register(self: &Arc<Self>, registration: Registration) -> StatsReport {
        let mut registrations = self.0.lock().unwrap();
        let id = registrations.next_id;
        registrations.next_id += 1;
        registrations.entries.insert(id, registration);
        StatsReport {
            registry: self.clone(),
            id,
        }
    }

    fn unregister(&self, id: u64) {
        // Dropped after the lock is released: the closure may own a `StatsReport`.
        let _registration = {
            let mut registrations = self.0.lock().unwrap();
            registrations.entries.remove(&id)
        };
    }

    /// Samples every registration once; the lock is released before any
    /// closure runs, since a closure may drop its `StatsReport`. A panicking
    /// closure is logged and its registration removed.
    pub(super) fn sample(&self, batches: &ReportBatches) {
        let registrations: Vec<_> = {
            let registrations = self.0.lock().unwrap();
            registrations
                .entries
                .iter()
                .map(|(&id, registration)| (id, registration.clone()))
                .collect()
        };
        let time_ms = now_ms();
        for (id, registration) in registrations {
            match registration {
                Registration::Player {
                    scope,
                    track_namespace,
                    media_source,
                    sample,
                } => {
                    let Some(values) =
                        self.sample_or_unregister(id, &track_namespace, &media_source, || sample())
                    else {
                        continue;
                    };
                    batches.push_stats(
                        token_of(Some(scope.id())),
                        PlayerStats {
                            time_ms,
                            track_namespace: Some(track_namespace),
                            media_source: Some(media_source),
                            values,
                        },
                    );
                }
                Registration::Publisher {
                    scope,
                    track_namespace,
                    media_source,
                    sample,
                } => {
                    let Some(audio) =
                        self.sample_or_unregister(id, &track_namespace, &media_source, || sample())
                    else {
                        continue;
                    };
                    batches.push_publisher_stats(
                        token_of(Some(scope.id())),
                        PublisherStats {
                            time_ms,
                            track_namespace: Some(track_namespace),
                            media_source: Some(media_source),
                            audio: Some(audio),
                            video: None,
                        },
                    );
                }
            }
        }
    }

    fn sample_or_unregister<T>(
        &self,
        id: u64,
        track_namespace: &str,
        media_source: &str,
        sample: impl FnOnce() -> T,
    ) -> Option<T> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(sample)) {
            Ok(values) => Some(values),
            Err(_) => {
                tracing::warn!(
                    track_namespace = %track_namespace,
                    media_source = %media_source,
                    "stats sample closure panicked"
                );
                self.unregister(id);
                None
            }
        }
    }
}

/// Keeps a stats registration active; dropping it stops the samples.
#[must_use]
pub struct StatsReport {
    registry: Arc<StatsRegistry>,
    id: u64,
}

impl Drop for StatsReport {
    fn drop(&mut self) {
        self.registry.unregister(self.id);
    }
}

impl Telemetry {
    /// Calls `sample` at each report (every 10 s and on [`Telemetry::flush`])
    /// and posts its values as player stats under `session`'s latest token,
    /// with `track_namespace` joined by `/` and `media_source`. Dropping the
    /// returned [`StatsReport`] stops it. If `sample` panics, a `WARN` is
    /// logged and the registration is removed.
    pub fn report_player_stats(
        &self,
        session: &Session,
        track_namespace: &[String],
        media_source: &str,
        sample: impl Fn() -> PlayerStatValues + Send + Sync + 'static,
    ) -> StatsReport {
        self.stats.register(Registration::Player {
            scope: session.telemetry_scope(),
            track_namespace: track_namespace.join("/"),
            media_source: media_source.to_string(),
            sample: Arc::new(sample),
        })
    }

    /// Calls `sample` at each report (every 10 s and on [`Telemetry::flush`])
    /// and posts its values as audio publisher stats under `session`'s latest
    /// token, with `track_namespace` joined by `/` and `media_source`.
    /// Dropping the returned [`StatsReport`] stops it. If `sample` panics, a
    /// `WARN` is logged and the registration is removed.
    pub fn report_publisher_stats(
        &self,
        session: &Session,
        track_namespace: &[String],
        media_source: &str,
        sample: impl Fn() -> AudioPublisherStatValues + Send + Sync + 'static,
    ) -> StatsReport {
        self.stats.register(Registration::Publisher {
            scope: session.telemetry_scope(),
            track_namespace: track_namespace.join("/"),
            media_source: media_source.to_string(),
            sample: Arc::new(sample),
        })
    }
}
