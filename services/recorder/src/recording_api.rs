//! The calls `recorder bot` makes to `recorder serve`, which owns a recording
//! and its follow-up jobs.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    retry::{RetryBudget, RetryPolicy, send_with_retry, wait_to_retry},
    store::RecordingKey,
};

/// Above the 10 s each of the three job launches of one finish may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
/// Leaves a minute of the bot Pod's 300 s grace period for its uploads.
const FINISH_DEADLINE: Duration = Duration::from_secs(4 * 60);
const FINISH_RETRY: RetryPolicy = RetryPolicy {
    initial_delay: Duration::from_secs(2),
    max_delay: Duration::from_secs(30),
    max_elapsed: FINISH_DEADLINE,
};
const CREATE_RETRY: RetryPolicy = RetryPolicy {
    max_elapsed: Duration::from_secs(60),
    ..FINISH_RETRY
};
/// An error text this long still fits the API's request body.
const MAX_ERROR_BYTES: usize = 4 * 1024;

/// `POST /bot-recordings`, with the bot's relay token.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CreateRecording {
    /// The bot's `--options` object.
    #[serde(default)]
    pub(crate) options: Value,
    /// Read only by an API without a VTS, which has no token to take the room
    /// from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) namespace_prefix: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CreatedRecording {
    pub(crate) recording_id: String,
    /// Authorizes the finish of this recording only.
    pub(crate) recording_key: String,
}

/// `POST /bot-recordings/{app}/{id}/finish`, with the recording key.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub(crate) enum FinishReport {
    Finished,
    Failed {
        error: String,
    },
    /// Stopped before joining the room, so there is nothing to keep.
    Cancelled,
}

impl FinishReport {
    /// A failure, its text cut to 4 KiB.
    pub(crate) fn failed(error: &str) -> Self {
        Self::Failed {
            error: error[..error.floor_char_boundary(MAX_ERROR_BYTES)].to_string(),
        }
    }
}

pub(crate) struct RecordingApiClient {
    http: reqwest::Client,
    url: String,
    create_retry: RetryPolicy,
    finish_retry: RetryPolicy,
}

