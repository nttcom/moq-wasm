use std::{sync::Arc, time::Duration};

use tokio::task::JoinHandle;

use crate::registry::Registry;

const REFRESH_INTERVAL: Duration = Duration::from_secs(5);

pub struct RegistryRefreshTask {
    join_handle: JoinHandle<()>,
}

impl RegistryRefreshTask {
    pub fn run(registry: Arc<Registry>) -> Self {
        let join_handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(REFRESH_INTERVAL).await;
                registry.refresh().await;
            }
        });
        Self { join_handle }
    }
}

impl Drop for RegistryRefreshTask {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use app_registry::testing::TemporaryRegistryFile;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn run_picks_up_a_changed_registry() {
        // Arrange
        let file = TemporaryRegistryFile::new();
        file.write("[]");
        let registry = Arc::new(Registry::load(file.reader()).await.unwrap());
        let _task = RegistryRefreshTask::run(registry.clone());

        // Act
        file.write(r#"[{ "appId": "a", "secret": "s", "isRelay": false }]"#);

        // Assert
        tokio::time::timeout(REFRESH_INTERVAL * 3, async {
            while registry.apps().get("a").is_none() {
                tokio::time::sleep(REFRESH_INTERVAL).await;
            }
        })
        .await
        .expect("the changed registry is loaded");
    }
}
