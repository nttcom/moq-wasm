pub(crate) mod announcement;
pub(crate) mod event_handler;
mod event_loop_task;
pub(crate) mod fetch;
pub(crate) mod namespace_watch;
pub(crate) mod request_error;
mod routes;
pub(crate) mod session;
pub(crate) mod subscription;
pub(crate) mod track_follower;
pub(crate) mod track_watch;
pub(crate) mod track_writer;

use crate::{RequestFailure, modules::moqt::domains};

/// Fails with `InvalidNamespace` when an element contains `/`.
fn join_namespace(namespace: &[impl AsRef<str>]) -> Result<String, RequestFailure> {
    let elements: Vec<&str> = namespace.iter().map(AsRef::as_ref).collect();
    if elements.iter().any(|element| element.contains('/')) {
        return Err(RequestFailure::InvalidNamespace);
    }
    Ok(domains::join_namespace(&elements))
}
