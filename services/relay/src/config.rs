use std::{path::PathBuf, time::Duration};

use anyhow::{Context, bail};
use moqt::CertificateVerification;
use telemetry_otlp::non_empty_env;

use auth_token::ClaimPolicy;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthConfig {
    pub verify_url: String,
    pub relay_token: String,
    pub claim_policy: ClaimPolicy,
}

#[derive(Default)]
struct AuthEnv {
    vts_url: Option<String>,
    relay_token: Option<String>,
    max_token_ttl_seconds: Option<String>,
    clock_leeway_seconds: Option<String>,
}

fn non_negative_integer(value: Option<String>, name: &str, default: u64) -> anyhow::Result<u64> {
    match value {
        None => Ok(default),
        Some(text) => text
            .parse::<u64>()
            .map_err(|_| anyhow::anyhow!("{name} must be a non-negative integer, got {text:?}")),
    }
}

fn seconds(value: Option<String>, name: &str, default: Duration) -> anyhow::Result<Duration> {
    non_negative_integer(value, name, default.as_secs()).map(Duration::from_secs)
}

fn port_number(value: Option<String>, name: &str) -> anyhow::Result<Option<u16>> {
    value
        .map(|text| {
            text.parse::<u16>()
                .map_err(|_| anyhow::anyhow!("{name} must be a port number, got {text:?}"))
        })
        .transpose()
}

/// `None` when `RELAY_AUTH_DISABLED` is `true`: client sessions then reach
/// every namespace, so the relay must stay standalone.
fn auth_config(
    disabled: Option<String>,
    redis_url: Option<&str>,
    env: AuthEnv,
) -> anyhow::Result<Option<AuthConfig>> {
    match disabled.as_deref() {
        None | Some("false") => return AuthConfig::from_env_values(env).map(Some),
        Some("true") => {}
        Some(text) => bail!("RELAY_AUTH_DISABLED must be true or false, got {text:?}"),
    }
    if redis_url.is_some() {
        bail!(
            "RELAY_AUTH_DISABLED=true cannot be combined with REDIS_URL: a relay without authentication must not join other relays"
        );
    }
    Ok(None)
}

impl AuthConfig {
    fn from_env_values(env: AuthEnv) -> anyhow::Result<Self> {
        let (Some(verify_url), Some(relay_token)) = (env.vts_url, env.relay_token) else {
            bail!(
                "authentication is not configured: both AUTH_VTS_URL and AUTH_RELAY_TOKEN are required"
            );
        };
        let defaults = ClaimPolicy::default();
        let claim_policy = ClaimPolicy {
            max_token_ttl: seconds(
                env.max_token_ttl_seconds,
                "AUTH_MAX_TOKEN_TTL_SECONDS",
                defaults.max_token_ttl,
            )?,
            clock_leeway: seconds(
                env.clock_leeway_seconds,
                "AUTH_CLOCK_LEEWAY_SECONDS",
                defaults.clock_leeway,
            )?,
        };
        Ok(Self {
            verify_url,
            relay_token,
            claim_policy,
        })
    }
}

/// Disk tier for the payloads of objects received from client publishers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskCacheConfig {
    pub dir: PathBuf,
    /// Cap on the segments of all tracks together; the oldest segments go
    /// first once it is exceeded.
    pub max_bytes: u64,
}

const DEFAULT_DISK_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024;

const DEFAULT_MEMORY_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// How long the in-memory cache keeps objects and how much it may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    /// Age at which eviction drops an object, or with the disk cache only its
    /// in-memory payload.
    pub ttl: Duration,
    /// Must be non-zero: zero panics the eviction task and the cache is then
    /// never evicted.
    pub evict_interval: Duration,
    /// Cap on in-memory payload bytes across all tracks; the oldest payloads
    /// go first.
    pub memory_cache_bytes: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(60),
            evict_interval: Duration::from_secs(5),
            memory_cache_bytes: DEFAULT_MEMORY_CACHE_BYTES,
        }
    }
}

