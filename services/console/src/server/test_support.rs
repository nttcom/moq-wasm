use std::{path::PathBuf, sync::Arc};

use app_registry::testing::TemporaryRegistryFile;
use http_server::{HttpServer, bearer_token, testing::RecordedRequest};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{CSRF_HEADER, ConsoleState, run};
use crate::{
    identity::{Caller, Identity},
    projects::Email,
};

pub(super) const RELAY_URL: &str = "https://relay.example.com";

pub(super) const INGEST_HOST: &str = "ingest.example.com";

/// Owner of project `p-1`, which holds `app-1`.
pub(super) const ONE: &str = "one@example.com";

/// Owner of project `p-2`, which holds `app-2`.
pub(super) const TWO: &str = "two@example.com";

/// In no project.
pub(super) const THREE: &str = "three@example.com";

pub(super) struct TestConsole {
    pub(super) base_url: String,
    pub(super) registry_file: TemporaryRegistryFile,
    pub(super) projects_file: TemporaryRegistryFile,
    _server: HttpServer,
}

pub(super) async fn start_console(identity: Identity) -> TestConsole {
    start_console_with_static_dir(identity, None).await
}

pub(super) async fn start_console_with_static_dir(
    identity: Identity,
    static_dir: Option<PathBuf>,
) -> TestConsole {
    start_console_with(identity, static_dir, None, None).await
}

pub(super) async fn start_console_with(
    identity: Identity,
    static_dir: Option<PathBuf>,
    observability_url: Option<&str>,
    recorder_url: Option<&str>,
) -> TestConsole {
    let registry_file = TemporaryRegistryFile::new();
    registry_file.put(&json!([
        { "appId": "app-1", "name": "camera", "secret": "s", "isRelay": false,
          "projectId": "p-1", "createdAt": 1760900000 },
        { "appId": "app-2", "name": "other", "secret": "t", "isRelay": false,
          "projectId": "p-2", "createdAt": 1760900000 },
        { "appId": "relay", "secret": "r", "isRelay": true },
    ]));
    let projects_file = TemporaryRegistryFile::new();
    projects_file.put(&json!([
        { "projectId": "p-1", "name": "camera team", "createdAt": 1760900000,
          "members": [{ "email": ONE, "role": "owner", "addedAt": 1760900000 }] },
        { "projectId": "p-2", "name": "other team", "createdAt": 1760900000,
          "members": [{ "email": TWO, "role": "owner", "addedAt": 1760900000 }] },
    ]));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let mut state = ConsoleState::new(
        identity,
        registry_file.store(),
        projects_file.document_store(),
        static_dir,
        Some(RELAY_URL.into()),
    )
    .with_ingest_host(INGEST_HOST.into());
    if let Some(url) = observability_url {
        state = state.with_observability(url).unwrap();
    }
    if let Some(url) = recorder_url {
        state = state.with_recorder(url).unwrap();
    }
    TestConsole {
        base_url,
        registry_file,
        projects_file,
        _server: run(listener, Arc::new(state)),
    }
}

/// The IAP `sub` the development identity of `email` has.
pub(super) fn sub_of(email: &str) -> String {
    format!("accounts.google.com:{email}")
}

pub(super) fn development(email: &str) -> Identity {
    Identity::Development(Caller {
        sub: sub_of(email),
        email: Email::parse(email).unwrap(),
    })
}

impl TestConsole {
    pub(super) async fn get(&self, path: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("{}{path}", self.base_url))
            .send()
            .await
            .unwrap()
    }

    pub(super) async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> reqwest::Response {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut request = client
            .request(method, format!("{}{path}", self.base_url))
            .header(CSRF_HEADER, "1");
        if let Some(body) = body {
            request = request.json(&body);
        }
        request.send().await.unwrap()
    }

    pub(super) async fn post(&self, path: &str, body: Option<Value>) -> reqwest::Response {
        self.send(reqwest::Method::POST, path, body).await
    }

    pub(super) async fn patch(&self, path: &str, body: Option<Value>) -> reqwest::Response {
        self.send(reqwest::Method::PATCH, path, body).await
    }

    pub(super) async fn delete(&self, path: &str) -> reqwest::Response {
        self.send(reqwest::Method::DELETE, path, None).await
    }
}

pub(super) fn row<'a>(registry: &'a Value, app_id: &str) -> Option<&'a Value> {
    registry
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["appId"] == app_id)
}

pub(super) fn bearer_claims(request: &RecordedRequest) -> serde_json::Map<String, Value> {
    signed_claims(request, "s")
}

pub(super) fn signed_claims(
    request: &RecordedRequest,
    secret: &str,
) -> serde_json::Map<String, Value> {
    let token = bearer_token(&request.headers).unwrap();
    auth_token::verify_signature(token, secret).unwrap();
    auth_token::decode_unverified_payload(token).unwrap()
}
