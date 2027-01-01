use crate::pull::onvif::{
    app_config::Target,
    onvif_profile_list,
    onvif_requests::{self, OnvifRequest},
    onvif_services, ptz_config, soap_client,
};
use anyhow::{Result, anyhow};
use reqwest::Client;

pub(crate) struct OnvifClient {
    client: Client,
    target: Target,
    device_endpoint: String,
    media_endpoint: String,
    ptz_endpoint: String,
    profile_token: String,
    ptz_range: ptz_config::PtzRange,
}

impl OnvifClient {
    fn new(client: Client, target: Target) -> Self {
        let device_endpoint = target.onvif_endpoint();
        Self {
            client,
            target,
            media_endpoint: device_endpoint.clone(),
            ptz_endpoint: device_endpoint.clone(),
            device_endpoint,
            profile_token: String::new(),
            ptz_range: ptz_config::PtzRange::default(),
        }
    }

    pub(crate) async fn initialize(client: Client, target: Target) -> Result<Self> {
        let mut onvif = Self::new(client, target);

        onvif.init_endpoints().await;
        let config_token = onvif.init_profiles().await?;
        onvif.init_ptz(config_token.as_deref()).await;
        Ok(onvif)
    }

    pub(crate) async fn initialize_media(client: Client, target: Target) -> Result<Self> {
        let mut onvif = Self::new(client, target);
        onvif.init_endpoints().await;
        Ok(onvif)
    }

    pub(crate) fn device_endpoint(&self) -> &str {
        &self.device_endpoint
    }

    pub(crate) fn profile_token(&self) -> &str {
        &self.profile_token
    }

    pub(crate) fn ptz_range(&self) -> ptz_config::PtzRange {
        self.ptz_range.clone()
    }

    async fn init_endpoints(&mut self) {
        let endpoints = onvif_services::discover_endpoints(self).await;
        self.media_endpoint = endpoints.media_endpoint;
        self.ptz_endpoint = endpoints.ptz_endpoint;
    }

    async fn init_profiles(&mut self) -> Result<Option<String>> {
        // Never empty: onvif_profile_list::fetch returns Err instead of an empty list.
        let profile = onvif_profile_list::fetch(self).await?.swap_remove(0);
        self.profile_token = profile.token;
        Ok(profile.ptz_config)
    }

    async fn init_ptz(&mut self, token_hint: Option<&str>) {
        match self.fetch_ptz_range(token_hint).await {
            Ok(range) => self.ptz_range = range,
            Err(err) => tracing::warn!(error = %err, "PTZ range not read"),
        }
    }

    async fn fetch_ptz_range(&self, token_hint: Option<&str>) -> Result<ptz_config::PtzRange> {
        let (token, body) = self.fetch_ptz_config_token(token_hint).await?;
        let range = ptz_config::extract_range_from_config(&body, &token);
        let options_body = self.fetch_ptz_config_options(&token).await?;
        Ok(ptz_config::update_range_from_options(range, &options_body))
    }

    async fn fetch_ptz_config_token(&self, token_hint: Option<&str>) -> Result<(String, String)> {
        tracing::info!("[GetToken]");
        tracing::info!("  [GetConfigurations]");
        let cmd = onvif_requests::get_configurations();
        let body = self.send_ptz(&cmd).await?;
        let tokens = ptz_config::extract_tokens(&body);
        let token = select_ptz_config_token(&tokens, token_hint)
            .ok_or_else(|| anyhow!("PTZ configuration token not found in response"))?;
        Ok((token, body))
    }

    async fn fetch_ptz_config_options(&self, token: &str) -> Result<String> {
        tracing::info!("[GetConfigurationOptions]");
        let cmd = onvif_requests::get_configuration_options(token);
        self.send_ptz(&cmd).await
    }

    pub(crate) async fn send_device(&self, command: &OnvifRequest) -> Result<String> {
        soap_client::send(&self.client, &self.target, &self.device_endpoint, command).await
    }

    pub(crate) async fn send_media(&self, command: &OnvifRequest) -> Result<String> {
        soap_client::send(&self.client, &self.target, &self.media_endpoint, command).await
    }

    pub(crate) async fn send_ptz(&self, command: &OnvifRequest) -> Result<String> {
        soap_client::send(&self.client, &self.target, &self.ptz_endpoint, command).await
    }
}

fn select_ptz_config_token(tokens: &[String], hint: Option<&str>) -> Option<String> {
    if tokens.is_empty() {
        return hint.map(str::to_string);
    }
    hint.and_then(|hint| tokens.iter().find(|token| token.as_str() == hint).cloned())
        .or_else(|| tokens.first().cloned())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::pull::onvif::{OnvifArgs, onvif_requests::PtzVector};

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        onvif: OnvifArgs,
    }

    /// The URL of a PTZ service that has one configuration and fails GetConfigurationOptions.
    async fn ptz_service_without_options() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !String::from_utf8_lossy(&request).contains("</s:Envelope>") {
                    assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
                }
                let (status, body) =
                    if String::from_utf8_lossy(&request).contains("<GetConfigurationOptions") {
                        (500, "")
                    } else {
                        (200, r#"<R><PTZConfiguration token="main"/></R>"#)
                    };
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        url
    }

    #[tokio::test]
    async fn a_camera_whose_options_cannot_be_read_keeps_zoom() {
        // Arrange
        let args = "x --onvif-ip 127.0.0.1 --onvif-username u --onvif-password p";
        let target = Target::from_args(&Cli::parse_from(args.split(' ')).onvif).unwrap();
        let mut onvif = OnvifClient::new(soap_client::build(&target).unwrap(), target);
        onvif.ptz_endpoint = ptz_service_without_options().await;
        let wanted = PtzVector {
            zoom: Some(0.5),
            ..PtzVector::default()
        };

        // Act
        onvif.init_ptz(None).await;

        // Assert
        let range = onvif.ptz_range();
        for axes in [&range.absolute, &range.relative, &range.continuous] {
            assert_eq!(axes.clamp(wanted, &range.absolute).zoom, Some(0.5));
        }
    }
}
