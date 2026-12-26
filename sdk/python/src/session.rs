use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use moqt::{
    AuthorizationTokenSource, CertificateVerification, ClientConfig, Endpoint, NATIVE, TrackName,
    TrackNamespace, Version,
    client::{self, FetchError, GroupStartOptions, SubscribeOptions},
    object::GroupOrder,
    subscribe::FilterType,
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};

use broadcast::Broadcast;

use crate::{
    e2ee,
    errors::{CloseInfo, TransportStats, publish_track_error, request_error},
    fetch::Fetch,
    location::Location,
    media_broadcast::{MediaBroadcast, publish_track_options},
    namespace_watch::NamespaceWatch,
    range_filter::parse_range_filters,
    scope::SessionScope,
    subscription::Subscription,
    track_writer::TrackWriter,
};

/// Connects to a relay: `moqt://` for raw QUIC, `https://` for WebTransport, `wss://` for WebSocket.
/// The session follows the relay's GOAWAY by itself, presenting the latest
/// token given to `connect` or `refresh_token`. With `refreshes_token`, it
/// also reconnects when the relay closes it for an expired token; without it,
/// that close ends the session and `refresh_token` fails.
#[pyfunction]
#[pyo3(signature = (url, *, verify_certificate = true, token = None, refreshes_token = false, versions = None))]
pub fn connect(
    py: Python<'_>,
    url: String,
    verify_certificate: bool,
    token: Option<String>,
    refreshes_token: bool,
    versions: Option<Vec<String>>,
) -> PyResult<Bound<'_, PyAny>> {
    let versions = Version::offered(versions.as_deref())
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let token = token.map(|token| Arc::new(Mutex::new(token)));
    let scope = SessionScope::new(token.as_ref());
    scope.future_into_py(py, async move {
        let authorization_token = token.clone().map(AuthorizationTokenSource::shared);
        // quinn binds the endpoint's socket through the ambient runtime, which this future runs on.
        let endpoint = Endpoint::<NATIVE>::create_client(&ClientConfig {
            certificate_verification: CertificateVerification::native_roots_or_disabled(
                verify_certificate,
            ),
            authorization_token,
            versions,
            ..ClientConfig::default()
        })?;
        let session = endpoint.connect(&url).await?.await?;
        Ok(Session {
            session: Arc::new(client::Session::new(session)),
            token,
            refreshes_token,
            scope,
        })
    })
}

fn filter_type(filter: &str) -> PyResult<FilterType> {
    match filter {
        "largest_object" => Ok(FilterType::LargestObject),
        "next_group_start" => Ok(FilterType::NextGroupStart),
        other => Err(PyValueError::new_err(format!(
            "unknown subscribe filter: {other}"
        ))),
    }
}

fn seconds(name: &str, seconds: Option<f64>) -> PyResult<Option<Duration>> {
    seconds
        .map(|seconds| {
            Duration::try_from_secs_f64(seconds)
                .map_err(|_| PyValueError::new_err(format!("invalid {name}: {seconds}")))
        })
        .transpose()
}

fn group_start_options(
    priority: Option<u8>,
    delivery_timeout: Option<f64>,
    rendezvous_timeout: Option<f64>,
    group_order: &str,
    range_filters: &[Bound<'_, PyAny>],
) -> PyResult<GroupStartOptions> {
    let defaults = GroupStartOptions::default();
    Ok(GroupStartOptions {
        priority: priority.unwrap_or(defaults.priority),
        delivery_timeout: seconds("delivery_timeout", delivery_timeout)?,
        rendezvous_timeout: seconds("rendezvous_timeout", rendezvous_timeout)?,
        group_order: match group_order {
            "ascending" => GroupOrder::Ascending,
            "descending" => GroupOrder::Descending,
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown group order: {other}"
                )));
            }
        },
        range_filters: parse_range_filters(range_filters)?,
    })
}

#[pyclass(module = "moq_wasm")]
pub struct Session {
    session: Arc<client::Session>,
    token: Option<Arc<Mutex<String>>>,
    /// Whether `refresh_token` may replace `token`.
    refreshes_token: bool,
    scope: SessionScope,
}

