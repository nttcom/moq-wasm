use crate::pull::onvif::OnvifArgs;
use anyhow::{Result, bail};
use std::time::Duration;

const ONVIF_PORT: u16 = 2020;
const ONVIF_PATH: &str = "/onvif/device_service";

#[derive(Debug, Clone)]
pub(crate) struct Target {
    host: String,
    username: String,
    password: String,
    timeout: Duration,
}

impl Target {
    pub(crate) fn from_args(args: &OnvifArgs) -> Result<Self> {
        let required = |value: &Option<String>, flag: &str| {
            let value = value.as_deref().unwrap_or_default().trim();
            if value.is_empty() {
                bail!("--{flag} is required");
            }
            Ok(value.to_string())
        };
        Ok(Self {
            host: required(&args.onvif_ip, "onvif-ip")?,
            username: required(&args.onvif_username, "onvif-username")?,
            password: required(&args.onvif_password, "onvif-password")?,
            timeout: Duration::from_millis(args.onvif_timeout_ms),
        })
    }

    pub(crate) fn onvif_endpoint(&self) -> String {
        format!("http://{}:{}{}", self.host, ONVIF_PORT, ONVIF_PATH)
    }

    pub(crate) fn credentials(&self) -> (&str, &str) {
        (self.username.as_str(), self.password.as_str())
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }
}
