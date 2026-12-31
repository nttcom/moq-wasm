use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use app_registry::{Apps, RegistryReader};
use tokio::time::{Instant, timeout};

/// Longer than the store's own request timeout (2 s), and short enough to answer a rejected token
/// within the 3 s `auth_token::VtsClient` waits.
const REFRESH_TIMEOUT: Duration = Duration::from_millis(2500);

pub struct Registry {
    reader: RegistryReader,
    apps: Mutex<Arc<Apps>>,
    /// When the last read started; held during a read so that reads never overlap.
    last_read_started: tokio::sync::Mutex<Instant>,
}

impl Registry {
    pub async fn load(reader: RegistryReader) -> anyhow::Result<Self> {
        let started = Instant::now();
        let apps = reader.load().await?;
        tracing::info!(app_count = apps.len(), "registry loaded");
        Ok(Self {
            reader,
            apps: Mutex::new(Arc::new(apps)),
            last_read_started: tokio::sync::Mutex::new(started),
        })
    }

    pub(crate) fn apps(&self) -> Arc<Apps> {
        self.lock_apps().clone()
    }

    /// Returns the apps from a read that started after this call, or the last loaded ones when it
    /// fails or takes longer than `REFRESH_TIMEOUT`.
    pub(crate) async fn refresh(self: &Arc<Self>) -> Arc<Apps> {
        if let Err(error) = self.wait_for_read().await {
            tracing::warn!(
                error = format!("{error:#}"),
                "registry read failed; verifying with the last loaded registry"
            );
        }
        self.apps()
    }

    /// The read is a task of its own, so that it ends even when its caller gives up. Otherwise
    /// callers that spent their time waiting would each start a read and cancel it.
    async fn wait_for_read(self: &Arc<Self>) -> anyhow::Result<()> {
        let read = tokio::spawn(self.clone().read(Instant::now()));
        timeout(REFRESH_TIMEOUT, read).await??
    }

    /// Callers that waited share a read that started after they asked, so many bad tokens cause at
    /// most one read at a time, not one each.
    async fn read(self: Arc<Self>, asked_at: Instant) -> anyhow::Result<()> {
        let mut last_read_started = self.last_read_started.lock().await;
        if *last_read_started <= asked_at {
            *last_read_started = Instant::now();
            *self.lock_apps() = Arc::new(self.reader.load().await?);
        }
        Ok(())
    }

    fn lock_apps(&self) -> MutexGuard<'_, Arc<Apps>> {
        self.apps
            .lock()
            .expect("no holder of apps panics while holding it")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::ready,
        pin::{Pin, pin},
    };

    use serde_json::json;

    use super::*;
    use app_registry::testing::TemporaryRegistryFile;

    fn write_app(file: &TemporaryRegistryFile, secret: &str) {
        file.write(&json!([{ "appId": "a", "secret": secret, "isRelay": false }]).to_string());
    }

    async fn load_app_with_old_secret() -> (TemporaryRegistryFile, Arc<Registry>) {
        let file = TemporaryRegistryFile::new();
        write_app(&file, "old");
        let registry = Arc::new(Registry::load(file.reader()).await.unwrap());
        (file, registry)
    }

    async fn poll_once(refresh: Pin<&mut impl Future>) {
        tokio::select! {
            biased;
            _ = refresh => panic!("refresh did not wait"),
            () = ready(()) => {}
        }
    }

    /// Calls `refresh` while another read holds the lock, then ends that read as one that
    /// started at `other_read_started()`, after the file changed.
    async fn refresh_behind_another_read(
        other_read_started: impl FnOnce(Instant) -> Instant,
    ) -> String {
        let (file, registry) = load_app_with_old_secret().await;
        let mut last_read_started = registry.last_read_started.lock().await;
        let mut refresh = pin!(registry.refresh());
        poll_once(refresh.as_mut()).await;
        tokio::time::advance(Duration::from_millis(1)).await;
        write_app(&file, "new");
        *last_read_started = other_read_started(*last_read_started);
        drop(last_read_started);
        refresh.await.get("a").unwrap().secret.clone()
    }

    #[tokio::test]
    async fn refresh_reads_the_changed_registry() {
        // Arrange
        let (file, registry) = load_app_with_old_secret().await;

        // Act
        write_app(&file, "new");

        // Assert
        assert_eq!(registry.refresh().await.get("a").unwrap().secret, "new");
        assert_eq!(registry.apps().get("a").unwrap().secret, "new");
    }

    #[tokio::test]
    async fn refresh_keeps_the_last_loaded_registry_when_reading_fails() {
        // Arrange
        let (file, registry) = load_app_with_old_secret().await;

        // Act
        file.write("not a registry");

        // Assert
        assert_eq!(registry.refresh().await.get("a").unwrap().secret, "old");
    }

    #[tokio::test]
    async fn refresh_keeps_the_last_loaded_registry_when_no_app_can_be_read() {
        // Arrange
        let (file, registry) = load_app_with_old_secret().await;

        // Act: a projects document takes the registry's place
        file.put(&json!([{ "projectId": "p", "name": "team", "members": [] }]));

        // Assert
        assert_eq!(registry.refresh().await.get("a").unwrap().secret, "old");
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_answers_within_the_callers_time_limit_when_a_read_hangs() {
        // Arrange
        let (_file, registry) = load_app_with_old_secret().await;
        let _hanging_read = registry.last_read_started.lock().await;
        let asked_at = Instant::now();

        // Act
        let apps = registry.refresh().await;

        // Assert
        assert_eq!(apps.get("a").unwrap().secret, "old");
        assert!(asked_at.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn refresh_finishes_its_read_after_its_caller_gave_up() {
        // Arrange
        let (file, registry) = load_app_with_old_secret().await;
        let other_read = registry.last_read_started.lock().await;
        let mut refresh = Box::pin(registry.refresh());
        poll_once(refresh.as_mut()).await;
        tokio::task::yield_now().await;
        write_app(&file, "new");

        // Act
        drop(refresh);
        drop(other_read);

        // Assert: the lock is free again once the read has ended
        let _ = registry.last_read_started.lock().await;
        assert_eq!(registry.apps().get("a").unwrap().secret, "new");
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_shares_a_read_that_started_after_it_was_asked() {
        // Act
        let secret = refresh_behind_another_read(|_| Instant::now()).await;

        // Assert: the file is not read again
        assert_eq!(secret, "old");
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_reads_again_after_a_read_that_started_before_it_was_asked() {
        // Act
        let secret = refresh_behind_another_read(|earlier| earlier).await;

        // Assert
        assert_eq!(secret, "new");
    }
}