impl CacheConfig {
    fn from_env_values(
        ttl: Option<String>,
        evict_interval: Option<String>,
        memory_cache_bytes: Option<String>,
    ) -> anyhow::Result<Self> {
        let defaults = Self::default();
        let ttl = seconds(ttl, "RELAY_CACHE_TTL_SECS", defaults.ttl)?;
        let evict_interval = seconds(
            evict_interval,
            "RELAY_CACHE_EVICT_INTERVAL_SECS",
            defaults.evict_interval,
        )?;
        if evict_interval.is_zero() {
            bail!("RELAY_CACHE_EVICT_INTERVAL_SECS must be at least 1");
        }
        let memory_cache_bytes = non_negative_integer(
            memory_cache_bytes,
            "RELAY_MEMORY_CACHE_BYTES",
            defaults.memory_cache_bytes,
        )?;
        Ok(Self {
            ttl,
            evict_interval,
            memory_cache_bytes,
        })
    }
}

pub(crate) const DEFAULT_FETCH_FILL_TIMEOUT: Duration = Duration::from_secs(20);
/// The most the relay holds a SUBSCRIBE whose track has no publisher while
/// its RENDEZVOUS_TIMEOUT asks it to wait (draft-18 §10.2.6). An upstream
/// SUBSCRIBE that a publisher refused with DUPLICATE_SUBSCRIPTION waits as
/// long for the PUBLISH that refusal promises (§5.1), whatever
/// `RELAY_RENDEZVOUS_TIMEOUT_SECS` sets: no subscriber asked for that wait.
pub(crate) const DEFAULT_RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(10);

/// `RELAY_MOQT_VERSIONS`, most preferred first. The endpoint picks the first draft it shares with the peer,
/// so with `draft-14` first a peer offering both stays on draft-14.
fn moqt_versions(value: Option<String>) -> anyhow::Result<Vec<moqt::Version>> {
    let Some(text) = value else {
        return Ok(moqt::DEFAULT_VERSIONS.to_vec());
    };
    text.split(',')
        .map(|name| name.trim().parse().context("RELAY_MOQT_VERSIONS"))
        .collect()
}

impl DiskCacheConfig {
    /// `None` without a directory: the cache then stays in memory only.
    fn from_env_values(
        dir: Option<String>,
        max_bytes: Option<String>,
    ) -> anyhow::Result<Option<Self>> {
        let Some(dir) = dir else {
            return Ok(None);
        };
        let max_bytes = non_negative_integer(
            max_bytes,
            "RELAY_DISK_CACHE_BYTES",
            DEFAULT_DISK_CACHE_BYTES,
        )?;
        Ok(Some(Self {
            dir: PathBuf::from(dir),
            max_bytes,
        }))
    }
}

#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub relay_id: String,
    pub advertise_host: String,
    /// `host[:port]` clients connect to; a draining relay publishes it so
    /// that other relays can name it in GOAWAY.
    pub public_host: String,
    pub port: u16,
    pub inner_port: u16,
    /// How this relay verifies the relays it dials on their inner port. A dialed
    /// relay's certificate must name its `advertise_host`.
    pub inner_certificate_verification: CertificateVerification,
    pub redis_url: Option<String>,
    /// How long a shutdown waits for the clients to leave after GOAWAY
    /// before closing them with GOAWAY_TIMEOUT.
    pub drain_timeout: Duration,
    /// `None` when authentication is disabled (`RELAY_AUTH_DISABLED`).
    pub auth: Option<AuthConfig>,
    pub cache: CacheConfig,
    pub disk_cache: Option<DiskCacheConfig>,
    /// The most the relay waits for an upstream FETCH to complete before it
    /// serves the downstream FETCH with what arrived, the rest reported as
    /// unknown.
    pub fetch_fill_timeout: Duration,
    /// The most the relay holds a SUBSCRIBE for a publisher to appear,
    /// whatever RENDEZVOUS_TIMEOUT its subscriber asks for (draft-18 §10.2.6).
    pub rendezvous_timeout: Duration,
    /// The drafts the client and inner transports accept, most preferred
    /// first, and those the relay offers when it dials another relay's or
    /// its own inner transport.
    pub moqt_versions: Vec<moqt::Version>,
}

