use std::{sync::Mutex, time::Duration};

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde_json::{Value, json};
use telemetry_otlp::non_empty_env;

const BOT_KEY_ENV: &str = "BOT_DISPATCHER_BOT_KEY";
const BOT_BINDING_KEY_ENV: &str = "BOT_DISPATCHER_BOT_BINDING_KEY";
const BOT_BINDING_KEY_HEADER: &str = "x-bot-binding-key";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BotState {
    Running,
    Stopping,
    Finished,
    Failed,
}

impl BotState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Finished => "finished",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BotToken {
    Issued(Option<String>),
    Ended,
}

pub(crate) struct BotDispatcherClient {
    http: reqwest::Client,
    url: String,
    bot_type: String,
    id: String,
    key: Option<String>,
    binding_key: Option<String>,
    output: Mutex<Option<String>>,
}

impl BotDispatcherClient {
    pub(crate) fn from_env(url: String, bot_type: String, id: String) -> Self {
        Self::new(
            url,
            bot_type,
            id,
            non_empty_env(BOT_KEY_ENV),
            non_empty_env(BOT_BINDING_KEY_ENV),
        )
    }

    pub(crate) fn new(
        url: String,
        bot_type: String,
        id: String,
        key: Option<String>,
        binding_key: Option<String>,
    ) -> Self {
        Self {
            http: reqwest::Client::new(),
            url: url.trim_end_matches('/').to_string(),
            bot_type,
            id,
            key,
            binding_key,
            output: Mutex::new(None),
        }
    }

    pub(crate) fn bot_type(&self) -> &str {
        &self.bot_type
    }

    pub(crate) async fn token(&self) -> Result<BotToken> {
        let (status, body) = self.post("token", None).await?;
        if status == StatusCode::GONE {
            return Ok(BotToken::Ended);
        }
        if !status.is_success() {
            bail!("bot-dispatcher answered {status}: {}", body["error"]);
        }
        match &body["token"] {
            Value::String(token) => Ok(BotToken::Issued(Some(token.clone()))),
            Value::Null => Ok(BotToken::Issued(None)),
            _ => bail!("bot-dispatcher answered without a token"),
        }
    }

    pub(crate) fn set_recording_id(&self, recording_id: &str) {
        *self.output.lock().unwrap() = Some(recording_id.to_string());
    }

    pub(crate) fn clear_recording_id(&self) {
        *self.output.lock().unwrap() = None;
    }

    async fn heartbeat(&self, state: BotState, error: Option<&str>) -> Result<bool> {
        let recording_id = self.output.lock().unwrap().clone();
        let mut body = json!({ "state": state.as_str(), "error": error });
        if let Some(recording_id) = recording_id {
            body["output"] = json!({ "recording_id": recording_id });
        }
        let (status, body) = self.post("heartbeat", Some(body)).await?;
        if status == StatusCode::GONE {
            return Ok(true);
        }
        if !status.is_success() {
            bail!("bot-dispatcher answered {status}: {}", body["error"]);
        }
        Ok(body["stop"].as_bool().unwrap_or(false))
    }

    /// `heartbeat` that logs a failure instead of returning it: whether
    /// bot-dispatcher asked the bot to stop, `false` when the report failed.
    pub(crate) async fn report(&self, state: BotState, error: Option<&str>) -> bool {
        match self.heartbeat(state, error).await {
            Ok(stop) => stop,
            Err(report_error) => {
                tracing::warn!(
                    error = format!("{report_error:#}"),
                    bot_state = ?state,
                    bot_id = %self.id,
                    "cannot report to bot-dispatcher"
                );
                false
            }
        }
    }

    async fn post(&self, call: &str, body: Option<Value>) -> Result<(StatusCode, Value)> {
        let bearer = match &self.key {
            Some(key) => key.clone(),
            None => google_cloud::identity_token(&self.http, &self.url)
                .await
                .context("cannot get an ID token from the metadata server")?,
        };
        let url = format!("{}/bots/{}/{}/{call}", self.url, self.bot_type, self.id);
        let mut request = self
            .http
            .post(&url)
            .timeout(REQUEST_TIMEOUT)
            .headers(telemetry_otlp::current_trace_headers())
            .bearer_auth(bearer);
        if let Some(binding_key) = &self.binding_key {
            request = request.header(BOT_BINDING_KEY_HEADER, binding_key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("cannot reach {url}"))?;
        let status = response.status();
        Ok((status, response.json().await.unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        FakeBotDispatcherOptions, fake_bot_dispatcher, fake_bot_dispatcher_with,
    };

    #[tokio::test]
    async fn a_bot_presents_its_key_and_stops_once_bot_dispatcher_takes_it_as_ended() {
        // Arrange
        let fake = fake_bot_dispatcher(Some("key"), None).await;
        let (client, calls) = (&fake.client, &fake.calls);

        // Act
        let token = client.token().await.unwrap();
        let stop = client.heartbeat(BotState::Running, None).await.unwrap();

        // Assert
        assert_eq!(token, BotToken::Issued(Some("jwt".to_string())));
        assert!(stop);
        let calls = calls.lock().unwrap();
        let seen: Vec<_> = calls
            .iter()
            .map(|(path, authorization, binding_key, _)| {
                (
                    path.as_str(),
                    authorization.as_str(),
                    binding_key.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("/bots/recorder/b1/token", "Bearer key", None),
                ("/bots/recorder/b1/heartbeat", "Bearer key", None),
            ]
        );
    }

    #[tokio::test]
    async fn a_bot_sends_its_binding_key_header_alongside_the_bearer() {
        // Arrange
        let fake = fake_bot_dispatcher(Some("key"), Some("binding-key")).await;
        let (client, calls) = (&fake.client, &fake.calls);

        // Act
        client.token().await.unwrap();
        client.heartbeat(BotState::Running, None).await.unwrap();

        // Assert
        let calls = calls.lock().unwrap();
        let seen: Vec<_> = calls
            .iter()
            .map(|(path, authorization, binding_key, _)| {
                (
                    path.as_str(),
                    authorization.as_str(),
                    binding_key.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("/bots/recorder/b1/token", "Bearer key", Some("binding-key")),
                (
                    "/bots/recorder/b1/heartbeat",
                    "Bearer key",
                    Some("binding-key")
                ),
            ]
        );
    }

    #[tokio::test]
    async fn heartbeats_report_the_recording_once_it_exists() {
        // Arrange
        let fake = fake_bot_dispatcher(Some("key"), None).await;
        let (client, calls) = (&fake.client, &fake.calls);

        // Act
        client
            .heartbeat(BotState::Failed, Some("early"))
            .await
            .unwrap();
        client.set_recording_id("r1");
        client.heartbeat(BotState::Running, None).await.unwrap();
        client.clear_recording_id();
        client.heartbeat(BotState::Finished, None).await.unwrap();

        // Assert
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0].3, json!({ "state": "failed", "error": "early" }));
        assert_eq!(
            calls[1].3,
            json!({ "state": "running", "error": null, "output": { "recording_id": "r1" } })
        );
        assert_eq!(calls[2].3, json!({ "state": "finished", "error": null }));
    }

    #[tokio::test]
    async fn a_cancelled_bot_learns_that_its_token_call_ended() {
        // Arrange
        let fake = fake_bot_dispatcher_with(
            Some("key"),
            None,
            FakeBotDispatcherOptions {
                token_ended: true,
                ..Default::default()
            },
        )
        .await;

        // Act
        let token = fake.client.token().await.unwrap();

        // Assert
        assert_eq!(token, BotToken::Ended);
    }
}
