use std::sync::Arc;

use crate::scope::{RuntimeHandle, SessionScope};
use broadcast::TrackDecryption;
use mediapack::loc::{LocObject, LocValue, from_extension_headers};
use moqt::{
    client::{self, ReceivedObject, SubscriptionEvent, UpdateError},
    object::ObjectStatus,
};
use pyo3::{exceptions::PyStopAsyncIteration, prelude::*, types::PyBytes};

use crate::{errors::request_error, location::Location, range_filter::parse_range_filters};

#[pyclass(frozen, module = "moq_wasm")]
pub struct Object {
    #[pyo3(get)]
    group_id: u64,
    #[pyo3(get)]
    subgroup_id: u64,
    #[pyo3(get)]
    object_id: u64,
    #[pyo3(get)]
    status: Option<u8>,
    loc: LocObject,
}

#[pymethods]
impl Object {
    #[getter]
    fn payload<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.loc.payload)
    }

    /// The extension headers as `(id, value)` pairs in the order they came:
    /// an even id carries an integer, an odd one bytes.
    #[getter]
    fn extension_headers<'py>(&self, py: Python<'py>) -> PyResult<Vec<(u64, Bound<'py, PyAny>)>> {
        self.loc
            .extensions
            .iter()
            .map(|extension| {
                let value = match &extension.value {
                    LocValue::Varint(value) => value.into_pyobject(py)?.into_any(),
                    LocValue::Bytes(bytes) => PyBytes::new(py, bytes).into_any(),
                };
                Ok((extension.id, value))
            })
            .collect()
    }

    /// The LOC Timestamp property in µs (draft-ietf-moq-loc-04 §2.3.1):
    /// wall-clock time since the Unix epoch, or media time when a Timescale
    /// property comes with it; None without one.
    #[getter]
    fn timestamp_micros(&self) -> Option<u64> {
        self.loc.timestamp().map(|timestamp| timestamp.micros())
    }
}

impl From<ReceivedObject> for Object {
    fn from(object: ReceivedObject) -> Self {
        Self {
            group_id: object.group_id,
            subgroup_id: object.subgroup_id,
            object_id: object.object_id,
            status: object.status.map(|status| status as u8),
            loc: LocObject {
                extensions: from_extension_headers(&object.extension_headers),
                payload: object.payload,
            },
        }
    }
}

impl Object {
    fn end_of_group(group_id: u64, subgroup_id: u64, object_id: u64) -> Self {
        Self {
            group_id,
            subgroup_id,
            object_id,
            status: Some(ObjectStatus::EndOfGroup as u8),
            loc: LocObject::default(),
        }
    }
}

/// The PUBLISH_DONE that ended a subscription.
#[pyclass(frozen, get_all, module = "moq_wasm")]
pub struct PublishDone {
    /// The PUBLISH_DONE code's name, e.g. `TRACK_ENDED`, the same on every
    /// draft.
    pub code: String,
    pub reason: String,
}

/// A subscription, iterated for its objects until the publisher ends it.
#[pyclass(module = "moq_wasm")]
pub struct Subscription {
    subscription: RuntimeHandle<client::Subscription>,
    scope: SessionScope,
    decryption: Option<TrackDecryption>,
}

impl Subscription {
    pub(crate) fn new(
        subscription: client::Subscription,
        scope: SessionScope,
        decryption: Option<TrackDecryption>,
    ) -> Self {
        Self {
            subscription: RuntimeHandle::new(subscription),
            scope,
            decryption,
        }
    }
}

