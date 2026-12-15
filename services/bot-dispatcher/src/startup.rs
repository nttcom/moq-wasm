use std::time::Duration;

use tokio::time::{Instant, sleep};

const NETWORK_WAIT: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// Runs `request` again while it fails to reach its server, for up to 60 s.
///
/// A new Cloud Run instance that sends its traffic through a VPC can start before that network
/// carries packets, so its first requests time out.
pub(crate) async fn retry_while_unreachable<T>(
    mut request: impl AsyncFnMut() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let deadline = Instant::now() + NETWORK_WAIT;
    loop {
        match request().await {
            Err(error) if is_unreachable(&error) && Instant::now() < deadline => {
                tracing::warn!(%error, "server unreachable at startup; retrying");
                sleep(RETRY_DELAY).await;
            }
            result => return result,
        }
    }
}

fn is_unreachable(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .any(|error| error.is_timeout() || error.is_connect())
}

#[cfg(test)]
mod tests {
    use anyhow::bail;
    use tokio::net::TcpListener;

    use super::*;

    async fn unreachable_error() -> anyhow::Error {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        reqwest::get(format!("http://{address}/"))
            .await
            .unwrap_err()
            .into()
    }

    #[tokio::test]
    async fn retries_until_the_server_is_reachable() {
        // Arrange
        let mut attempts = 0;

        // Act
        let result = retry_while_unreachable(async || {
            attempts += 1;
            if attempts < 3 {
                return Err(unreachable_error().await);
            }
            Ok("registry")
        })
        .await;

        // Assert
        assert_eq!(result.unwrap(), "registry");
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn fails_at_once_when_the_server_answers_with_an_error() {
        // Arrange
        let mut attempts = 0;

        // Act
        let result: anyhow::Result<()> = retry_while_unreachable(async || {
            attempts += 1;
            bail!("downloading registry.json failed with 404 Not Found")
        })
        .await;

        // Assert
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn gives_up_when_the_server_stays_unreachable() {
        // Arrange
        let error = unreachable_error().await;
        let mut error = Some(error);
        tokio::time::pause();
        let started = Instant::now();

        // Act
        let result: anyhow::Result<()> = retry_while_unreachable(async || {
            sleep(NETWORK_WAIT).await;
            Err(error.take().expect("no attempt starts after the deadline"))
        })
        .await;

        // Assert
        assert!(result.is_err());
        assert_eq!(started.elapsed(), NETWORK_WAIT);
    }
}
