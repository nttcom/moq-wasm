use super::task_steps::TaskSteps;

/// Where the model-based test of
/// `docs/architecture/moqt/models/client_routes.qnt` stops the client route
/// task: the code after a stop is the model action that runs up to the next
/// stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RouteStep {
    /// Before `session.receive_event().await`.
    Waiting,
    /// `pass_handlers` copied the handler list; `first` and `second` are the
    /// handler ids in order, `u64::MAX` when absent.
    Snapshot { first: u64, second: u64 },
    /// One custom `EventHandler::handle(event)` is about to be called.
    Handler { id: u64 },
    /// Before `OriginalPublisher::handle(event).await`.
    BeforeOrigin,
    /// Before `NamespaceWatchers::handle(event).await`.
    BeforeWatchers,
    /// Before `Routes::answer(event).await`.
    BeforeAnswer,
}

/// Lets the route task pass until `hold`.
pub(crate) type RouteSteps = TaskSteps<RouteStep>;