#[pymethods]
impl Subscription {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.subscription.arc();
        let decryption = self.decryption.clone();
        self.scope.future_into_py(py, async move {
            TrackDecryption::next_decrypted(decryption.as_ref(), || subscription.next())
                .await?
                .map(Object::from)
                .ok_or_else(|| PyStopAsyncIteration::new_err("the track ended"))
        })
    }

    #[getter]
    fn largest(&self) -> Option<Location> {
        self.subscription.largest().map(Location::from)
    }

    fn done<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let done = self.subscription.done();
        self.scope.future_into_py(py, async move {
            Ok(done.await.map(|done| PublishDone {
                code: done.code.name().to_string(),
                reason: done.reason,
            }))
        })
    }

    fn with_end_of_group(&self) -> ObjectsWithEndOfGroup {
        ObjectsWithEndOfGroup {
            subscription: self.subscription.clone(),
            scope: self.scope,
            decryption: self.decryption.clone(),
        }
    }

    fn groups(&self) -> Groups {
        Groups {
            subscription: self.subscription.clone(),
            scope: self.scope,
            decryption: self.decryption.clone(),
        }
    }

    fn set_forward<'py>(&self, py: Python<'py>, forward: bool) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.subscription.arc();
        self.scope.future_into_py(py, async move {
            subscription.set_forward(forward).await?;
            Ok(())
        })
    }

    fn set_priority<'py>(&self, py: Python<'py>, priority: u8) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.subscription.arc();
        self.scope.future_into_py(py, async move {
            subscription.set_priority(priority).await?;
            Ok(())
        })
    }

    #[pyo3(signature = (largest_group = None))]
    fn request_new_group<'py>(
        &self,
        py: Python<'py>,
        largest_group: Option<u64>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.subscription.arc();
        self.scope.future_into_py(py, async move {
            Ok(subscription.request_new_group(largest_group).await?)
        })
    }

    fn update_range_filters<'py>(
        &self,
        py: Python<'py>,
        range_filters: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let filters = parse_range_filters(&range_filters)?;
        let subscription = self.subscription.arc();
        self.scope.future_into_py(py, async move {
            subscription
                .update_range_filters(filters)
                .await
                .map_err(|error| match error {
                    UpdateError::Request(error) => request_error(error),
                    error => anyhow::Error::from(error).into(),
                })
        })
    }

    fn end_before_group<'py>(&self, py: Python<'py>, group_id: u64) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.subscription.arc();
        self.scope.future_into_py(py, async move {
            subscription.end_before_group(group_id).await?;
            Ok(())
        })
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.subscription.arc();
        self.scope.future_into_py(py, async move {
            subscription.close().await?;
            Ok(())
        })
    }
}

#[pyclass(module = "moq_wasm")]
pub struct ObjectsWithEndOfGroup {
    subscription: RuntimeHandle<client::Subscription>,
    scope: SessionScope,
    decryption: Option<TrackDecryption>,
}

#[pymethods]
impl ObjectsWithEndOfGroup {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.subscription.arc();
        let decryption = self.decryption.clone();
        self.scope.future_into_py(py, async move {
            loop {
                return match subscription.next_event().await? {
                    Some(SubscriptionEvent::Object(object)) => {
                        match TrackDecryption::decrypt(decryption.as_ref(), object) {
                            Some(object) => Ok(Object::from(object)),
                            None => continue,
                        }
                    }
                    Some(SubscriptionEvent::EndOfGroup {
                        group_id,
                        subgroup_id,
                        object_id,
                    }) => Ok(Object::end_of_group(group_id, subgroup_id, object_id)),
                    Some(SubscriptionEvent::Reset { .. }) => continue,
                    None => Err(PyStopAsyncIteration::new_err("the track ended")),
                };
            }
        })
    }
}

/// The subgroup streams of a subscription.
#[pyclass(module = "moq_wasm")]
pub struct Groups {
    subscription: RuntimeHandle<client::Subscription>,
    scope: SessionScope,
    decryption: Option<TrackDecryption>,
}

#[pymethods]
impl Groups {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let subscription = self.subscription.arc();
        let scope = self.scope;
        let decryption = self.decryption.clone();
        self.scope.future_into_py(py, async move {
            match subscription.next_group().await? {
                Some(group) => Ok(Group {
                    group_id: group.group_id(),
                    subgroup_id: group.subgroup_id(),
                    group: Arc::new(group),
                    scope,
                    decryption,
                }),
                None => Err(PyStopAsyncIteration::new_err("the track ended")),
            }
        })
    }
}

/// One subgroup stream, iterated for its objects until the publisher
/// finishes it.
#[pyclass(module = "moq_wasm")]
pub struct Group {
    #[pyo3(get)]
    group_id: u64,
    #[pyo3(get)]
    subgroup_id: u64,
    group: Arc<client::Group>,
    scope: SessionScope,
    decryption: Option<TrackDecryption>,
}

#[pymethods]
impl Group {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let group = self.group.clone();
        let decryption = self.decryption.clone();
        self.scope.future_into_py(py, async move {
            TrackDecryption::next_decrypted(decryption.as_ref(), || group.next())
                .await
                .map_err(anyhow::Error::from)?
                .map(Object::from)
                .ok_or_else(|| PyStopAsyncIteration::new_err("the stream ended"))
        })
    }
}
