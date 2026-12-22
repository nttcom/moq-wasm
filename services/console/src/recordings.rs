use std::time::Duration;

use anyhow::Context;
use hyper::body::Bytes;
use reqwest::{StatusCode, Url};
use serde::Deserialize;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);
const REPLAY_HEADERS_TIMEOUT: Duration = Duration::from_secs(60);
const REPLAY_TOTAL_TIMEOUT: Duration = Duration::from_secs(240);

pub(crate) struct RecorderClient {
    http: reqwest::Client,
    base_url: Url,
    search_timeout: Duration,
}

#[derive(Deserialize)]
struct FileUrl {
    url: String,
}

#[derive(Deserialize)]
struct RecordingRoom {
    namespace_prefix: String,
}

pub(crate) enum SearchAnswer {
    Results(Bytes),
    InvalidQuery,
    Unavailable,
}

pub(crate) enum PublishAnswer {
    Stream(reqwest::Response),
    NotFound,
    NotReplayable,
    Busy,
}

impl RecorderClient {
    pub(crate) fn new(base_url: &str) -> anyhow::Result<Self> {
        Self::with_timeouts(base_url, REQUEST_TIMEOUT, SEARCH_TIMEOUT)
    }

    fn with_timeouts(
        base_url: &str,
        request_timeout: Duration,
        search_timeout: Duration,
    ) -> anyhow::Result<Self> {
        let base_url = Url::parse(base_url).context("CONSOLE_RECORDER_URL is not a URL")?;
        anyhow::ensure!(
            !base_url.cannot_be_a_base(),
            "CONSOLE_RECORDER_URL is not an http(s) URL"
        );
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(request_timeout)
                .build()?,
            base_url,
            search_timeout,
        })
    }

    pub(crate) async fn recordings(&self, token: &str, app_id: &str) -> anyhow::Result<Bytes> {
        let response = self
            .get(self.url(&["apps", app_id, "recordings"]), token)
            .await?;
        match response.status() {
            StatusCode::OK => Ok(response.bytes().await?),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    pub(crate) async fn file_url(
        &self,
        token: &str,
        app_id: &str,
        id: &str,
        name: &str,
    ) -> anyhow::Result<Option<Url>> {
        let mut url = self.url(&["apps", app_id, "recordings", id, "file"]);
        url.query_pairs_mut().append_pair("name", name);
        let response = self.get(url, token).await?;
        match response.status() {
            StatusCode::OK => {
                let answer: FileUrl = response.json().await?;
                Ok(Some(
                    Url::parse(&answer.url).context("the recorder answered no URL")?,
                ))
            }
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Ok(None),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    pub(crate) async fn transcript(
        &self,
        token: &str,
        app_id: &str,
        id: &str,
    ) -> anyhow::Result<Option<Bytes>> {
        let response = self
            .get(
                self.url(&["apps", app_id, "recordings", id, "transcript"]),
                token,
            )
            .await?;
        match response.status() {
            StatusCode::OK => Ok(Some(response.bytes().await?)),
            StatusCode::NOT_FOUND => Ok(None),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    pub(crate) async fn frame(
        &self,
        token: &str,
        app_id: &str,
        id: &str,
        name: &str,
    ) -> anyhow::Result<Option<Bytes>> {
        let response = self
            .get(
                self.url(&["apps", app_id, "recordings", id, "frames", name]),
                token,
            )
            .await?;
        match response.status() {
            StatusCode::OK => Ok(Some(response.bytes().await?)),
            StatusCode::NOT_FOUND => Ok(None),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    pub(crate) async fn search(
        &self,
        token: &str,
        app_id: &str,
        q: &str,
    ) -> anyhow::Result<SearchAnswer> {
        let mut url = self.url(&["apps", app_id, "search"]);
        url.query_pairs_mut().append_pair("q", q);
        let response = self
            .send(self.http.get(url).timeout(self.search_timeout), token)
            .await?;
        match response.status() {
            StatusCode::OK => Ok(SearchAnswer::Results(response.bytes().await?)),
            StatusCode::BAD_REQUEST => Ok(SearchAnswer::InvalidQuery),
            StatusCode::SERVICE_UNAVAILABLE => Ok(SearchAnswer::Unavailable),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    pub(crate) async fn warm_up_search(&self, token: &str, app_id: &str) -> anyhow::Result<()> {
        let url = self.url(&["apps", app_id, "search", "warm-up"]);
        let response = self
            .send(self.http.post(url).timeout(self.search_timeout), token)
            .await?;
        match response.status() {
            StatusCode::NO_CONTENT => Ok(()),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    /// The full namespace of the recorded room, starting with the app ID.
    pub(crate) async fn room(
        &self,
        token: &str,
        app_id: &str,
        id: &str,
    ) -> anyhow::Result<Option<String>> {
        let response = self
            .get(self.url(&["apps", app_id, "recordings", id]), token)
            .await?;
        match response.status() {
            StatusCode::OK => Ok(Some(
                response.json::<RecordingRoom>().await?.namespace_prefix,
            )),
            StatusCode::NOT_FOUND => Ok(None),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    pub(crate) async fn publish(
        &self,
        token: &str,
        app_id: &str,
        id: &str,
    ) -> anyhow::Result<PublishAnswer> {
        let request = self
            .http
            .post(self.url(&["apps", app_id, "recordings", id, "publish"]))
            .timeout(REPLAY_TOTAL_TIMEOUT);
        let response = tokio::time::timeout(REPLAY_HEADERS_TIMEOUT, self.send(request, token))
            .await
            .context("the recorder did not answer in time")??;
        match response.status() {
            StatusCode::OK => Ok(PublishAnswer::Stream(response)),
            StatusCode::NOT_FOUND => Ok(PublishAnswer::NotFound),
            StatusCode::CONFLICT => Ok(PublishAnswer::NotReplayable),
            StatusCode::SERVICE_UNAVAILABLE => Ok(PublishAnswer::Busy),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    async fn get(&self, url: Url, token: &str) -> anyhow::Result<reqwest::Response> {
        self.send(self.http.get(url), token).await
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        token: &str,
    ) -> anyhow::Result<reqwest::Response> {
        request
            .headers(telemetry_otlp::current_trace_headers())
            .bearer_auth(token)
            .send()
            .await
            .context("the recorder is unreachable")
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .expect("checked in new")
            .pop_if_empty()
            .extend(segments);
        url
    }
}

#[cfg(test)]
mod tests {
    use http_server::{HttpServer, raw_json_response};
    use hyper::body::Bytes;
    use tokio::net::TcpListener;

    use super::*;

    async fn delayed_recorder(delay: Duration) -> (String, HttpServer) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = HttpServer::run(listener, move |request, _peer| async move {
            tokio::time::sleep(delay).await;
            if request.uri().path().ends_with("/warm-up") {
                raw_json_response(StatusCode::NO_CONTENT, Bytes::new())
            } else {
                raw_json_response(StatusCode::OK, Bytes::from_static(br#"{"recordings":[]}"#))
            }
        });
        (url, server)
    }

    #[tokio::test]
    async fn search_and_warm_up_wait_past_the_normal_timeout_that_other_calls_keep() {
        // Arrange: the recorder answers after 300 ms, past the 100 ms normal timeout
        let (url, _server) = delayed_recorder(Duration::from_millis(300)).await;
        let client =
            RecorderClient::with_timeouts(&url, Duration::from_millis(100), Duration::from_secs(2))
                .unwrap();

        // Act
        let search = client.search("token", "app-1", "hello").await;
        let warm_up = client.warm_up_search("token", "app-1").await;
        let recordings = client.recordings("token", "app-1").await;

        // Assert
        assert!(matches!(search, Ok(SearchAnswer::Results(_))));
        assert!(warm_up.is_ok());
        assert!(recordings.is_err());
    }
}
