use std::time::Duration;

use anyhow::{Context, bail};
use serde::de::DeserializeOwned;

use crate::config::ClickHouseConfig;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct ClickHouse {
    http: reqwest::Client,
    config: ClickHouseConfig,
}

impl ClickHouse {
    pub fn new(config: ClickHouseConfig) -> Self {
        Self {
            http: reqwest::Client::new(),
            config,
        }
    }

    pub fn database(&self) -> &str {
        &self.config.database
    }

    pub async fn execute(&self, sql: &str) -> anyhow::Result<()> {
        self.post(&[], sql.to_string()).await.map(drop)
    }

    pub async fn select<T: DeserializeOwned>(
        &self,
        sql: &str,
        params: &[(&str, String)],
    ) -> anyhow::Result<Vec<T>> {
        // ClickHouse cancels a query whose caller disconnects only when it is read-only.
        let settings = [
            ("readonly", "2"),
            ("max_execution_time", "20"),
            ("cancel_http_readonly_queries_on_client_close", "1"),
        ];
        let params: Vec<(String, &str)> = settings
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .chain(
                params
                    .iter()
                    .map(|(name, value)| (format!("param_{name}"), value.as_str())),
            )
            .collect();
        let body = self
            .post(&params, format!("{sql} FORMAT JSONEachRow"))
            .await?;
        body.lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                serde_json::from_str(line).with_context(|| format!("unexpected row {line}"))
            })
            .collect()
    }

    async fn post(&self, params: &[(String, &str)], body: String) -> anyhow::Result<String> {
        let mut url =
            reqwest::Url::parse(&self.config.url).context("CLICKHOUSE_URL is not a URL")?;
        url.query_pairs_mut()
            .extend_pairs(params)
            .append_pair("output_format_json_quote_64bit_integers", "0");
        let mut request = self.http.post(url).timeout(REQUEST_TIMEOUT).body(body);
        if let Some(user) = &self.config.user {
            request = request.basic_auth(user, self.config.password.as_ref());
        }
        let response = request.send().await.context("ClickHouse is unreachable")?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            bail!("ClickHouse answered {status}: {}", text.trim());
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use http_server::testing::StubServer;
    use hyper::StatusCode;

    use crate::test_support::clickhouse;

    #[tokio::test]
    async fn a_select_is_read_only_time_limited_and_cancelled_with_its_caller() {
        // Arrange
        let store = StubServer::run(StatusCode::OK, "").await;

        // Act
        clickhouse(store.url())
            .select::<serde_json::Value>("SELECT 1", &[])
            .await
            .unwrap();

        // Assert
        let uri = &store.requests()[0].uri;
        for setting in [
            "readonly=2",
            "max_execution_time=20",
            "cancel_http_readonly_queries_on_client_close=1",
        ] {
            assert!(uri.contains(setting), "{setting} is missing from {uri}");
        }
    }
}
