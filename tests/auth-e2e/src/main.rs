//! Authentication e2e against two relays backed by the VTS.
//!
//! Driven by `tests/auth-e2e/run.sh`, which starts the compose stack with the
//! `auth` profile, mints the tokens and passes them through the environment:
//!
//! - `AUTH_E2E_APP_ID`      appId of the client app (`publish`/`subscribe` = `site1`)
//! - `AUTH_E2E_APP_TOKEN`   long-lived token for that app
//! - `AUTH_E2E_SHORT_TOKEN` same claims, expires within a minute (used both
//!   to observe the expiry and, refreshed with `AUTH_E2E_APP_TOKEN`, to
//!   observe that a refreshed session outlives it)
//! - `AUTH_E2E_RELAY_TOKEN` a relay token (must be rejected on the client port)
//! - `AUTH_E2E_OTHER_APP_TOKEN` a token of another client app (must not refresh
//!   a session of `AUTH_E2E_APP_ID`)
//!
//! `--scenario vts-down` runs only the check that connecting fails while the
//! VTS is unreachable.

use std::{env, sync::Arc, time::Duration};

use anyhow::{Context, bail};
use bytes::Bytes;
use moqt::{
    CertificateVerification, ClientConfig, Endpoint, QUIC, RequestErrorCode, RequestFailure,
    Session, SessionEvent, Subscription, TokenClaims, TokenClaimsReader, TrackName, TrackNamespace,
    object::{
        ExtensionHeaders, ForwardingPreference, Location, Object, ObjectStatus, Subgroup,
        SubgroupStart, TrackData,
    },
    publish::PublishOption,
    subscribe::SubscribeOption,
};

const DEFAULT_RELAY_A_URL: &str = "moqt://127.0.0.1:4433";
const DEFAULT_RELAY_B_URL: &str = "moqt://127.0.0.1:4434";
const TEST_PAYLOAD: &[u8] = b"auth e2e payload";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const EXPIRY_TIMEOUT: Duration = Duration::from_secs(60);
/// tests/auth-e2e/run.sh mints the short token with `--ttl 15s`; probing after
/// this delay only succeeds if the refresh moved the session's expiry.
const REFRESH_PROBE_DELAY: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    All,
    VtsDown,
}

struct Config {
    relay_a_url: String,
    relay_b_url: String,
    scenario: Scenario,
}

#[derive(Clone)]
struct Tokens {
    app_id: String,
    app: String,
    short: String,
    relay: String,
    other_app: String,
}

impl Config {
    fn from_args() -> anyhow::Result<Self> {
        let mut config = Self {
            relay_a_url: DEFAULT_RELAY_A_URL.to_string(),
            relay_b_url: DEFAULT_RELAY_B_URL.to_string(),
            scenario: Scenario::All,
        };
        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing value for {arg}"))?;
            match arg.as_str() {
                "--relay-a-url" => config.relay_a_url = value,
                "--relay-b-url" => config.relay_b_url = value,
                "--scenario" => {
                    config.scenario = match value.as_str() {
                        "all" => Scenario::All,
                        "vts-down" => Scenario::VtsDown,
                        other => bail!("unknown scenario: {other}"),
                    }
                }
                _ => bail!("unknown argument: {arg}"),
            }
        }
        Ok(config)
    }
}

impl Tokens {
    fn from_env() -> anyhow::Result<Self> {
        fn required(name: &str) -> anyhow::Result<String> {
            env::var(name).with_context(|| format!("{name} is not set"))
        }
        Ok(Self {
            app_id: required("AUTH_E2E_APP_ID")?,
            app: required("AUTH_E2E_APP_TOKEN")?,
            short: required("AUTH_E2E_SHORT_TOKEN")?,
            relay: required("AUTH_E2E_RELAY_TOKEN")?,
            other_app: required("AUTH_E2E_OTHER_APP_TOKEN")?,
        })
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,moqt=warn".into()),
        )
        .init();
    let config = Config::from_args()?;
    let app_token = env::var("AUTH_E2E_APP_TOKEN").context("AUTH_E2E_APP_TOKEN is not set")?;

    match config.scenario {
        Scenario::VtsDown => {
            expect_handshake_rejected(&config.relay_a_url, Some(&app_token), "vts down").await?;
        }
        Scenario::All => run_all(&config, Tokens::from_env()?).await?,
    }

    tracing::info!("auth e2e passed");
    println!("auth e2e passed");
    Ok(())
}

