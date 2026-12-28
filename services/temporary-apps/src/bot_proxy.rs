use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use hyper::{Method, StatusCode, body::Bytes};
use reqwest::Url;
use serde_json::Value;

use crate::rate_limit::RateLimit;

// Must exceed bot-dispatcher's Cloud Run service start timeout (30 s) plus its token and launch steps.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(40);

/// A request path that [`BotProxy::forward`] can send without changing its
/// route.
pub(crate) struct BotPath<'a>(&'a [&'a str]);

impl<'a> BotPath<'a> {
    /// `None` when a segment is empty, `.` or `..`: building the URL drops dot
    /// segments, which would reach another route.
    pub(crate) fn new(segments: &'a [&'a str]) -> Option<Self> {
        let changes_route = segments
            .iter()
            .any(|segment| matches!(*segment, "" | "." | ".."));
        (!changes_route).then_some(Self(segments))
    }
}

pub struct BotProxy {
    client: reqwest::Client,
    bot_dispatcher_url: String,
    types: Vec<String>,
    launch_limit: RateLimit,
}

impl BotProxy {
    pub fn new(bot_dispatcher_url: String, types: Vec<String>, launch_limit: RateLimit) -> Self {
        Self {
            client: reqwest::Client::new(),
            bot_dispatcher_url: bot_dispatcher_url.trim_end_matches('/').to_string(),
            types,
            launch_limit,
        }
    }

    pub(crate) fn allows(&self, bot_type: &str) -> bool {
        self.types.iter().any(|allowed| allowed == bot_type)
    }

    pub(crate) fn allow_launch(&self, client: IpAddr, now: Instant) -> bool {
        self.launch_limit.allow(client, now)
    }

    pub(crate) async fn forward(
        &self,
        method: Method,
        path: BotPath<'_>,
        query: Option<&str>,
        launch_token: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Bytes)> {
        // Built from segments: parsing the request's raw path would read `\` as
        // `/` and resolve `..`.
        let mut url = Url::parse(&self.bot_dispatcher_url)
            .with_context(|| format!("not a URL: {}", self.bot_dispatcher_url))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("not an HTTP URL: {}", self.bot_dispatcher_url))?
            .pop_if_empty()
            .extend(path.0);
        url.set_query(query);
        let mut request = self
            .client
            .request(method, url.clone())
            .timeout(REQUEST_TIMEOUT)
            .headers(telemetry_otlp::current_trace_headers())
            .bearer_auth(launch_token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("cannot reach {url}"))?;
        Ok((response.status(), response.bytes().await?))
    }
}
