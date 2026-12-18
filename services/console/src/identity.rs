use anyhow::{Context, bail};
use google_cloud::IapVerifier;
use hyper::HeaderMap;
use reqwest::Url;

use crate::projects::Email;

pub(crate) const IAP_ASSERTION_HEADER: &str = "x-goog-iap-jwt-assertion";

/// An employee the console identified: their IAP `sub`, which owned apps before projects, and the
/// email projects list them by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub sub: String,
    pub email: Email,
}

pub enum Identity {
    Iap(Box<IapVerifier>),
    Development(Caller),
}

pub struct IdentitySettings {
    pub iap_audience: Option<String>,
    pub development_sub: Option<String>,
    pub development_email: Option<String>,
    pub on_cloud_run: bool,
}

impl Identity {
    pub fn new(settings: IdentitySettings, iap_keys_url: Url) -> anyhow::Result<Self> {
        let development =
            settings.development_sub.is_some() || settings.development_email.is_some();
        if development && settings.on_cloud_run {
            bail!("CONSOLE_DEV_SUB and CONSOLE_DEV_EMAIL must not be set on Cloud Run");
        }
        match (
            settings.iap_audience,
            settings.development_sub,
            settings.development_email,
        ) {
            (Some(_), _, _) if development => {
                bail!("set CONSOLE_IAP_AUDIENCE or CONSOLE_DEV_SUB and CONSOLE_DEV_EMAIL, not both")
            }
            (Some(audience), _, _) => Ok(Self::Iap(Box::new(IapVerifier::new(
                audience,
                iap_keys_url,
            )?))),
            (None, Some(sub), Some(email)) => Ok(Self::Development(Caller {
                sub,
                email: Email::parse(&email).context("CONSOLE_DEV_EMAIL is not an email")?,
            })),
            (None, None, None) => bail!("set CONSOLE_IAP_AUDIENCE"),
            (None, _, _) => bail!("set CONSOLE_DEV_SUB and CONSOLE_DEV_EMAIL together"),
        }
    }

    /// Fails when the request has no valid IAP assertion, or the assertion has no email.
    pub async fn caller(&self, headers: &HeaderMap, now: u64) -> anyhow::Result<Caller> {
        match self {
            Self::Development(caller) => Ok(caller.clone()),
            Self::Iap(verifier) => {
                let assertion = headers
                    .get(IAP_ASSERTION_HEADER)
                    .context("the request has no IAP assertion")?
                    .to_str()
                    .context("the IAP assertion is not ASCII")?;
                let caller = verifier.verify(assertion, now).await?;
                let email = caller
                    .email
                    .as_deref()
                    .and_then(Email::parse)
                    .context("the IAP assertion has no email")?;
                Ok(Caller {
                    sub: caller.sub,
                    email,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUDIENCE: &str = "/projects/123/locations/region/services/console";

    fn settings(
        iap_audience: Option<&str>,
        development: Option<(&str, &str)>,
        on_cloud_run: bool,
    ) -> IdentitySettings {
        IdentitySettings {
            iap_audience: iap_audience.map(Into::into),
            development_sub: development.map(|(sub, _)| sub.into()),
            development_email: development.map(|(_, email)| email.into()),
            on_cloud_run,
        }
    }

    const DEVELOPER: Option<(&str, &str)> = Some(("dev", "dev@example.com"));

    fn keys_url() -> Url {
        Url::parse("http://127.0.0.1:9/keys").unwrap()
    }

    #[test]
    fn refuses_a_development_identity_on_cloud_run() {
        // Act / Assert
        assert!(Identity::new(settings(None, DEVELOPER, true), keys_url()).is_err());
    }

    #[test]
    fn refuses_both_identities() {
        // Act / Assert
        assert!(Identity::new(settings(Some(AUDIENCE), DEVELOPER, false), keys_url()).is_err());
    }

    #[test]
    fn refuses_no_identity() {
        // Act / Assert
        assert!(Identity::new(settings(None, None, false), keys_url()).is_err());
    }

    #[test]
    fn refuses_a_development_identity_without_both_a_sub_and_an_email() {
        // Arrange
        let only_sub = IdentitySettings {
            development_email: None,
            ..settings(None, DEVELOPER, false)
        };
        let only_email = IdentitySettings {
            development_sub: None,
            ..settings(None, DEVELOPER, false)
        };
        let malformed_email = settings(None, Some(("dev", "dev")), false);

        // Act / Assert
        for settings in [only_sub, only_email, malformed_email] {
            assert!(Identity::new(settings, keys_url()).is_err());
        }
    }

    #[tokio::test]
    async fn development_identity_needs_no_header() {
        // Arrange
        let identity = Identity::new(
            settings(None, Some(("dev", " Dev@Example.com")), false),
            keys_url(),
        )
        .unwrap();

        // Act
        let caller = identity.caller(&HeaderMap::new(), 0).await.unwrap();

        // Assert
        assert_eq!(caller.sub, "dev");
        assert_eq!(caller.email.as_str(), "dev@example.com");
    }

    #[tokio::test]
    async fn iap_identity_rejects_a_request_without_the_assertion() {
        // Arrange
        let identity = Identity::new(settings(Some(AUDIENCE), None, true), keys_url()).unwrap();

        // Act / Assert
        assert!(identity.caller(&HeaderMap::new(), 0).await.is_err());
    }
}