async fn run_all(config: &Config, tokens: Tokens) -> anyhow::Result<()> {
    let run_id = run_id();

    wait_until_relay_accepts(&config.relay_a_url, &tokens.app).await?;
    wait_until_relay_accepts(&config.relay_b_url, &tokens.app).await?;

    let expiry = tokio::spawn(expect_session_closed_on_expiry(
        config.relay_a_url.clone(),
        tokens.short.clone(),
    ));
    let refresh = tokio::spawn(expect_refreshed_session_outlives_short_token(
        config.relay_a_url.clone(),
        tokens.clone(),
        run_id.clone(),
    ));

    expect_handshake_rejected(&config.relay_a_url, Some("not-a-jwt"), "garbage token").await?;
    expect_handshake_rejected(
        &config.relay_a_url,
        Some(&tokens.relay),
        "relay token on client port",
    )
    .await?;

    cross_relay_pub_sub(config, &tokens, &run_id).await?;
    app_token_is_scoped(&config.relay_a_url, &tokens).await?;
    tokenless_anon_reaches_only_anon(&config.relay_a_url, &tokens, &run_id).await?;

    expiry.await??;
    refresh.await??;
    Ok(())
}

async fn wait_until_relay_accepts(url: &str, token: &str) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut last_error = None;
    while tokio::time::Instant::now() < deadline {
        match connect(url, Some(token)).await {
            Ok(_) => return Ok(()),
            Err(error) => {
                tracing::info!(?error, url, "relay is not ready yet");
                last_error = Some(error);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("failed to connect to {url}")))
}

async fn connect(url: &str, token: Option<&str>) -> anyhow::Result<Session> {
    let endpoint = Endpoint::<QUIC>::create_client(&ClientConfig {
        certificate_verification: CertificateVerification::Disabled,
        authorization_token: token.map(|token| token.to_string().into()),
        ..ClientConfig::default()
    })?;
    let connecting = endpoint.connect(url).await?;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, connecting)
        .await
        .context("handshake timed out")?
}

async fn expect_handshake_rejected(
    url: &str,
    token: Option<&str>,
    label: &str,
) -> anyhow::Result<()> {
    match connect(url, token).await {
        Ok(_) => bail!("{label}: handshake unexpectedly succeeded"),
        Err(error) => {
            tracing::info!(%error, label, "handshake rejected as expected");
            Ok(())
        }
    }
}

async fn cross_relay_pub_sub(config: &Config, tokens: &Tokens, run_id: &str) -> anyhow::Result<()> {
    let namespace = format!("{}/site1/{run_id}", tokens.app_id);
    let track_name = "video".to_string();

    let publisher_session = Arc::new(connect(&config.relay_a_url, Some(&tokens.app)).await?);
    let publisher = publisher_session.publisher();
    publisher
        .publish_namespace(TrackNamespace::from_fields(namespace.split('/')))
        .await
        .context("publisher failed to publish namespace")?;
    let published = publisher
        .publish(
            TrackNamespace::from_fields(namespace.split('/')),
            TrackName::from(track_name.clone()),
            PublishOption::default(),
        )
        .await
        .context("publisher failed to publish track")?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let subscriber_session = Arc::new(connect(&config.relay_b_url, Some(&tokens.app)).await?);
    let received = tokio::time::timeout(
        Duration::from_secs(15),
        subscribe_and_receive_one_object(subscriber_session, namespace, track_name, move || {
            send_test_object(publisher_session, published)
        }),
    )
    .await
    .context("timed out waiting for the object across relays")??;
    if received != TEST_PAYLOAD {
        bail!("unexpected payload across relays: {received:?}");
    }
    tracing::info!("cross-relay pub/sub with app tokens passed");
    Ok(())
}

async fn app_token_is_scoped(url: &str, tokens: &Tokens) -> anyhow::Result<()> {
    let session = connect(url, Some(&tokens.app)).await?;

    let error = session
        .subscriber()
        .subscribe(
            TrackNamespace::from(["OTHER", "x"]),
            TrackName::from("video"),
            SubscribeOption::default(),
        )
        .await
        .err()
        .context("SUBSCRIBE to another appId unexpectedly succeeded")?;
    expect_unauthorized(error, "SUBSCRIBE OTHER/x")?;

    let error = session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(
            format!("{}/site2", tokens.app_id).split('/'),
        ))
        .await
        .err()
        .context("PUBLISH_NAMESPACE outside the granted path unexpectedly succeeded")?;
    expect_unauthorized(error, "PUBLISH_NAMESPACE APP/site2")?;
    tracing::info!("app token scope enforced");
    Ok(())
}

async fn tokenless_anon_reaches_only_anon(
    url: &str,
    tokens: &Tokens,
    run_id: &str,
) -> anyhow::Result<()> {
    // No token: the relay accepts the session with the anonymous scope.
    let session = connect(url, None).await?;
    session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(
            format!("anon/demo/{run_id}").split('/'),
        ))
        .await
        .context("tokenless session failed to publish under anon/")?;

    let error = session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(
            format!("{}/site1", tokens.app_id).split('/'),
        ))
        .await
        .err()
        .context("tokenless session unexpectedly published under another appId")?;
    expect_unauthorized(
        error,
        "PUBLISH_NAMESPACE APP/site1 with a tokenless session",
    )?;
    tracing::info!("tokenless session confined to anon/");
    Ok(())
}

