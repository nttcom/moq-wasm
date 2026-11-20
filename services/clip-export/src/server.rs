use std::sync::Arc;

use broadcast::MoqtTarget;
use http_body_util::{BodyExt, Full, Limited};
use http_server::{HttpServer, allow_any_origin, empty_response, error_response, json_response};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use serde_json::json;
use tokio::net::TcpListener;

use crate::{
    clip::{ClipExportTask, ClipRegistry, ClipReplayTask},
    program::Program,
};

/// `POST /clips` starts the export of a `Program` and answers its id and
/// broadcast namespace; `GET /clips/<id>` answers its state, and
/// `POST /clips/<id>/play` plays an exported clip again.
pub(crate) struct ClipExportServer {
    _http: HttpServer,
}

struct ServerState {
    target: MoqtTarget,
    clips_namespace: Vec<String>,
    registry: ClipRegistry,
}

impl ClipExportServer {
    pub(crate) fn run(
        listener: TcpListener,
        target: MoqtTarget,
        clips_namespace: Vec<String>,
    ) -> Self {
        let state = Arc::new(ServerState {
            target,
            clips_namespace,
            registry: ClipRegistry::default(),
        });
        Self {
            _http: HttpServer::run(listener, move |request, _| handle(request, state.clone())),
        }
    }
}

type JsonResponse = Response<Full<Bytes>>;

/// A program carries its graphics as RGBA, far past `http_server`'s JSON
/// limit: a full-width lower third alone is about 1 MB in Base64.
const MAX_PROGRAM_BYTES: usize = 32 * 1024 * 1024;

async fn read_program(body: Incoming) -> Option<Program> {
    let bytes = Limited::new(body, MAX_PROGRAM_BYTES)
        .collect()
        .await
        .ok()?
        .to_bytes();
    serde_json::from_slice(&bytes).ok()
}

async fn handle(request: Request<Incoming>, state: Arc<ServerState>) -> JsonResponse {
    let (head, body) = request.into_parts();
    let path: Vec<&str> = head
        .uri
        .path()
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let response = match (&head.method, path.as_slice()) {
        (&Method::OPTIONS, _) => empty_response(StatusCode::NO_CONTENT),
        (&Method::GET, ["healthz"]) => json_response(StatusCode::OK, &json!({ "status": "ok" })),
        (&Method::POST, ["clips"]) => match read_program(body).await {
            Some(program) if !program.segments.is_empty() => {
                let task = ClipExportTask::run(
                    program,
                    &state.clips_namespace,
                    state.target.clone(),
                    state.registry.clone(),
                );
                json_response(
                    StatusCode::ACCEPTED,
                    &json!({ "id": task.id, "namespace": task.namespace.join("/") }),
                )
            }
            _ => error_response(StatusCode::BAD_REQUEST, "invalid_program"),
        },
        (&Method::POST, ["clips", id, "play"]) => {
            let replay = id.parse().ok().and_then(|id| {
                ClipReplayTask::run(id, state.target.clone(), state.registry.clone())
            });
            match replay {
                Some(_) => json_response(StatusCode::ACCEPTED, &json!({ "state": "ready" })),
                None => error_response(StatusCode::CONFLICT, "not_replayable"),
            }
        }
        (&Method::GET, ["clips", id]) => {
            match id.parse().ok().and_then(|id| state.registry.state(id)) {
                Some(clip) => json_response(StatusCode::OK, &clip),
                None => error_response(StatusCode::NOT_FOUND, "not_found"),
            }
        }
        _ => error_response(StatusCode::NOT_FOUND, "not_found"),
    };
    allow_any_origin(response, "GET, POST", "content-type")
}
