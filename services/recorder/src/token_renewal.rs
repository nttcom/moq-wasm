use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use auth_token::renew_temporary_app_token;

use crate::bot_dispatcher_client::{BotDispatcherClient, BotToken};

#[derive(Clone)]
pub(crate) enum TokenRenewal {
    File(PathBuf),
    Issuer(String),
    BotDispatcher(Arc<BotDispatcherClient>),
}

impl TokenRenewal {
    pub(crate) async fn next(&self, current: String) -> Result<String> {
        match self {
            Self::File(path) => read_token_file(path).await,
            Self::Issuer(url) => renew_temporary_app_token(url, &current).await,
            Self::BotDispatcher(dispatcher) => match dispatcher.token().await? {
                BotToken::Issued(token) => Ok(token.unwrap_or(current)),
                BotToken::Ended => bail!("bot-dispatcher ended the bot"),
            },
        }
    }
}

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
