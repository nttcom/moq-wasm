use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use pyo3::{conversion::IntoPyObject, exceptions::PyRuntimeError, prelude::*, types::PyDict};
use pyo3_async_runtimes::{
    TaskLocals,
    generic::{self, ContextExt, Runtime},
    tokio::get_runtime,
};
use tokio::task::{JoinError, JoinHandle};

static EXITING: AtomicBool = AtomicBool::new(false);
/// Number of threads inside `while_attachable`. Not a lock, which a forked child
/// could inherit held by a thread that only its parent has.
static ATTACHING: AtomicUsize = AtomicUsize::new(0);

struct Attaching;

impl Attaching {
    fn begin() -> Self {
        ATTACHING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Attaching {
    fn drop(&mut self) {
        ATTACHING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs `f`, which may attach to the interpreter, or returns None once
/// `detach_from_interpreter` ran: attaching to a finalized interpreter panics
/// or crashes the process.
pub(crate) fn while_attachable<R>(f: impl FnOnce() -> R) -> Option<R> {
    let _attaching = Attaching::begin();
    (!EXITING.load(Ordering::SeqCst)).then(f)
}

/// Keeps later `while_attachable` calls from running and waits for the running
/// ones, which may need the GIL. The futures still pending never settle.
#[pyfunction]
fn detach_from_interpreter(py: Python<'_>) {
    EXITING.store(true, Ordering::SeqCst);
    py.detach(|| {
        while ATTACHING.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    });
}

#[pyfunction]
fn forget_threads_of_parent() {
    ATTACHING.store(0, Ordering::SeqCst);
}

pub(crate) fn detach_at_exit(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    py.import("atexit")?.call_method1(
        "register",
        (wrap_pyfunction!(detach_from_interpreter, module)?,),
    )?;
    let os = py.import("os")?;
    // Windows has no fork.
    if os.hasattr("register_at_fork")? {
        let hooks = PyDict::new(py);
        hooks.set_item(
            "after_in_child",
            wrap_pyfunction!(forget_threads_of_parent, module)?,
        )?;
        os.call_method("register_at_fork", (), Some(&hooks))?;
    }
    Ok(())
}

/// Fails once `detach_from_interpreter` ran, as the `asyncio.Future` would never
/// settle.
pub(crate) fn future_into_py<'py, F, T>(py: Python<'py>, future: F) -> PyResult<Bound<'py, PyAny>>
where
    F: Future<Output = PyResult<T>> + Send + 'static,
    T: for<'a> IntoPyObject<'a> + Send + 'static,
{
    if EXITING.load(Ordering::SeqCst) {
        return Err(PyRuntimeError::new_err("the Python interpreter is exiting"));
    }
    generic::future_into_py::<AttachableRuntime, F, T>(py, future)
}

/// The shared tokio runtime with `spawn_blocking`, the only place where
/// `generic::future_into_py` attaches to the interpreter, gated.
struct AttachableRuntime;

impl Runtime for AttachableRuntime {
    type JoinError = JoinError;
    type JoinHandle = JoinHandle<()>;

    fn spawn<F>(future: F) -> Self::JoinHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        get_runtime().spawn(future)
    }

    fn spawn_blocking<F>(report: F) -> Self::JoinHandle
    where
        F: FnOnce() + Send + 'static,
    {
        get_runtime().spawn_blocking(|| {
            while_attachable(report);
        })
    }
}

// No Rust future of this crate awaits a Python awaitable, so the task locals are unused.
impl ContextExt for AttachableRuntime {
    fn scope<F, R>(_locals: TaskLocals, future: F) -> Pin<Box<dyn Future<Output = R> + Send>>
    where
        F: Future<Output = R> + Send + 'static,
    {
        Box::pin(future)
    }

    fn get_task_locals() -> Option<TaskLocals> {
        None
    }
}
