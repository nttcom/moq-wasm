use std::sync::Arc;

use crate::scope::SessionScope;
use broadcast::TrackDecryption;
use moqt::client;
use pyo3::{exceptions::PyStopAsyncIteration, prelude::*};

use crate::subscription::Object;

/// The objects of one FETCH response that carry a payload, in order.
#[pyclass(module = "moq_wasm")]
pub struct Fetch {
    fetch: Arc<client::Fetch>,
    scope: SessionScope,
    decryption: Option<TrackDecryption>,
}

impl Fetch {
    pub(crate) fn new(
        fetch: client::Fetch,
        scope: SessionScope,
        decryption: Option<TrackDecryption>,
    ) -> Self {
        Self {
            fetch: Arc::new(fetch),
            scope,
            decryption,
        }
    }
}

#[pymethods]
impl Fetch {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let fetch = self.fetch.clone();
        let decryption = self.decryption.clone();
        self.scope.future_into_py(py, async move {
            loop {
                match fetch.next().await.map_err(anyhow::Error::from)? {
                    Some(object) => {
                        if let Some(object) = TrackDecryption::decrypt(decryption.as_ref(), object)
                        {
                            return Ok(Object::from(object));
                        }
                    }
                    None => return Err(PyStopAsyncIteration::new_err("the response ended")),
                }
            }
        })
    }
}
