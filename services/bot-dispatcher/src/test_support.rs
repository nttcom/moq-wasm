use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use anyhow::Result;
use app_registry::testing::TemporaryRegistryFile;
use auth_token::key_digest;
use google_cloud::{IdTokenVerifier, MetadataToken, testing::TestRsaKey};
use http_server::testing::StubServer;
use hyper::StatusCode;
use serde_json::json;
use url::Url;

use crate::{
    bot_types::BotTypes,
    bots::Bots,
    signer::BotTokenSigner,
    store::{BotAuth, BotStore},
};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
const TEST_TYPES: &str = r#"{"recorder": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                         "args": ["record"], "grace_seconds": 30, "max_seconds": 60, "max_running": 2, "max_running_per_app": 2,
                         "options": {"layout": ["combined", "per-track"], "composite": [true, false],
                                     "format": ["mp4", "moq"]}},
            "agent": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                      "grace_seconds": 30, "max_seconds": 60, "max_running": 2, "max_running_per_app": 2},
            "transcriber": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                            "grace_seconds": 30, "max_seconds": 60, "max_running": 2, "max_running_per_app": 2,
                            "choices": [
                              {"id": "haas-ja", "label": "Haas-ja (GPU)", "options": {"asr": "haas-ja"}},
                              {"id": "haas-ja-intended", "label": "Haas-ja intended (GPU)",
                               "options": {"asr": "haas-ja", "style": "intended"}}
                            ]}}"#;
const ID_TOKEN_AUDIENCE: &str = "http://bot-dispatcher.test";
const SERVICE_ACCOUNT: &str = "bot@project.iam.gserviceaccount.com";
const ID_TOKEN_EXPIRES_AT: u64 = 1_800_000_600;

pub(crate) fn parse_types(text: &str) -> Result<BotTypes> {
    BotTypes::parse(text, &Arc::new(MetadataToken::new(reqwest::Client::new())))
}

pub(crate) fn temporary_store() -> BotStore {
    let dir = std::env::temp_dir().join(format!(
        "bot-dispatcher-store-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    BotStore::open(&Url::from_directory_path(dir).unwrap()).unwrap()
}

pub(crate) struct TestBots {
    pub(crate) bots: Bots,
    pub(crate) store: BotStore,
    pub(crate) _registry: TemporaryRegistryFile,
}

pub(crate) fn test_bots() -> TestBots {
    test_bots_with_id_tokens(None)
}

pub(crate) fn test_bots_with_id_tokens(id_tokens: Option<IdTokenVerifier>) -> TestBots {
    test_bots_over(temporary_store(), id_tokens)
}

pub(crate) fn test_bots_over(store: BotStore, id_tokens: Option<IdTokenVerifier>) -> TestBots {
    let types = parse_types(TEST_TYPES).unwrap();
    let registry = TemporaryRegistryFile::new();
    registry.put(&json!([{ "appId": "app", "secret": "app-secret", "isRelay": false }]));
    let bots = Bots::new(
        types,
        store.clone(),
        Some(BotTokenSigner::new(registry.reader(), None)),
        id_tokens,
        "http://bot-dispatcher.test".to_string(),
    );
    TestBots {
        bots,
        store,
        _registry: registry,
    }
}

pub(crate) struct TestIdTokens {
    key: TestRsaKey,
    server: StubServer,
}

impl TestIdTokens {
    pub(crate) async fn new() -> Self {
        let key = TestRsaKey::new("k1");
        let server =
            StubServer::run(StatusCode::OK, json!({ "keys": [key.jwk()] }).to_string()).await;
        Self { key, server }
    }

    pub(crate) fn verifier(&self) -> IdTokenVerifier {
        verifier(&self.server)
    }

    pub(crate) fn token(&self) -> String {
        self.key.sign(&json!({
            "iss": "https://accounts.google.com",
            "aud": ID_TOKEN_AUDIENCE,
            "exp": ID_TOKEN_EXPIRES_AT,
            "email": SERVICE_ACCOUNT,
            "email_verified": true,
        }))
    }
}

fn verifier(server: &StubServer) -> IdTokenVerifier {
    IdTokenVerifier::new(
        Url::parse(&format!("{}/keys", server.url())).unwrap(),
        ID_TOKEN_AUDIENCE.to_string(),
        vec![SERVICE_ACCOUNT.to_string()],
    )
    .unwrap()
}

pub(crate) fn launch_token_answer() -> String {
    let now = auth_token::unix_now();
    json!({ "appId": "app", "isRelay": false,
            "claims": { "appId": "app", "bots": "", "iat": now, "exp": now + 60 } })
    .to_string()
}

pub(crate) async fn give_bot_key(store: &BotStore, id: &str, key: &str) {
    let mut record = store.read(id).await.unwrap().unwrap();
    record.auth = BotAuth::Key {
        key_sha256: key_digest(key),
    };
    store.write(&record).await.unwrap();
}
