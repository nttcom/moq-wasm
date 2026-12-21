use std::time::Duration;

use anyhow::Context;
use hyper::body::Bytes;
use reqwest::{StatusCode, Url};
use serde::Deserialize;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct RecorderClient {
    http: reqwest::Client,
    base_url: Url,
}

#[derive(Deserialize)]
struct FileUrl {
    url: String,
}

pub(crate) enum SearchAnswer {
    Results(Bytes),
    InvalidQuery,
    Unavailable,
}

impl RecorderClient {
    pub(crate) fn new(base_url: &str) -> anyhow::Result<Self> {
        let base_url = Url::parse(base_url).context("CONSOLE_RECORDER_URL is not a URL")?;
        anyhow::ensure!(
            !base_url.cannot_be_a_base(),
            "CONSOLE_RECORDER_URL is not an http(s) URL"
        );
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            base_url,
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
        let response = self.get(url, token).await?;
        match response.status() {
            StatusCode::OK => Ok(SearchAnswer::Results(response.bytes().await?)),
            StatusCode::BAD_REQUEST => Ok(SearchAnswer::InvalidQuery),
            StatusCode::SERVICE_UNAVAILABLE => Ok(SearchAnswer::Unavailable),
            status => anyhow::bail!("the recorder answered {status}"),
        }
    }

    async fn get(&self, url: Url, token: &str) -> anyhow::Result<reqwest::Response> {
        self.http
            .get(url)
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
