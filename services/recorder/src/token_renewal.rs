use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use auth_token::renew_temporary_app_token;

use crate::bot_dispatcher_client::BotDispatcherClient;

/// Where the next token comes from, asked by `moqt::TokenKeeper` shortly
/// before the current one expires.
#[derive(Clone)]
pub(crate) enum TokenRenewal {
    /// Whatever the file holds.
    File(PathBuf),
    /// A temporary app's token, renewed by `POST /tokens/refresh` on the
    /// temporary-apps service at this URL.
    Issuer(String),
    /// The token `bot-dispatcher` signs for the recording it started.
    BotDispatcher(Arc<BotDispatcherClient>),
}

impl TokenRenewal {
    pub(crate) async fn next(&self, current: String) -> Result<String> {
        match self {
            Self::File(path) => read_token_file(path).await,
            Self::Issuer(url) => renew_temporary_app_token(url, &current).await,
            Self::BotDispatcher(dispatcher) => {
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
