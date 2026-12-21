use std::sync::Arc;

use crate::scope::SessionScope;
use broadcast::BroadcastTrackWriter;
use bytes::Bytes;
use mediapack::loc::{LocExtension, to_extension_headers};
use moqt::{client, object::ExtensionHeaders};
use pyo3::{exceptions::PyTypeError, prelude::*, types::PyBytes};

#[derive(Clone)]
enum Writer {
    Session(Arc<client::TrackWriter>),
    Broadcast(Arc<BroadcastTrackWriter>),
}

/// A track this session publishes through its origin or an encrypted
/// broadcast, which numbers and caches what is written and answers the
/// track's SUBSCRIBEs and FETCHes.
#[pyclass(module = "moq_wasm")]
pub struct TrackWriter {
    writer: Writer,
    scope: SessionScope,
}

impl TrackWriter {
    pub(crate) fn new(writer: client::TrackWriter, scope: SessionScope) -> Self {
        Self {
            writer: Writer::Session(Arc::new(writer)),
            scope,
        }
    }

    pub(crate) fn new_broadcast(writer: BroadcastTrackWriter, scope: SessionScope) -> Self {
        Self {
            writer: Writer::Broadcast(Arc::new(writer)),
            scope,
        }
    }
}

#[pymethods]
impl TrackWriter {
    #[pyo3(signature = (payload, *, new_group = false, extension_headers = None))]
    fn write<'py>(
        &self,
        py: Python<'py>,
        payload: Vec<u8>,
        new_group: bool,
        extension_headers: Option<Vec<(u64, Bound<'py, PyAny>)>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let extension_headers = match extension_headers {
            Some(headers) => extension_headers_from_py(headers)?,
            None => ExtensionHeaders::default(),
        };
        let writer = self.writer.clone();
        self.scope.future_into_py(py, async move {
            let result = match writer {
                Writer::Session(writer) => {
                    writer
                        .write(Bytes::from(payload), new_group, extension_headers)
                        .await?
                }
                Writer::Broadcast(writer) => {
                    writer
                        .write(Bytes::from(payload), new_group, extension_headers)
                        .await?
                }
            };
            Ok(result)
        })
    }

    fn write_group<'py>(&self, py: Python<'py>, payload: Vec<u8>) -> PyResult<Bound<'py, PyAny>> {
        let writer = self.writer.clone();
        self.scope.future_into_py(py, async move {
            let result = match writer {
                Writer::Session(writer) => writer.write_group(Bytes::from(payload)).await?,
                Writer::Broadcast(writer) => writer.write_group(Bytes::from(payload)).await?,
            };
            Ok(result)
        })
    }

    fn next_subscriber<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let writer = self.writer.clone();
        self.scope.future_into_py(py, async move {
            let subscribed = match writer {
                Writer::Session(writer) => writer.next_subscriber().await,
                Writer::Broadcast(writer) => writer.next_subscriber().await,
            };
            Ok(subscribed)
        })
    }
}

fn extension_headers_from_py(headers: Vec<(u64, Bound<'_, PyAny>)>) -> PyResult<ExtensionHeaders> {
    let mut extensions = Vec::with_capacity(headers.len());
    for (id, value) in headers {
        if let Ok(int) = value.extract::<u64>() {
            extensions.push(LocExtension::varint(id, int));
        } else if let Ok(bytes) = value.cast::<PyBytes>() {
            extensions.push(LocExtension::bytes(
                id,
                Bytes::copy_from_slice(bytes.as_bytes()),
            ));
        } else {
            return Err(PyTypeError::new_err(format!(
                "extension header {id} must be an int or bytes"
            )));
        }
    }
    Ok(to_extension_headers(&extensions))
}
