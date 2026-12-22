use std::time::Duration;

use anyhow::Context;
use http_server::query_params;
use hyper::body::Bytes;
use reqwest::{StatusCode, Url};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const RANGE_PARAMETERS: [&str; 3] = ["from", "to", "points"];

pub(crate) enum UsageAnswer {
    Usage(Bytes),
    InvalidRange,
}

pub(crate) struct ObservabilityClient {
    http: reqwest::Client,
    usage_url: Url,
    demo_usage_url: Url,
}

impl ObservabilityClient {
    pub(crate) fn new(base_url: &str) -> anyhow::Result<Self> {
        let base_url = Url::parse(base_url).context("CONSOLE_OBSERVABILITY_URL is not a URL")?;
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            usage_url: base_url.join("/api/usage")?,
            demo_usage_url: base_url.join("/api/demo-usage")?,
        })
    }

    pub(crate) async fn usage(
        &self,
        token: &str,
        query: Option<&str>,
    ) -> anyhow::Result<UsageAnswer> {
        self.read(self.usage_url.clone(), token, query).await
    }

    pub(crate) async fn demo_usage(
        &self,
        token: &str,
        query: Option<&str>,
    ) -> anyhow::Result<UsageAnswer> {
        self.read(self.demo_usage_url.clone(), token, query).await
    }

    async fn read(
        &self,
        mut url: Url,
        token: &str,
        query: Option<&str>,
    ) -> anyhow::Result<UsageAnswer> {
        let given = query_params(query);
        url.query_pairs_mut().extend_pairs(
            RANGE_PARAMETERS
                .iter()
                .filter_map(|name| Some((*name, given.get(*name)?))),
        );
        let response = self
            .http
            .get(url)
            .headers(telemetry_otlp::current_trace_headers())
            .bearer_auth(token)
            .send()
            .await
            .context("the observability server is unreachable")?;
        match response.status() {
            StatusCode::OK => Ok(UsageAnswer::Usage(response.bytes().await?)),
            StatusCode::BAD_REQUEST => Ok(UsageAnswer::InvalidRange),
            status => anyhow::bail!("the observability server answered {status}"),
        }
    }
}