impl RecordingApiClient {
    pub(crate) fn new(url: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            url: url.trim_end_matches('/').to_string(),
            create_retry: CREATE_RETRY,
            finish_retry: FINISH_RETRY,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_retry(url: &str, retry: RetryPolicy) -> Self {
        Self {
            create_retry: retry,
            finish_retry: retry,
            ..Self::new(url)
        }
    }

    /// Retries only a connection that never reached the API, for up to a
    /// minute: a second request that did would create a second recording.
    pub(crate) async fn create(
        &self,
        token: Option<&str>,
        request: &CreateRecording,
    ) -> Result<CreatedRecording> {
        let url = format!("{}/bot-recordings", self.url);
        let mut retry = RetryBudget::new(self.create_retry);
        let response = loop {
            let mut post = self.post(&url).json(request);
            if let Some(token) = token {
                post = post.bearer_auth(token);
            }
            match post.send().await {
                Ok(response) => break response,
                Err(error) => {
                    if error.is_connect() && wait_to_retry(&mut retry, "recorder", &error).await {
                        continue;
                    }
                    return Err(error)
                        .with_context(|| format!("cannot reach the recording API at {url}"));
                }
            }
        };
        let status = response.status();
        if status != StatusCode::CREATED {
            let body = response.text().await.unwrap_or_default();
            bail!("the recording API answered {status}: {body}");
        }
        response
            .json()
            .await
            .with_context(|| format!("the recording API answered invalid JSON at {url}"))
    }

    /// Retries connection errors, timeouts, 429 and 5xx for up to 4 minutes.
    pub(crate) async fn finish(
        &self,
        key: &RecordingKey,
        recording_key: &str,
        report: &FinishReport,
    ) -> Result<()> {
        let url = format!(
            "{}/bot-recordings/{}/{}/finish",
            self.url,
            key.app(),
            key.id()
        );
        let sent = send_with_retry(self.finish_retry, busy_or_failing, "recorder", &url, || {
            std::future::ready(Ok(self.post(&url).bearer_auth(recording_key).json(report)))
        });
        tokio::time::timeout(FINISH_DEADLINE, sent)
            .await
            .context("the recording API did not finish the recording in time")??;
        Ok(())
    }

    fn post(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .post(url)
            .timeout(REQUEST_TIMEOUT)
            .headers(telemetry_otlp::current_trace_headers())
    }
}

fn busy_or_failing(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use http_server::{HttpServer, empty_response, error_response};
    use tokio::{io::AsyncReadExt, net::TcpListener};

    use super::*;

    const FAST: RetryPolicy = RetryPolicy {
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
        max_elapsed: Duration::from_secs(60),
    };

    /// Answers `statuses` in order, then 204, and counts the calls.
    async fn answering(statuses: Vec<StatusCode>) -> (String, Arc<Mutex<usize>>, HttpServer) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(0));
        let seen = Arc::clone(&calls);
        let server = HttpServer::run(listener, move |_, _| {
            let status = {
                let mut calls = seen.lock().unwrap();
                *calls += 1;
                statuses.get(*calls - 1).copied()
            };
            async move {
                match status {
                    Some(status) => error_response(status, "not now"),
                    None => empty_response(StatusCode::NO_CONTENT),
                }
            }
        });
        (url, calls, server)
    }

    async fn finish(url: &str) -> Result<()> {
        RecordingApiClient::with_retry(url, FAST)
            .finish(
                &RecordingKey::new("anon", "id").unwrap(),
                "key",
                &FinishReport::Finished,
            )
            .await
    }

    async fn create(url: &str, retry: RetryPolicy) -> Result<CreatedRecording> {
        let request = CreateRecording {
            options: Value::Null,
            namespace_prefix: None,
        };
        RecordingApiClient::with_retry(url, retry)
            .create(None, &request)
            .await
    }

    #[tokio::test]
    async fn a_finish_is_retried_while_the_api_is_busy_or_failing_but_not_once_refused() {
        // Arrange
        let (url, calls, _server) = answering(vec![
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
            StatusCode::UNAUTHORIZED,
        ])
        .await;

        // Act
        let finished = finish(&url).await;

        // Assert
        let error = format!("{:#}", finished.unwrap_err());
        assert!(
            error.starts_with("recorder service answered 401"),
            "{error}"
        );
        assert_eq!(*calls.lock().unwrap(), 5);
    }

    #[tokio::test]
    async fn a_refused_connection_is_retried_until_the_budget_of_create_is_spent() {
        // Arrange: a port nothing listens on
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let budget = Duration::from_millis(200);
        let retry = RetryPolicy {
            initial_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(20),
            max_elapsed: budget,
        };
        let started = std::time::Instant::now();

        // Act
        let created = create(&url, retry).await;

        // Assert
        assert!(created.is_err());
        assert!(started.elapsed() >= budget);
    }

    #[tokio::test]
    async fn a_create_that_reached_the_api_is_not_sent_again() {
        // Arrange: an API that hangs up without answering
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(Mutex::new(0));
        let accepted = Arc::clone(&connections);
        let api = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                *accepted.lock().unwrap() += 1;
                let _ = stream.read(&mut [0; 1024]).await;
            }
        });

        // Act
        let created = create(&url, FAST).await;

        // Assert
        api.abort();
        assert!(created.is_err());
        assert_eq!(*connections.lock().unwrap(), 1);
    }

    #[test]
    fn a_long_error_is_cut_at_a_character_boundary() {
        // Arrange: 4096 bytes fall in the middle of a two-byte character
        let error = format!("a{}", "é".repeat(3000));

        // Act
        let report = FinishReport::failed(&error);

        // Assert
        assert!(matches!(
            report,
            FinishReport::Failed { error: cut } if cut.len() == 4095 && error.starts_with(&cut)
        ));
    }
}