#[pymethods]
impl Session {
    fn watch_namespaces<'py>(
        &self,
        py: Python<'py>,
        prefix: Vec<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let session = self.session.clone();
        let scope = self.scope;
        self.scope.future_into_py(py, async move {
            let watch = session
                .watch_namespaces(&prefix)
                .await
                .map_err(request_error)?;
            Ok(NamespaceWatch::new(watch, scope))
        })
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        namespace, name, *, filter = "largest_object", forward = true, priority = None,
        delivery_timeout = None, rendezvous_timeout = None, group_order = "ascending",
        keys = None, range_filters = Vec::new()
    ))]
    fn subscribe<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
        name: String,
        filter: &str,
        forward: bool,
        priority: Option<u8>,
        delivery_timeout: Option<f64>,
        rendezvous_timeout: Option<f64>,
        group_order: &str,
        keys: Option<PyRef<'_, e2ee::KeyRing>>,
        range_filters: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let delivery = group_start_options(
            priority,
            delivery_timeout,
            rendezvous_timeout,
            group_order,
            &range_filters,
        )?;
        let decryption = e2ee::decryption(keys.as_deref(), &self.session, &namespace, &name)?;
        let options = SubscribeOptions {
            filter: filter_type(filter)?,
            forward,
            priority: delivery.priority,
            delivery_timeout: delivery.delivery_timeout,
            rendezvous_timeout: delivery.rendezvous_timeout,
            group_order: delivery.group_order,
            range_filters: delivery.range_filters,
        };
        let session = self.session.clone();
        let scope = self.scope;
        self.scope.future_into_py(py, async move {
            let subscription = session
                .subscribe(&namespace, &name, options)
                .await
                .map_err(request_error)?;
            Ok(Subscription::new(subscription, scope, decryption))
        })
    }

    #[pyo3(signature = (
        namespace, name, new_group_after, *, priority = None, delivery_timeout = None,
        rendezvous_timeout = None, group_order = "ascending", keys = None,
        range_filters = Vec::new()
    ))]
    #[allow(clippy::too_many_arguments)]
    fn subscribe_group_start<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
        name: String,
        new_group_after: u64,
        priority: Option<u8>,
        delivery_timeout: Option<f64>,
        rendezvous_timeout: Option<f64>,
        group_order: &str,
        keys: Option<PyRef<'_, e2ee::KeyRing>>,
        range_filters: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = group_start_options(
            priority,
            delivery_timeout,
            rendezvous_timeout,
            group_order,
            &range_filters,
        )?;
        let decryption = e2ee::decryption(keys.as_deref(), &self.session, &namespace, &name)?;
        let session = self.session.clone();
        let scope = self.scope;
        self.scope.future_into_py(py, async move {
            let subscription = session
                .subscribe_group_start(&namespace, &name, new_group_after, options)
                .await
                .map_err(request_error)?;
            Ok(Subscription::new(subscription, scope, decryption))
        })
    }

    #[pyo3(signature = (namespace, name, start, end, *, keys = None, range_filters = Vec::new()))]
    #[allow(clippy::too_many_arguments)]
    fn fetch<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
        name: String,
        start: Location,
        end: Location,
        keys: Option<PyRef<'_, e2ee::KeyRing>>,
        range_filters: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let decryption = e2ee::decryption(keys.as_deref(), &self.session, &namespace, &name)?;
        let range_filters = parse_range_filters(&range_filters)?;
        let session = self.session.clone();
        let scope = self.scope;
        self.scope.future_into_py(py, async move {
            let fetch = session
                .fetch_filtered(&namespace, &name, start.into(), end.into(), range_filters)
                .await
                .map_err(|error| match error {
                    FetchError::Request(error) => request_error(error),
                    error => anyhow::Error::from(error).into(),
                })?;
            Ok(Fetch::new(fetch, scope, decryption))
        })
    }

    fn track_status<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
        name: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let session = self.session.clone();
        self.scope.future_into_py(py, async move {
            let largest = session
                .track_status(&namespace, &name)
                .await
                .map_err(request_error)?;
            Ok(largest.map(Location::from))
        })
    }

    #[pyo3(signature = (
        namespace, name, *, priority = None, delivery_timeout = None, rendezvous_timeout = None,
        group_order = "ascending", keys = None, range_filters = Vec::new()
    ))]
    #[allow(clippy::too_many_arguments)]
    fn subscribe_current_group<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
        name: String,
        priority: Option<u8>,
        delivery_timeout: Option<f64>,
        rendezvous_timeout: Option<f64>,
        group_order: &str,
        keys: Option<PyRef<'_, e2ee::KeyRing>>,
        range_filters: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = group_start_options(
            priority,
            delivery_timeout,
            rendezvous_timeout,
            group_order,
            &range_filters,
        )?;
        let decryption = e2ee::decryption(keys.as_deref(), &self.session, &namespace, &name)?;
        let session = self.session.clone();
        let scope = self.scope;
        self.scope.future_into_py(py, async move {
            let subscription = session
                .subscribe_current_group(&namespace, &name, options)
                .await
                .map_err(request_error)?;
            Ok(Subscription::new(subscription, scope, decryption))
        })
    }

    fn announce<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let session = self.session.clone();
        self.scope.future_into_py(py, async move {
            session.announce(&namespace).await.map_err(request_error)?;
            Ok(())
        })
    }

    #[pyo3(signature = (namespace, *, keys = None))]
    fn media_broadcast(
        &self,
        namespace: Vec<String>,
        keys: Option<PyRef<'_, e2ee::KeyRing>>,
    ) -> PyResult<MediaBroadcast> {
        let keys = keys.map(|keys| keys.keys());
        let broadcast = self.scope.spawning(|| match keys {
            Some(keys) => Broadcast::with_keys(&self.session, namespace, keys),
            None => Ok(Broadcast::new(&self.session, namespace)),
        });
        let broadcast = broadcast.map_err(e2ee::py_error)?;
        Ok(MediaBroadcast::new(broadcast, self.scope))
    }

    #[getter]
    fn version(&self) -> &'static str {
        e2ee::version_name(self.session.version())
    }

    fn unannounce<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let session = self.session.clone();
        self.scope.future_into_py(py, async move {
            session.unannounce(&namespace).await?;
            Ok(())
        })
    }

    fn end_track<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
        name: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let session = self.session.clone();
        self.scope.future_into_py(py, async move {
            session
                .original_publisher()
                .end_track(&TrackNamespace::from(namespace), &TrackName::from(name))
                .await?;
            Ok(())
        })
    }

    #[pyo3(signature = (namespace, name, *, retention_seconds, publish, datagram, priority))]
    #[allow(clippy::too_many_arguments)]
    fn publish_track<'py>(
        &self,
        py: Python<'py>,
        namespace: Vec<String>,
        name: String,
        retention_seconds: f64,
        publish: bool,
        datagram: bool,
        priority: u8,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = publish_track_options(retention_seconds, publish, datagram, priority)?;
        let session = self.session.clone();
        let scope = self.scope;
        self.scope.future_into_py(py, async move {
            let writer = session
                .publish_track(&namespace, &name, options)
                .await
                .map_err(publish_track_error)?;
            Ok(TrackWriter::new(writer, scope))
        })
    }

    /// `moqt::Session::refresh_token`. Fails for a session connected without
    /// a token or without `refreshes_token`.
    fn refresh_token<'py>(&self, py: Python<'py>, token: String) -> PyResult<Bound<'py, PyAny>> {
        if self.token.is_none() {
            return Err(PyRuntimeError::new_err(
                "the session was connected without a token",
            ));
        }
        if !self.refreshes_token {
            return Err(PyRuntimeError::new_err(
                "the session was connected without refreshes_token",
            ));
        }
        let session = self.session.clone();
        let read_claims = auth_token::token_claims_reader();
        self.scope.future_into_py(py, async move {
            session.refresh_token(token, read_claims).await?;
            Ok(())
        })
    }

    fn closed<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let closed = self.session.closed();
        self.scope
            .future_into_py(py, async move { Ok(CloseInfo::from(closed.await)) })
    }

    fn transport_stats(&self) -> TransportStats {
        let bytes = self.session.transferred_bytes();
        TransportStats {
            sent_bytes: bytes.sent,
            received_bytes: bytes.received,
        }
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let session = self.session.clone();
        self.scope.future_into_py(py, async move {
            session.close().await;
            Ok(())
        })
    }
}
