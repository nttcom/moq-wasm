use std::time::Duration;

use anyhow::Context;
use moqt::{client::PublishTrackOptions, publish::Retention};

/// `retention_ms` as `publishTrack` takes it: 60 s when absent, and only the
/// newest object when 0. Fails on a number that is not a duration.
pub(crate) fn retention(retention_ms: Option<f64>) -> anyhow::Result<Retention> {
    Ok(match retention_ms {
        None => PublishTrackOptions::default().retention,
        Some(0.0) => Retention::NewestOnly,
        Some(ms) => Retention::For(
            Duration::try_from_secs_f64(ms / 1000.0)
                .with_context(|| format!("retention {ms} ms is not a duration"))?,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retention_in_milliseconds_is_taken_as_a_duration() {
        // Act / Assert
        assert_eq!(
            retention(Some(1_500.0)).unwrap(),
            Retention::For(Duration::from_millis(1_500))
        );
        assert_eq!(retention(Some(0.0)).unwrap(), Retention::NewestOnly);
    }

    #[test]
    fn a_retention_that_is_not_a_duration_is_refused() {
        for ms in [-1.0, f64::NAN, f64::INFINITY, f64::MAX] {
            // Act
            let refused = retention(Some(ms)).unwrap_err();

            // Assert
            assert_eq!(
                refused.to_string(),
                format!("retention {ms} ms is not a duration")
            );
        }
    }
}
