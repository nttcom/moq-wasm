use crate::scope::{RuntimeHandle, SessionScope};
use moqt::client;
use pyo3::{exceptions::PyStopAsyncIteration, prelude::*};

/// A namespace a peer published (`active`) or withdrew under a prefix this
/// session subscribed to.
#[pyclass(frozen, get_all, module = "moq_wasm")]
#[derive(Clone)]
pub struct NamespaceEvent {
    pub namespace: Vec<String>,
    pub active: bool,
}

#[pyclass(module = "moq_wasm")]
pub struct NamespaceWatch {
    watch: RuntimeHandle<client::NamespaceWatch>,
    scope: SessionScope,
}

impl NamespaceWatch {
    pub(crate) fn new(watch: client::NamespaceWatch, scope: SessionScope) -> Self {
        Self {
            watch: RuntimeHandle::new(watch),
            scope,
        }
    }
}

#[pymethods]
impl NamespaceWatch {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let watch = self.watch.arc();
        self.scope.future_into_py(py, async move {
            loop {
                let Some(event) = watch.next().await else {
                    return Err(PyStopAsyncIteration::new_err("the session closed"));
                };
                // Python receives fields as `str`, so a namespace with a field
                // outside UTF-8 is not reported.
                let Some(fields) = event.namespace.utf8_fields() else {
                    tracing::debug!(track_namespace = %event.namespace, "non-UTF-8 namespace skipped");
                    continue;
                };
                return Ok(NamespaceEvent {
                    namespace: fields.into_iter().map(str::to_string).collect(),
                    active: event.active,
                });
            }
        })
    }

    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let watch = self.watch.arc();
        self.scope.future_into_py(py, async move {
            watch.close().await?;
            Ok(())
        })
    }
}