async fn expect_session_closed_on_expiry(url: String, short_token: String) -> anyhow::Result<()> {
    let session = connect(&url, Some(&short_token)).await?;
    let started = tokio::time::Instant::now();
    tokio::time::timeout(EXPIRY_TIMEOUT, async {
        loop {
            match session.receive_event().await? {
                SessionEvent::Disconnected() | SessionEvent::ProtocolViolation() => {
                    return Ok::<(), anyhow::Error>(());
                }
                _ => {}
            }
        }
    })
    .await
    .context("session was not closed after the token expired")??;
    tracing::info!(
        elapsed_secs = started.elapsed().as_secs(),
        "session closed after token expiry"
    );
    Ok(())
}

async fn expect_refreshed_session_outlives_short_token(
    url: String,
    tokens: Tokens,
    run_id: String,
) -> anyhow::Result<()> {
    let session = connect(&url, Some(&tokens.short)).await?;
    let connected_at = tokio::time::Instant::now();
    let read_claims = TokenClaimsReader::new(read_token_claims);

    let error = session
        .refresh_token(tokens.relay.clone(), read_claims.clone())
        .await
        .err()
        .context("TRACK_STATUS with a relay token unexpectedly refreshed the session")?;
    expect_unauthorized(error.downcast()?, "TRACK_STATUS with a relay token")?;

    let error = session
        .refresh_token(tokens.other_app.clone(), read_claims.clone())
        .await
        .err()
        .context("TRACK_STATUS with another app's token unexpectedly refreshed the session")?;
    expect_unauthorized(error.downcast()?, "TRACK_STATUS with another app's token")?;

    session
        .refresh_token(tokens.app.clone(), read_claims)
        .await
        .context("TRACK_STATUS with the long-lived app token was not answered with OK")?;

    tokio::time::sleep_until(connected_at + REFRESH_PROBE_DELAY).await;
    session
        .publisher()
        .publish_namespace(TrackNamespace::from_fields(
            format!("{}/site1/{run_id}-refreshed", tokens.app_id).split('/'),
        ))
        .await
        .context("refreshed session did not survive the short token's expiry")?;
    tracing::info!(
        elapsed_secs = connected_at.elapsed().as_secs(),
        "refreshed session outlived the short token"
    );
    Ok(())
}

fn read_token_claims(token: &str) -> Option<TokenClaims> {
    auth_token::decode_unverified_claims(token).map(|claims| TokenClaims {
        app_id: claims.app_id,
        expires_at: claims.exp.map(Duration::from_secs),
    })
}

fn expect_unauthorized(error: RequestFailure, label: &str) -> anyhow::Result<()> {
    match error {
        RequestFailure::Rejected {
            code: RequestErrorCode::Unauthorized,
            ..
        } => Ok(()),
        RequestFailure::Rejected { code, .. } => {
            bail!("{label}: expected UNAUTHORIZED, got {code:?}")
        }
        other => bail!("{label}: expected a request rejection, got {other}"),
    }
}

async fn send_test_object(session: Arc<Session>, subscription: Subscription) -> anyhow::Result<()> {
    let stream_factory = session.publisher().create_stream(&subscription);
    let uninitialized = stream_factory
        .next(moqt::object::StreamPriority::NEUTRAL)
        .await?;
    let mut stream = uninitialized
        .start(SubgroupStart {
            group_id: 0,
            subgroup_id: 0,
            publisher_priority: 128,
            ends_group: false,
        })
        .await?;
    let object = Object {
        location: Location {
            group_id: 0,
            object_id: 0,
        },
        forwarding: ForwardingPreference::Subgroup { subgroup_id: 0 },
        publisher_priority: 128,
        status: ObjectStatus::Normal,
        extension_headers: ExtensionHeaders::default(),
        payload: Bytes::from_static(TEST_PAYLOAD),
        ends_group: false,
    };
    stream.send_object(&object).await?;
    stream.close().await?;
    Ok(())
}

async fn subscribe_and_receive_one_object<F, Fut>(
    session: Arc<Session>,
    track_namespace: String,
    track_name: String,
    after_subscribe: F,
) -> anyhow::Result<Vec<u8>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let option = SubscribeOption::default();
    let subscription = session
        .subscriber()
        .subscribe(
            TrackNamespace::from_fields(track_namespace.split('/')),
            TrackName::from(track_name),
            option,
        )
        .await
        .context("subscriber failed to subscribe")?;
    after_subscribe().await?;
    let mut receiver = session
        .subscriber()
        .accept_data_receiver(&subscription)
        .await
        .context("subscriber failed to accept data receiver")?;
    let Some(TrackData::Subgroup(mut stream)) = receiver.next().await? else {
        bail!("expected a subgroup stream, got a datagram");
    };
    loop {
        let Some(subgroup) = stream.receive().await? else {
            bail!("stream ended before receiving an object");
        };
        if let Subgroup::Object(object) = subgroup
            && !object.payload.is_empty()
        {
            return Ok(object.payload.to_vec());
        }
    }
}

fn run_id() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().to_string())
        .unwrap_or_else(|_| "0".to_string())
}