/// Shared by `init_logging`, which runs before `RelayConfig::from_env`, so logs
/// and config carry the same id.
pub(crate) fn relay_id() -> String {
    non_empty_env("RELAY_ID").unwrap_or_else(|| "relay-local".to_string())
}

fn relay_token_names_another_relay(relay_token: &str, relay_id: &str) -> Option<String> {
    let claimed = auth_token::decode_unverified_payload(relay_token)?
        .get("relayId")?
        .as_str()?
        .to_string();
    (claimed != relay_id).then_some(claimed)
}

impl RelayConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let relay_id = relay_id();
        let advertise_host =
            non_empty_env("RELAY_ADVERTISE_HOST").unwrap_or_else(|| "localhost".to_string());
        let port = port_number(non_empty_env("RELAY_PORT"), "RELAY_PORT")?.unwrap_or(4433);
        let inner_port = match port_number(non_empty_env("RELAY_INNER_PORT"), "RELAY_INNER_PORT")? {
            Some(inner_port) => inner_port,
            None => port.checked_add(1).ok_or_else(|| {
                anyhow::anyhow!("RELAY_INNER_PORT is required when RELAY_PORT is 65535")
            })?,
        };
        let inner_certificate_verification = non_empty_env("RELAY_INNER_CA_FILE")
            .map_or(CertificateVerification::NativeRoots, |path| {
                CertificateVerification::TrustedCertificates(PathBuf::from(path))
            });
        let public_host =
            non_empty_env("RELAY_PUBLIC_HOST").unwrap_or_else(|| format!("localhost:{port}"));
        let redis_url = non_empty_env("REDIS_URL");
        let drain_timeout = seconds(
            non_empty_env("RELAY_DRAIN_TIMEOUT_SECS"),
            "RELAY_DRAIN_TIMEOUT_SECS",
            Duration::from_secs(30),
        )?;
        let auth = auth_config(
            non_empty_env("RELAY_AUTH_DISABLED"),
            redis_url.as_deref(),
            AuthEnv {
                vts_url: non_empty_env("AUTH_VTS_URL"),
                relay_token: non_empty_env("AUTH_RELAY_TOKEN"),
                max_token_ttl_seconds: non_empty_env("AUTH_MAX_TOKEN_TTL_SECONDS"),
                clock_leeway_seconds: non_empty_env("AUTH_CLOCK_LEEWAY_SECONDS"),
            },
        )?;
        match &auth {
            Some(auth) => {
                if let Some(token_relay_id) =
                    relay_token_names_another_relay(&auth.relay_token, &relay_id)
                {
                    tracing::warn!(
                        relay_id,
                        token_relay_id,
                        "AUTH_RELAY_TOKEN names another relay; other relays record this relay under that name"
                    );
                }
            }
            None => tracing::warn!(
                "authentication disabled; every client session may publish and subscribe to every namespace"
            ),
        }
        let cache = CacheConfig::from_env_values(
            non_empty_env("RELAY_CACHE_TTL_SECS"),
            non_empty_env("RELAY_CACHE_EVICT_INTERVAL_SECS"),
            non_empty_env("RELAY_MEMORY_CACHE_BYTES"),
        )?;
        let disk_cache = DiskCacheConfig::from_env_values(
            non_empty_env("RELAY_DISK_CACHE_DIR"),
            non_empty_env("RELAY_DISK_CACHE_BYTES"),
        )?;
        let fetch_fill_timeout = seconds(
            non_empty_env("MOQT_FETCH_FILL_TIMEOUT_SECS"),
            "MOQT_FETCH_FILL_TIMEOUT_SECS",
            DEFAULT_FETCH_FILL_TIMEOUT,
        )?;
        let rendezvous_timeout = seconds(
            non_empty_env("RELAY_RENDEZVOUS_TIMEOUT_SECS"),
            "RELAY_RENDEZVOUS_TIMEOUT_SECS",
            DEFAULT_RENDEZVOUS_TIMEOUT,
        )?;
        let moqt_versions = moqt_versions(non_empty_env("RELAY_MOQT_VERSIONS"))?;

        Ok(Self {
            relay_id,
            advertise_host,
            public_host,
            port,
            inner_port,
            inner_certificate_verification,
            redis_url,
            drain_timeout,
            auth,
            cache,
            disk_cache,
            fetch_fill_timeout,
            rendezvous_timeout,
            moqt_versions,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        AuthConfig, AuthEnv, CacheConfig, DEFAULT_DISK_CACHE_BYTES, DiskCacheConfig, auth_config,
        moqt_versions, port_number,
    };
    use auth_token::ClaimPolicy;

    fn vts_env() -> AuthEnv {
        AuthEnv {
            vts_url: Some("http://vts/verify".to_string()),
            relay_token: Some("relay-jwt".to_string()),
            ..AuthEnv::default()
        }
    }

    #[test]
    fn vts_url_with_relay_token_uses_the_default_policy() {
        // Act
        let auth = AuthConfig::from_env_values(vts_env()).unwrap();

        // Assert
        assert_eq!(
            auth,
            AuthConfig {
                verify_url: "http://vts/verify".to_string(),
                relay_token: "relay-jwt".to_string(),
                claim_policy: ClaimPolicy::default(),
            }
        );
    }

    #[test]
    fn claim_policy_is_read_from_the_environment() {
        // Arrange
        let env = AuthEnv {
            max_token_ttl_seconds: Some("3600".to_string()),
            clock_leeway_seconds: Some("5".to_string()),
            ..vts_env()
        };

        // Act
        let auth = AuthConfig::from_env_values(env).unwrap();

        // Assert
        assert_eq!(auth.claim_policy.max_token_ttl, Duration::from_secs(3600));
        assert_eq!(auth.claim_policy.clock_leeway, Duration::from_secs(5));
    }

    #[test]
    fn non_numeric_policy_value_is_an_error() {
        // Arrange
        let env = AuthEnv {
            max_token_ttl_seconds: Some("1h".to_string()),
            ..vts_env()
        };

        // Act / Assert
        assert!(AuthConfig::from_env_values(env).is_err());
    }

    #[test]
    fn vts_url_without_relay_token_is_an_error() {
        // Arrange
        let env = AuthEnv {
            relay_token: None,
            ..vts_env()
        };

        // Act / Assert
        assert!(AuthConfig::from_env_values(env).is_err());
    }

    #[test]
    fn relay_token_without_vts_url_is_an_error() {
        // Arrange
        let env = AuthEnv {
            vts_url: None,
            ..vts_env()
        };

        // Act / Assert
        assert!(AuthConfig::from_env_values(env).is_err());
    }

    #[test]
    fn missing_configuration_refuses_to_start() {
        // Act / Assert
        assert!(AuthConfig::from_env_values(AuthEnv::default()).is_err());
    }

    #[test]
    fn disabled_authentication_needs_no_auth_variables() {
        // Act
        let auth = auth_config(Some("true".to_string()), None, AuthEnv::default()).unwrap();

        // Assert
        assert_eq!(auth, None);
    }

    #[test]
    fn disabled_authentication_with_redis_refuses_to_start() {
        // Act
        let error = auth_config(
            Some("true".to_string()),
            Some("redis://redis:6379"),
            vts_env(),
        )
        .unwrap_err();

        // Assert
        assert!(error.to_string().contains("REDIS_URL"), "{error}");
    }

    #[test]
    fn enabled_authentication_without_auth_variables_refuses_to_start() {
        // Act / Assert
        assert!(auth_config(Some("false".to_string()), None, AuthEnv::default()).is_err());
        assert!(auth_config(None, None, AuthEnv::default()).is_err());
    }

    #[test]
    fn auth_disabled_other_than_true_or_false_is_an_error() {
        // Act
        let error = auth_config(Some("1".to_string()), None, vts_env()).unwrap_err();

        // Assert
        assert_eq!(
            error.to_string(),
            "RELAY_AUTH_DISABLED must be true or false, got \"1\""
        );
    }

    #[test]
    fn disk_cache_is_off_without_a_directory() {
        // Act
        let config = DiskCacheConfig::from_env_values(None, Some("1024".to_string())).unwrap();

        // Assert
        assert_eq!(config, None);
    }

    #[test]
    fn disk_cache_defaults_its_byte_cap() {
        // Act
        let config = DiskCacheConfig::from_env_values(Some("/var/cache/relay".to_string()), None)
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(config.max_bytes, DEFAULT_DISK_CACHE_BYTES);
    }

    #[test]
    fn disk_cache_rejects_a_byte_cap_that_is_not_a_number() {
        // Act
        let result = DiskCacheConfig::from_env_values(
            Some("/var/cache/relay".to_string()),
            Some("10G".to_string()),
        );

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn cache_defaults_without_values() {
        // Act
        let config = CacheConfig::from_env_values(None, None, None).unwrap();

        // Assert
        assert_eq!(config, CacheConfig::default());
    }

    #[test]
    fn cache_memory_byte_cap_is_read_from_the_environment() {
        // Act
        let config = CacheConfig::from_env_values(None, None, Some("1024".to_string())).unwrap();

        // Assert
        assert_eq!(config.memory_cache_bytes, 1024);
    }

    #[test]
    fn cache_ttl_that_is_not_a_number_is_an_error() {
        // Act
        let result = CacheConfig::from_env_values(Some("1m".to_string()), None, None);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn cache_memory_byte_cap_that_is_not_a_number_is_an_error() {
        // Act
        let result = CacheConfig::from_env_values(None, None, Some("2Gi".to_string()));

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn cache_evict_interval_of_zero_is_an_error() {
        // Act
        let result = CacheConfig::from_env_values(None, Some("0".to_string()), None);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn port_that_is_not_a_number_names_the_variable() {
        // Act
        let error = port_number(Some("4433x".to_string()), "RELAY_INNER_PORT").unwrap_err();

        // Assert
        assert_eq!(
            error.to_string(),
            "RELAY_INNER_PORT must be a port number, got \"4433x\""
        );
    }

    fn relay_token(relay_id: Option<&str>) -> String {
        let claims = auth_token::Claims {
            relay_id: relay_id.map(str::to_string),
            ..auth_token::Claims::issued(
                "RELAY".to_string(),
                Some(String::new()),
                Some(String::new()),
                0,
                Duration::from_secs(60),
            )
        };
        auth_token::sign_token(&claims, "secret").unwrap()
    }

    #[test]
    fn a_relay_token_naming_another_relay_is_reported() {
        // Act / Assert
        assert_eq!(
            super::relay_token_names_another_relay(&relay_token(Some("relay-b")), "relay-a"),
            Some("relay-b".to_string())
        );
    }

    #[test]
    fn a_relay_token_naming_this_relay_or_none_is_not_reported() {
        // Act / Assert
        assert_eq!(
            super::relay_token_names_another_relay(&relay_token(Some("relay-a")), "relay-a"),
            None
        );
        assert_eq!(
            super::relay_token_names_another_relay(&relay_token(None), "relay-a"),
            None
        );
    }

    #[test]
    fn moqt_versions_default_to_the_moqt_default() {
        // Act / Assert
        assert_eq!(moqt_versions(None).unwrap(), moqt::DEFAULT_VERSIONS);
    }

    #[test]
    fn moqt_versions_keep_the_order_given() {
        // Act
        let versions = moqt_versions(Some("draft-18, draft-14".to_string())).unwrap();

        // Assert
        assert_eq!(versions, [moqt::Version::Draft18, moqt::Version::Draft14]);
    }

    #[test]
    fn an_unknown_moqt_version_is_an_error() {
        // Act / Assert
        assert!(moqt_versions(Some("draft-14,draft-99".to_string())).is_err());
    }
}
