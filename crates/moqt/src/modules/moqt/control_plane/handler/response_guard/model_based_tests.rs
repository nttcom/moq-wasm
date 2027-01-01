use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

use quint_replay::{Step, replay_all};
use serde::Deserialize;
use tracing::subscriber::DefaultGuard;

use super::{super::publish_namespace_handler::PublishNamespaceHandler, *};
use crate::{
    Session, SessionEvent, TrackNamespace,
    modules::test_support::{
        CapturedTelemetry, capture_telemetry, in_memory_draft18_sessions, next_event,
    },
};

const ERROR_CODE: RequestErrorCode = RequestErrorCode::Unauthorized;
const TRACK_NAMESPACE: &str = "room";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum ModelClone {
    NotCloned,
    Live,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "tag", content = "value")]
enum ModelResponse {
    Ok,
    Error,
    NotSupported,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelState {
    clones: HashMap<String, ModelClone>,
    responded: bool,
    strong_count: usize,
    sent: Vec<ModelResponse>,
}

struct Driver {
    _client: Session,
    _server: Session,
    telemetry: CapturedTelemetry,
    _telemetry_guard: DefaultGuard,
    handlers: HashMap<String, PublishNamespaceHandler>,
}

impl quint_replay::Driver for Driver {
    type State = ModelState;

    async fn new(_index: usize, steps: &[Step<ModelState>]) -> Self {
        let init = &steps[0].state;
        let (telemetry, guard) = capture_telemetry();
        let (client, server) = in_memory_draft18_sessions().await;
        let publisher = client.publisher();
        let namespace = TrackNamespace::from([TRACK_NAMESPACE]);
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
            telemetry,
            _telemetry_guard: guard,
            handlers: HashMap::from([(first, handler)]),
        }
    }

    async fn step(&mut self, _before: &ModelState, step: &Step<ModelState>) {
        let g: String = step.pick("g");
        match step.action.as_str() {
            "cloneHandler" => {
                let copy = step.pick("h");
                let handler = self.handlers[&g].clone();
                self.handlers.insert(copy, handler);
            }
            "respond" => {
                let handler = &self.handlers[&g];
                let result = match step.pick("r") {
                    ModelResponse::Ok => handler.ok().await,
                    ModelResponse::Error => handler.error(ERROR_CODE, "denied".to_string()).await,
                    ModelResponse::NotSupported => panic!("the application never answers it"),
                };
                result.expect("a response the guard sends or skips");
            }
            "dropCheck" => {
                drop(self.handlers.remove(&g));
            }
            other => panic!("unknown action {other}"),
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    async fn check(&mut self, model: &ModelState) {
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

impl Driver {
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
            .filter(|event| event.field("track_namespace") == Some(TRACK_NAMESPACE))
            .filter(|event| event.field("error_code") == code.as_deref())
            .count()
    }
}

#[test]
#[ignore = "replays the traces docs/architecture/moqt/models/mbt.sh generates"]
fn the_code_follows_every_trace_of_the_model() {
    // Act / Assert
    replay_all::<Driver>();
}
