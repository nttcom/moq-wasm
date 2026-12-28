use std::{fmt, sync::Arc, time::Duration};

use moq_wasm::{
    CertificateVerification as RustCertificateVerification, ConnectOptions as RustConnectOptions,
    FilterType, GroupOrder, RefreshToken, Session as RustSession, SessionEnd as RustSessionEnd,
    SubscribeOptions as RustSubscribeOptions,
};

use crate::e2ee::KeyRing;
use crate::errors::{
    MoqError, TokenRefreshError, connect_error, e2ee_error, publish_track_error, request_error,
};
use crate::media_broadcast::{BroadcastBuilder, PublishTrackOptions};
use crate::namespace_watch::BroadcastWatch;
use crate::runtime::{RuntimeValue, SessionContext};
use crate::subscription::Subscription;
use crate::track_writer::TrackWriter;

/// How the relay's TLS certificate is verified.
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum CertificateVerification {
    /// The operating system's trust store.
    System,
    /// Accept any certificate; for local development.
    Disabled,
}

impl CertificateVerification {
    fn into_rust(self) -> RustCertificateVerification {
        match self {
            Self::System => RustCertificateVerification::NativeRoots,
            Self::Disabled => RustCertificateVerification::Disabled,
        }
    }
}

/// Options of `connect`.
#[derive(Clone, uniffi::Record)]
pub struct ConnectOptions {
    /// The JWT presented in CLIENT_SETUP.
    #[uniffi(default = None)]
    pub token: Option<String>,
    /// `None` is `System`.
    #[uniffi(default = None)]
    pub certificate_verification: Option<CertificateVerification>,
}

impl fmt::Debug for ConnectOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectOptions")
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .field("certificate_verification", &self.certificate_verification)
            .finish()
    }
}

/// Requests a later token of the same app from the application's token
/// endpoint. Returns a token for the same `appId` that expires later.
#[uniffi::export(foreign)]
#[async_trait::async_trait]
pub trait TokenRefresher: Send + Sync {
    async fn refresh(&self, token: String) -> Result<String, TokenRefreshError>;
}

/// How a session ended.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum SessionEnd {
    /// `Session::close` was called.
    Closed,
    /// The relay connection ended and could not be restored within 60 s.
    ConnectionLost {
        close_code: Option<u32>,
        reason: String,
    },
    /// The token expired while the refresher kept failing.
    TokenExpired,
}

impl From<RustSessionEnd> for SessionEnd {
    fn from(end: RustSessionEnd) -> Self {
        match end {
            RustSessionEnd::Closed => Self::Closed,
            RustSessionEnd::ConnectionLost(close) => Self::ConnectionLost {
                close_code: close.code,
                reason: close.reason,
            },
            RustSessionEnd::TokenExpired => Self::TokenExpired,
            _ => Self::ConnectionLost {
                close_code: None,
                reason: "unknown session end".to_string(),
            },
        }
    }
}

/// Connects to a relay (`moqt://` QUIC, `https://` WebTransport, `wss://`
/// WebSocket). With `token_refresher`, it refreshes the token before `exp`.
#[uniffi::export(async_runtime = "tokio")]
pub async fn connect(
    url: String,
    options: ConnectOptions,
    token_refresher: Option<Arc<dyn TokenRefresher>>,
) -> Result<Arc<Session>, MoqError> {
    #[cfg(target_os = "android")]
    if matches!(
        options.certificate_verification,
        None | Some(CertificateVerification::System)
    ) {
        crate::android::require_initialized()?;
    }
    let refresh_token = match token_refresher {
        Some(refresher) => {
            if options.token.is_none() {
                return Err(MoqError::invalid_argument(
                    "a token refresher needs a token",
                ));
            }
            let refresher = refresher.clone();
            Some(RefreshToken::new(move |token| {
                let refresher = refresher.clone();
                async move {
                    refresher
                        .refresh(token)
                        .await
                        .map_err(|error| anyhow::anyhow!("{error}"))
                }
            }))
        }
        None => None,
    };
    let options = RustConnectOptions {
        token: options.token,
        refresh_token,
        certificate_verification: options
            .certificate_verification
            .map(CertificateVerification::into_rust)
            .unwrap_or_default(),
        versions: Vec::new(),
    };
    let session = moq_wasm::connect(&url, options)
        .await
        .map_err(connect_error)?;
    let handle = tokio::runtime::Handle::try_current().map_err(|_| MoqError::Other {
        reason: "connect must run inside a tokio runtime".to_string(),
    })?;
    let context = SessionContext::new(handle, &session);
    Ok(Arc::new(Session {
        inner: RuntimeValue::new(Arc::new(session), context),
    }))
}

