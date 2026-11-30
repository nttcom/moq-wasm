//! Replays the traces of `response_guard_current`
//! (docs/architecture/moqt/models/response_guard.qnt) on the `ResponseGuard`
//! of a PUBLISH_NAMESPACE a peer sent, and checks after every step that the
//! code is in the state the model is in.
//! `docs/architecture/moqt/models/mbt.sh` generates the traces and runs this.
//!
//! Each model clone is a `PublishNamespaceHandler` clone. The responses sent
//! are the `PUBLISH_NAMESPACE_OK sent` and `PUBLISH_NAMESPACE_ERROR sent`
//! events of the request, compared as counts per response (a step sends at
//! most one). The rejecter the last drop spawns runs before the check: the
//! sessions are in memory and the tokio clock is paused, so a sleep returns
//! only once every task is idle.

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

use serde_json::Value;

use super::{super::publish_namespace_handler::PublishNamespaceHandler, *};
use crate::{
    Session, SessionEvent,
    modules::test_support::{
        CapturedTelemetry, capture_telemetry, in_memory_draft18_sessions,
        model_traces::{Trace, action, boolean, int, map, nondet, tag, traces, var},
        next_event,
    },
};

/// The code the model's `Error` rejects with; the model's `NotSupported` is
/// the rejecter's.
const ERROR_CODE: RequestErrorCode = RequestErrorCode::Unauthorized;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelClone {
    NotCloned,
    Live,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelResponse {
    Ok,
    Error,
    NotSupported,
}

#[derive(Debug)]
struct ModelState {
    action: String,
    /// The clone the action acts on (`cloneHandler`'s original); `h` is
    /// `cloneHandler`'s copy.
    g: Option<String>,
    h: Option<String>,
    r: Option<ModelResponse>,
    clones: HashMap<String, ModelClone>,
    responded: bool,
    strong_count: usize,
    sent: Vec<ModelResponse>,
}

struct Driver {
    _client: Session,
    _server: Session,
    telemetry: CapturedTelemetry,
    track_namespace: String,
    handlers: HashMap<String, PublishNamespaceHandler>,
}

impl Driver {
    async fn new(telemetry: &CapturedTelemetry, index: usize, init: &ModelState) -> Self {
        let (client, server) = in_memory_draft18_sessions().await;
        let track_namespace = format!("trace{index}");
        let publisher = client.publisher();
        let namespace = track_namespace.clone();
        tokio::spawn(async move { publisher.publish_namespace(namespace).await });
        let SessionEvent::PublishNamespace(handler) = next_event(&server).await else {
            panic!("expected PUBLISH_NAMESPACE from the client");
        };
        let first = init
            .clones
            .iter()
            .find(|(_, clone)| **clone == ModelClone::Live)
            .map(|(name, _)| name.clone())
            .expect("the model starts with one live clone");
        Self {
            _client: client,
            _server: server,
            telemetry: telemetry.clone(),
            track_namespace,
            handlers: HashMap::from([(first, handler)]),
        }
    }

    async fn step(&mut self, after: &ModelState) {
        let g = after.g.as_deref().expect("every action picks g");
        match after.action.as_str() {
            "cloneHandler" => {
                let copy = after.h.clone().expect("cloneHandler picks h");
                let handler = self.handlers[g].clone();
                self.handlers.insert(copy, handler);
            }
            "respond" => {
                let handler = &self.handlers[g];
                let result = match after.r.expect("respond picks r") {
                    ModelResponse::Ok => handler.ok().await,
                    ModelResponse::Error => handler.error(ERROR_CODE, "denied".to_string()).await,
                    ModelResponse::NotSupported => panic!("the application never answers it"),
                };
                result.expect("a response the guard sends or skips");
            }
            "dropCheck" => {
                drop(self.handlers.remove(g));
            }
            other => panic!("unknown action {other}"),
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    /// The `Request` every live clone shares; `None` once all are gone.
    fn request(&self) -> Option<&Arc<Request>> {
        self.handlers
            .values()
            .next()
            .map(|handler| &handler.guard.inner)
    }

    fn sent(&self, response: ModelResponse) -> usize {
        let (message, code) = match response {
            ModelResponse::Ok => ("PUBLISH_NAMESPACE_OK sent", None),
            ModelResponse::Error => ("PUBLISH_NAMESPACE_ERROR sent", Some(ERROR_CODE)),
            ModelResponse::NotSupported => (
                "PUBLISH_NAMESPACE_ERROR sent",
                Some(RequestErrorCode::NotSupported),
            ),
        };
        let code = code.map(|code| format!("{code:?}"));
        self.telemetry
            .events(message)
            .iter()
            .filter(|event| event.field("track_namespace") == Some(&self.track_namespace))
            .filter(|event| event.field("error_code") == code.as_deref())
            .count()
    }

    fn check(&self, model: &ModelState) {
        let live: BTreeSet<&String> = model
            .clones
            .iter()
            .filter(|(_, clone)| **clone == ModelClone::Live)
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            self.handlers.keys().collect::<BTreeSet<_>>(),
            live,
            "live clones"
        );
        match self.request() {
            Some(request) => {
                assert_eq!(
                    Arc::strong_count(request),
                    model.strong_count,
                    "strong count"
                );
                let answer = *request.answer.lock().unwrap();
                assert_eq!(answer != Answer::Unanswered, model.responded, "responded");
            }
            None => assert_eq!(model.strong_count, 0, "strong count"),
        }
        for response in [
            ModelResponse::Ok,
            ModelResponse::Error,
            ModelResponse::NotSupported,
        ] {
            let expected = model.sent.iter().filter(|sent| **sent == response).count();
            assert_eq!(self.sent(response), expected, "{response:?} sent");
        }
    }
}

fn response(value: &Value) -> ModelResponse {
    match tag(value) {
        "Ok" => ModelResponse::Ok,
        "Error" => ModelResponse::Error,
        "NotSupported" => ModelResponse::NotSupported,
        other => panic!("unknown Response {other}"),
    }
}

fn clone_state(value: &Value) -> ModelClone {
    match tag(value) {
        "NotCloned" => ModelClone::NotCloned,
        "Live" => ModelClone::Live,
        "Dropped" => ModelClone::Dropped,
        other => panic!("{other} does not occur with LAST_DROP_ATOMIC"),
    }
}

fn name(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

fn model_state(state: &Value) -> ModelState {
    let s = var(state, "s");
    ModelState {
        action: action(state).to_owned(),
        g: nondet(state, "g").map(name),
        h: nondet(state, "h").map(name),
        r: nondet(state, "r").map(response),
        clones: map(&s["clones"])
            .map(|(name_value, clone)| (name(name_value), clone_state(clone)))
            .collect(),
        responded: boolean(&s["responded"]),
        strong_count: usize::try_from(int(&s["strongCount"])).unwrap(),
        sent: s["sent"].as_array().unwrap().iter().map(response).collect(),
    }
}

async fn replay(telemetry: &CapturedTelemetry, index: usize, trace: &Trace) {
    let states: Vec<ModelState> = trace.states.iter().map(model_state).collect();
    let mut driver = Driver::new(telemetry, index, &states[0]).await;
    driver.check(&states[0]);
    for (step, after) in states.iter().enumerate().skip(1) {
        // Identifies the trace file and step of a failing assertion.
        eprintln!("{} step {step}: {}", trace.path.display(), after.action);
        driver.step(after).await;
        driver.check(after);
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
async fn the_code_follows_every_trace_of_the_model() {
    // Arrange
    let (telemetry, _guard) = capture_telemetry();
    let traces = traces();

    // Act / Assert
    for (index, trace) in traces.iter().enumerate() {
        replay(&telemetry, index, trace).await;
    }
}
