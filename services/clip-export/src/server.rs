use std::sync::Arc;

use broadcast::MoqtTarget;
use http_body_util::Full;
use http_server::{
    HttpServer, allow_any_origin, empty_response, error_response, json_response, read_json,
};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use serde_json::json;
use tokio::net::TcpListener;

use crate::clip::{ClipExportTask, ClipRegistry, ClipRequest};

/// `POST /clips` starts an export and answers its id and broadcast
/// namespace; `GET /clips/<id>` answers its state.
pub(crate) struct ClipExportServer {
    _http: HttpServer,
}

struct ServerState {
    target: MoqtTarget,
    registry: ClipRegistry,
}

impl ClipExportServer {
    pub(crate) fn run(listener: TcpListener, target: MoqtTarget) -> Self {
        let state = Arc::new(ServerState {
            target,
            registry: ClipRegistry::default(),
        });
        Self {
            _http: HttpServer::run(listener, move |request, _| handle(request, state.clone())),
        }
    }
}

type JsonResponse = Response<Full<Bytes>>;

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
        (&Method::POST, ["clips"]) => match read_json::<ClipRequest, _>(body).await {
            Some(request) => {
                let task =
                    ClipExportTask::run(request, state.target.clone(), state.registry.clone());
                json_response(
                    StatusCode::ACCEPTED,
                    &json!({ "id": task.id, "namespace": task.namespace.join("/") }),
                )
            }
            None => error_response(StatusCode::BAD_REQUEST, "invalid_clip"),
        },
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
