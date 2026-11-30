use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use auth_token::{expires_within, renew_temporary_app_token};

use crate::{bot_dispatcher_client::BotDispatcherClient, state_sync_task::now_ms};

/// A token from `bot-dispatcher` is renewed this long before it expires.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);

/// Where the next token comes from.
#[derive(Clone)]
pub(crate) enum TokenRenewal {
    /// Whatever the file holds, re-read on every poll.
    File(PathBuf),
    /// A temporary app's token, renewed by `POST /tokens/refresh` on the
    /// temporary-apps service at this URL shortly before it expires.
    Issuer(String),
    /// The token `bot-dispatcher` signs for the recording it started, renewed shortly
    /// before it expires.
    BotDispatcher(Arc<BotDispatcherClient>),
}

impl TokenRenewal {
    /// Returns `current` when no renewal is due.
    pub(crate) async fn next(&self, current: String) -> Result<String> {
        match self {
            Self::File(path) => read_token_file(path).await,
            Self::Issuer(url) => renew_temporary_app_token(url, &current).await,
            Self::BotDispatcher(dispatcher) => {
                if !expires_within(&current, REFRESH_MARGIN, now_ms() / 1000) {
                    return Ok(current);
                }
                // A `bot-dispatcher` without authorization signs none, and the relay asks for none.
                Ok(dispatcher.token().await?.unwrap_or(current))
            }
        }
    }
}

/// The file holds one JWT; surrounding whitespace, such as a trailing newline,
/// is ignored.
pub(crate) async fn read_token_file(path: &Path) -> Result<String> {
    let content = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("cannot read the token file {}", path.display()))?;
    let token = content.trim();
    if token.is_empty() {
        bail!("token file {} is empty", path.display());
    }
    Ok(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_file(name: &str, content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("recorder-{name}-{}", std::process::id()));
        std::fs::write(&path, content).unwrap();
        path
    }

    #[tokio::test]
    async fn reads_the_trimmed_token() {
        // Arrange
        let path = token_file("token-trimmed", "  jwt-value\n");

        // Act
        let token = read_token_file(&path).await;

        // Assert
        assert_eq!(token.unwrap(), "jwt-value");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn rejects_an_empty_file() {
        // Arrange
        let path = token_file("token-empty", " \n");

        // Act
        let token = read_token_file(&path).await;

        // Assert
        assert!(token.is_err());
        std::fs::remove_file(path).unwrap();
    }
}