/// Which objects a subscription starts with (`FilterType`).
#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum SubscribeFilter {
    LargestObject,
    NextGroupStart,
}

/// Options of `Session::subscribe`.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct SubscribeOptions {
    /// `None` is `LargestObject`.
    #[uniffi(default = None)]
    pub filter: Option<SubscribeFilter>,
    #[uniffi(default = true)]
    pub forward: bool,
    /// The Subscriber Priority (draft-14 §7.1), lower is sent first.
    #[uniffi(default = 128)]
    pub priority: u8,
    /// The DELIVERY TIMEOUT; `None` has every object sent.
    #[uniffi(default = None)]
    pub delivery_timeout_ms: Option<u64>,
}

impl SubscribeOptions {
    fn into_rust(self) -> RustSubscribeOptions {
        RustSubscribeOptions {
            filter: match self.filter {
                Some(SubscribeFilter::LargestObject) => FilterType::LargestObject,
                Some(SubscribeFilter::NextGroupStart) => FilterType::NextGroupStart,
                None => RustSubscribeOptions::default().filter,
            },
            forward: self.forward,
            priority: self.priority,
            delivery_timeout: self.delivery_timeout_ms.map(Duration::from_millis),
            rendezvous_timeout: None,
            group_order: GroupOrder::Ascending,
        }
    }
}

/// A relay session that follows GOAWAY and reconnects for up to 60 s,
/// restoring its namespaces and subscriptions.
#[derive(uniffi::Object)]
pub struct Session {
    inner: RuntimeValue<Arc<RustSession>>,
}

impl Session {
    pub(crate) fn rust_session(&self) -> Arc<RustSession> {
        self.inner.get().clone()
    }

    pub(crate) fn context(&self) -> SessionContext {
        self.inner.context().clone()
    }
}

#[uniffi::export]
impl Session {
    /// Waits for the session to end; returns at once if it already has.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn closed(&self) -> SessionEnd {
        SessionEnd::from(self.inner.closed().await)
    }

    /// Closes the session with NO_ERROR; `closed` resolves with
    /// `SessionEnd::Closed`.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn close(&self) {
        self.inner.context().scoped(self.inner.close()).await;
    }

    /// Registers a track this session publishes.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn publish_track(
        &self,
        namespace: Vec<String>,
        name: String,
        options: PublishTrackOptions,
    ) -> Result<Arc<TrackWriter>, MoqError> {
        let writer = self
            .inner
            .context()
            .scoped(
                self.inner
                    .publish_track(&namespace, &name, options.into_rust()),
            )
            .await
            .map_err(publish_track_error)?;
        Ok(Arc::new(TrackWriter::new_session(writer, self.context())))
    }

    /// Subscribes to a track.
    #[uniffi::method(async_runtime = "tokio")]
    pub async fn subscribe(
        &self,
        namespace: Vec<String>,
        name: String,
        options: SubscribeOptions,
    ) -> Result<Arc<Subscription>, MoqError> {
        let subscription = self
            .inner
            .context()
            .scoped(self.inner.subscribe(&namespace, &name, options.into_rust()))
            .await
            .map_err(request_error)?;
        Ok(Arc::new(Subscription::new(subscription, self.context())))
    }

    /// Builds a broadcast in `namespace`, announced by `BroadcastBuilder::announce`.
    /// With `keys`, every object is encrypted; that requires MoQT draft-18.
    #[uniffi::method(default(keys = None))]
    pub fn create_broadcast(
        &self,
        namespace: Vec<String>,
        keys: Option<Arc<KeyRing>>,
    ) -> Result<Arc<BroadcastBuilder>, MoqError> {
        let builder = self.inner.context().enter(|| {
            let builder = moq_wasm::media::create_broadcast(self.inner.get().as_ref(), &namespace);
            match keys {
                Some(keys) => builder.with_keys(keys.keys()).map_err(e2ee_error),
                None => Ok(builder),
            }
        })?;
        Ok(Arc::new(BroadcastBuilder::new(
            builder,
            self.rust_session(),
            self.context(),
        )))
    }

    /// Watches the broadcasts under `prefix`; the stream ends when the
    /// session ends or it is dropped.
    pub fn watch_broadcasts(&self, prefix: Vec<String>) -> Arc<BroadcastWatch> {
        Arc::new(BroadcastWatch::new(
            self.inner.get().clone(),
            prefix,
            self.context(),
        ))
    }
}
