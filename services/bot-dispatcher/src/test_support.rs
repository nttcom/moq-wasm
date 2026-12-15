use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use app_registry::testing::TemporaryRegistryFile;
use aws_lc_rs::{
    rand::SystemRandom,
    rsa::KeySize,
    signature::{KeyPair, RSA_PKCS1_SHA256, RsaKeyPair},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use google_cloud::{IdTokenVerifier, MetadataToken};
use http_server::testing::StubServer;
use hyper::StatusCode;
use serde_json::{Value, json};
use url::Url;

use crate::{bot_types::BotTypes, bots::Bots, signer::BotTokenSigner, store::BotStore};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
const TEST_TYPES: &str = r#"{"recorder": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                         "args": ["record"], "grace_seconds": 30, "max_seconds": 60, "max_running": 2,
                         "options": {"layout": ["combined", "per-track"], "composite": [true, false],
                                     "format": ["mp4", "moq"]}},
            "agent": {"launcher": {"kind": "local", "program": "/usr/bin/true"},
                      "grace_seconds": 30, "max_seconds": 60, "max_running": 2}}"#;
const ID_TOKEN_AUDIENCE: &str = "http://bot-dispatcher.test";
const SERVICE_ACCOUNT: &str = "bot@project.iam.gserviceaccount.com";
const ID_TOKEN_EXPIRES_AT: u64 = 1_800_000_600;

pub(crate) fn temporary_store() -> BotStore {
    let dir = std::env::temp_dir().join(format!(
        "bot-dispatcher-store-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    BotStore::open(&Url::from_directory_path(dir).unwrap()).unwrap()
}

/// `Bots` with two types launched as `/usr/bin/true`, `recorder`, at most two
/// at once, running 60 s at most, with the recorder's options table, and
/// `agent`, without one, for the app `app` of the registry.
pub(crate) struct TestBots {
    pub(crate) bots: Bots,
    pub(crate) store: BotStore,
    _registry: TemporaryRegistryFile,
}

pub(crate) fn test_bots() -> TestBots {
    test_bots_with_id_tokens(None)
}

pub(crate) fn test_bots_with_id_tokens(id_tokens: Option<IdTokenVerifier>) -> TestBots {
    let types = BotTypes::parse(
        TEST_TYPES,
        &Arc::new(MetadataToken::new(reqwest::Client::new())),
    )
    .unwrap();
    let registry = TemporaryRegistryFile::new();
    registry.put(&json!([{ "appId": "app", "secret": "app-secret", "isRelay": false }]));
    let store = temporary_store();
    let bots = Bots::new(
        types,
        store.clone(),
        Some(BotTokenSigner::new(registry.store(), None)),
        id_tokens,
        "http://bot-dispatcher.test".to_string(),
    );
    TestBots {
        bots,
        store,
        _registry: registry,
    }
}

/// A Google ID token verifier over an in-memory JWKS that accepts `verifier`'s
/// service account, and tokens it accepts.
pub(crate) struct TestIdTokens {
    key: RsaKeyPair,
    server: StubServer,
}

impl TestIdTokens {
    pub(crate) async fn new() -> Self {
        let key = RsaKeyPair::generate(KeySize::Rsa2048).unwrap();
        let server = StubServer::run(
            StatusCode::OK,
            json!({ "keys": [rsa_jwk("k1", &key)] }).to_string(),
        )
        .await;
        Self { key, server }
    }

    pub(crate) fn verifier(&self) -> IdTokenVerifier {
        verifier(&self.server)
    }

    pub(crate) fn token(&self) -> String {
        sign_rsa(
            &self.key,
            "k1",
            &json!({
                "iss": "https://accounts.google.com",
                "aud": ID_TOKEN_AUDIENCE,
                "exp": ID_TOKEN_EXPIRES_AT,
                "email": SERVICE_ACCOUNT,
                "email_verified": true,
            }),
        )
    }
}

/// A verifier for `server`'s JWKS, since `IdTokenVerifier` is not cloneable.
fn verifier(server: &StubServer) -> IdTokenVerifier {
    IdTokenVerifier::new(
        Url::parse(&format!("{}/keys", server.url())).unwrap(),
        ID_TOKEN_AUDIENCE.to_string(),
        vec![SERVICE_ACCOUNT.to_string()],
    )
    .unwrap()
}

fn rsa_jwk(kid: &str, key: &RsaKeyPair) -> Value {
    let public = key.public_key();
    json!({
        "kid": kid,
        "kty": "RSA",
        "alg": "RS256",
        "n": URL_SAFE_NO_PAD.encode(public.modulus().big_endian_without_leading_zero()),
        "e": URL_SAFE_NO_PAD.encode(public.exponent().big_endian_without_leading_zero()),
    })
}

fn sign_rsa(key: &RsaKeyPair, kid: &str, payload: &Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(json!({ "alg": "RS256", "kid": kid }).to_string());
    let payload = URL_SAFE_NO_PAD.encode(payload.to_string());
    let signed = format!("{header}.{payload}");
    let mut signature = vec![0; key.public_modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
}

/// The VTS `/verify` answer for the app `app`'s launch token for its whole
/// root, signed now and living a minute.
pub(crate) fn launch_token_answer() -> String {
    let now = auth_token::unix_now();
    json!({ "appId": "app", "isRelay": false,
            "claims": { "appId": "app", "bots": "", "iat": now, "exp": now + 60 } })
    .to_string()
}
