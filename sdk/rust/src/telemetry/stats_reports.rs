use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex},
};

use telemetry::client_report::{
    AudioPublisherStatValues, PlayerStatValues, PlayerStats, PublisherStats,
};
use telemetry_report::{now_ms, token_of};

use super::{SessionScope, Telemetry, report_batches::ReportBatches};
use crate::Session;

/// Runs one stats closure and queues its values, sampled at `time_ms`, under
/// the registration's scope and names.
type Report = Arc<dyn Fn(&ReportBatches, &Registration, u64) + Send + Sync>;

#[derive(Clone)]
struct Registration {
    scope: SessionScope,
    track_namespace: String,
    media_source: String,
    report: Report,
}

#[derive(Default)]
struct Registrations {
    next_id: u64,
    entries: BTreeMap<u64, Registration>,
}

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
            let report =
                AssertUnwindSafe(|| (registration.report)(batches, &registration, time_ms));
            if catch_unwind(report).is_err() {
                tracing::warn!(
                    track_namespace = %registration.track_namespace,
                    media_source = %registration.media_source,
                    "stats sample closure panicked"
                );
                self.unregister(id);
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
        self.stats.register(Registration {
            scope: session.telemetry_scope(),
            track_namespace: track_namespace.join("/"),
            media_source: media_source.to_string(),
            report: Arc::new(move |batches, registration, time_ms| {
                let stats = PlayerStats {
                    time_ms,
                    track_namespace: Some(registration.track_namespace.clone()),
                    media_source: Some(registration.media_source.clone()),
                    values: sample(),
                };
                batches.push_stats(token_of(Some(registration.scope.id())), stats);
            }),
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
        self.stats.register(Registration {
            scope: session.telemetry_scope(),
            track_namespace: track_namespace.join("/"),
            media_source: media_source.to_string(),
            report: Arc::new(move |batches, registration, time_ms| {
                let stats = PublisherStats {
                    time_ms,
                    track_namespace: Some(registration.track_namespace.clone()),
                    media_source: Some(registration.media_source.clone()),
                    audio: Some(sample()),
                    video: None,
                };
                batches.push_publisher_stats(token_of(Some(registration.scope.id())), stats);
            }),
        })
    }
}
