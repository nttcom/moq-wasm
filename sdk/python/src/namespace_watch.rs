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
            match watch.next().await {
                Some(event) => Ok(NamespaceEvent {
                    namespace: event.namespace,
                    active: event.active,
                }),
                None => Err(PyStopAsyncIteration::new_err("the session closed")),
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
