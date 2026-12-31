use std::sync::Mutex;

use anyhow::Context;

use crate::{
    app::{Apps, Skipped},
    store::{Generation, RegistryStore},
};

/// The registry of a service that only reads it. Its load leaves out what breaks a rule, so that
/// one bad row does not stop the service; it cannot write, which would delete what was left out.
pub struct RegistryReader {
    store: RegistryStore,
    /// The generation whose left out parts were last logged.
    reported: Mutex<Option<Generation>>,
}

impl RegistryReader {
    pub fn new(store: RegistryStore) -> Self {
        Self {
            store,
            reported: Mutex::default(),
        }
    }

    /// Logs each part left out at ERROR, once per stored version. Fails when the registry cannot
    /// be read or is not a JSON array, when no app is left of an array that had some, and when
    /// nothing is left out but an object repeats a field.
    pub async fn load(&self) -> anyhow::Result<Apps> {
        let loaded = self.store.read().await?;
        let loaded = loaded.with_context(|| self.store.missing())?;
        let (apps, skipped) = Apps::parse_skipping_invalid(&loaded.text)?;
        let previous = self
            .reported
            .lock()
            .expect("no holder of reported panics")
            .replace(loaded.generation.clone());
        if previous != Some(loaded.generation) {
            for Skipped {
                app_id,
                part,
                reason,
            } in skipped
            {
                tracing::error!(
                    app_id,
                    registry_part = part,
                    error = %reason,
                    "registry entry left out"
                );
            }
        }
        Ok(apps)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use telemetry_otlp::testing::CapturedLogs;

    use super::*;
    use crate::test_support::{FakeRegistry, app};

    fn registry_with_a_bad_row() -> serde_json::Value {
        json!([
            { "appId": "good", "secret": "good-secret", "isRelay": false },
            { "appId": "bad", "secret": "", "isRelay": false },
            { "appId": "keyed", "secret": "keyed-secret", "isRelay": false,
              "streamKeys": [{ "keyId": "sk_0123456789abcdef0123456789abcdef",
                               "secret": "too-short", "namespace": "live", "createdAt": 1 }] },
        ])
    }

    #[tokio::test]
    async fn update_refuses_a_registry_with_a_bad_row_that_a_reader_loads() {
        // Arrange
        let registry = FakeRegistry::run();
        registry.put(&registry_with_a_bad_row()).await;
        let store = registry.store();

        // Act
        let readable = RegistryReader::new(registry.store()).load().await.unwrap();
        let outcome = store
            .update(|apps| {
                apps.push(app("new", None));
                Ok(())
            })
            .await;

        // Assert
        assert_eq!(readable.len(), 2);
        assert!(outcome.is_err());
        assert!(store.load().await.is_err());
        assert_eq!(registry.body().await, registry_with_a_bad_row());
    }

    #[tokio::test]
    async fn a_left_out_part_is_logged_once_per_stored_version() {
        // Arrange
        let registry = FakeRegistry::run();
        registry.put(&registry_with_a_bad_row()).await;
        let reader = RegistryReader::new(registry.store());
        let (logs, _guard) = CapturedLogs::start();

        // Act
        reader.load().await.unwrap();
        reader.load().await.unwrap();
        let first = logs.text();
        let mut rows = registry_with_a_bad_row();
        rows[0]["name"] = json!("renamed");
        registry.put(&rows).await;
        reader.load().await.unwrap();

        // Assert
        let lines: Vec<&str> = first.lines().collect();
        assert_eq!(lines.len(), 2, "{first}");
        assert!(lines[0].contains("ERROR"), "{first}");
        assert!(lines[0].contains("app_id=\"bad\""), "{first}");
        assert!(lines[1].contains("app_id=\"keyed\""), "{first}");
        assert!(lines[1].contains("registry_part=\"stream_key\""), "{first}");
        assert!(!first.contains("too-short"), "{first}");
        assert_eq!(logs.text().lines().count(), 4);
    }
}
