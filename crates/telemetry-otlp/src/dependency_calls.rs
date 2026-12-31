//! The `dependency.calls` counter: the final result of each call a process
//! makes to something it depends on, a call given up before an answer counting
//! as an error. Its attributes are closed sets, so it never grows with apps or
//! hosts.

use std::sync::OnceLock;

use opentelemetry::{
    KeyValue, global,
    metrics::{Counter, Meter},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dependency {
    /// Token verification.
    Vts,
    /// The relays' route registry.
    Redis,
    /// Another relay, dialed by this one.
    Relay,
    /// Recording uploads.
    ObjectStore,
    /// Starting a Job or a bot.
    JobLauncher,
}

impl Dependency {
    fn name(self) -> &'static str {
        match self {
            Self::Vts => "vts",
            Self::Redis => "redis",
            Self::Relay => "relay",
            Self::ObjectStore => "object_store",
            Self::JobLauncher => "job_launcher",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// The dependency answered no, such as to an invalid token. A dial of
    /// another relay is never counted as this: a refused relay token is an
    /// `Error` there.
    Refused,
    /// Unreachable, timed out or failed, or given up before an answer.
    Error,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Refused => "refused",
            Self::Error => "error",
        }
    }
}

fn counter(meter: &Meter) -> Counter<u64> {
    meter
        .u64_counter("dependency.calls")
        .with_unit("{call}")
        .build()
}

fn add(counter: &Counter<u64>, dependency: Dependency, outcome: Outcome) {
    counter.add(
        1,
        &[
            KeyValue::new("dependency", dependency.name()),
            KeyValue::new("outcome", outcome.name()),
        ],
    );
}

/// Counts one call. Does nothing while OTLP is off; call it only after
/// `init`, since the first call binds the counter to the meter provider of
/// that moment.
pub fn count_dependency_call(dependency: Dependency, outcome: Outcome) {
    #[cfg(any(test, feature = "testing"))]
    crate::testing::record_dependency_call(dependency, outcome);
    static COUNTER: OnceLock<Counter<u64>> = OnceLock::new();
    add(
        COUNTER.get_or_init(|| counter(&global::meter("telemetry-otlp"))),
        dependency,
        outcome,
    );
}

/// Runs `call` and counts it once: by what `outcome` makes of its result, or
/// as `Error` when it is given up, by being dropped, before it returns.
pub async fn counted_dependency_call<T>(
    dependency: Dependency,
    call: impl Future<Output = T>,
    outcome: impl FnOnce(&T) -> Outcome,
) -> T {
    let mut count = CountOnDrop {
        dependency,
        outcome: Outcome::Error,
    };
    let result = call.await;
    count.outcome = outcome(&result);
    result
}

struct CountOnDrop {
    dependency: Dependency,
    outcome: Outcome,
}

impl Drop for CountOnDrop {
    fn drop(&mut self) {
        count_dependency_call(self.dependency, self.outcome);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{pending, ready},
        pin::pin,
        task::{Context, Waker},
    };

    use super::*;
    use crate::testing::{CapturedMetrics, take_dependency_calls};

    #[test]
    fn a_call_is_counted_once_whether_it_returns_or_is_given_up() {
        // Arrange
        let mut context = Context::from_waker(Waker::noop());
        take_dependency_calls();

        // Act: one call returns, another is dropped while waiting
        let returned = pin!(counted_dependency_call(Dependency::Vts, ready(()), |_| {
            Outcome::Refused
        }))
        .poll(&mut context);
        let mut waiting = Box::pin(counted_dependency_call(
            Dependency::Redis,
            pending::<()>(),
            |_| Outcome::Ok,
        ));
        let given_up = waiting.as_mut().poll(&mut context);
        drop(waiting);

        // Assert
        assert!(returned.is_ready());
        assert!(given_up.is_pending());
        assert_eq!(
            take_dependency_calls(),
            [
                (Dependency::Vts, Outcome::Refused),
                (Dependency::Redis, Outcome::Error),
            ]
        );
    }

    #[test]
    fn calls_are_summed_by_dependency_and_outcome() {
        // Arrange
        let metrics = CapturedMetrics::default();
        let calls = counter(&metrics.meter());

        // Act
        add(&calls, Dependency::Vts, Outcome::Refused);
        add(&calls, Dependency::Vts, Outcome::Refused);
        add(&calls, Dependency::ObjectStore, Outcome::Error);

        // Assert
        let attributes = |dependency: &str, outcome: &str| {
            vec![
                format!("dependency={dependency}"),
                format!("outcome={outcome}"),
            ]
        };
        assert_eq!(
            metrics.collect()["dependency.calls"],
            [
                (attributes("object_store", "error"), 1),
                (attributes("vts", "refused"), 2),
            ]
        );
    }
}
