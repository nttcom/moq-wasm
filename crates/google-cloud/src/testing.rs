use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use aws_lc_rs::{
    rand::SystemRandom,
    rsa::KeySize,
    signature::{
        ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair, RSA_PKCS1_SHA256, RsaKeyPair,
    },
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::{BodyExt, Full};
use http_server::HttpServer;
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use reqwest::Url;
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use crate::cloud_storage::{CloudStorageBucket, Endpoint};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

struct StoredObject {
    body: Vec<u8>,
    generation: u64,
}

#[derive(Default)]
struct FakeState {
    objects: HashMap<String, StoredObject>,
}

/// Serves the requests of `CloudStorageBucket` for one bucket from memory.
/// Each object's generation starts at 1 and rises by 1 per write.
pub struct FakeCloudStorage {
    url: Url,
    bucket: String,
    state: Arc<Mutex<FakeState>>,
    _http: HttpServer,
}

impl FakeCloudStorage {
    pub async fn run(bucket: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let handler_bucket = bucket.to_owned();
        let handler_state = state.clone();
        Self {
            url,
            bucket: bucket.to_owned(),
            state,
            _http: HttpServer::run(listener, move |request, _peer| {
                handle(request, handler_bucket.clone(), handler_state.clone())
            }),
        }
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::Emulator(self.url.clone())
    }

    pub fn bucket(&self) -> CloudStorageBucket {
        CloudStorageBucket::new(self.endpoint(), &self.bucket, REQUEST_TIMEOUT).unwrap()
    }

    pub fn put(&self, object: &str, body: impl Into<Vec<u8>>) {
        let mut state = self.state.lock().unwrap();
        let generation = state
            .objects
            .get(object)
            .map_or(1, |stored| stored.generation + 1);
        state.objects.insert(
            object.to_owned(),
            StoredObject {
                body: body.into(),
                generation,
            },
        );
    }

    pub fn body(&self, object: &str) -> Option<Vec<u8>> {
        let state = self.state.lock().unwrap();
        state.objects.get(object).map(|stored| stored.body.clone())
    }

    pub fn generation(&self, object: &str) -> Option<u64> {
        let state = self.state.lock().unwrap();
        state.objects.get(object).map(|stored| stored.generation)
    }
}

/// Accepts connections and never answers on them.
pub struct SilentServer {
    url: Url,
    _accept_handle: JoinHandle<()>,
}

impl SilentServer {
    pub async fn run() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        Self {
            url,
            _accept_handle: tokio::spawn(hold_connections(listener)),
        }
    }

    pub fn url(&self) -> Url {
        self.url.clone()
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::Emulator(self.url())
    }
}

async fn hold_connections(listener: TcpListener) {
    let mut connections = Vec::new();
    loop {
        connections.push(listener.accept().await.unwrap().0);
    }
}

async fn handle(
    request: Request<Incoming>,
    bucket: String,
    state: Arc<Mutex<FakeState>>,
) -> Response<Full<Bytes>> {
    let url = Url::parse(&format!("http://fake{}", request.uri())).unwrap();
    let query = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let objects_path = format!("/storage/v1/b/{bucket}/o/");
    let upload_path = format!("/upload/storage/v1/b/{bucket}/o");
    let method = request.method().clone();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let mut state = state.lock().unwrap();
    let if_generation_match = query("ifGenerationMatch").map(|value| value.parse::<u64>());

    match (method, url.path()) {
        (Method::GET, path) if path.starts_with(&objects_path) => {
            let object = percent_decode(&path[objects_path.len()..]);
            match (state.objects.get(&object), query("alt")) {
                (None, _) => respond(StatusCode::NOT_FOUND, Vec::new()),
                (Some(stored), Some(alt)) if alt == "media" => {
                    let mut response = respond(StatusCode::OK, stored.body.clone());
                    response
                        .headers_mut()
                        .insert("x-goog-generation", stored.generation.into());
                    response
                }
                _ => respond(StatusCode::BAD_REQUEST, Vec::new()),
            }
        }
        (Method::POST, path)
            if path == upload_path && query("uploadType").as_deref() == Some("media") =>
        {
            let Some(object) = query("name") else {
                return respond(StatusCode::BAD_REQUEST, Vec::new());
            };
            let current = state
                .objects
                .get(&object)
                .map_or(0, |stored| stored.generation);
            match if_generation_match {
                Some(Ok(expected)) if expected == current => {
                    state.objects.insert(
                        object,
                        StoredObject {
                            body: body.to_vec(),
                            generation: current + 1,
                        },
                    );
                    respond(StatusCode::OK, Vec::new())
                }
                Some(Ok(_)) => respond(StatusCode::PRECONDITION_FAILED, Vec::new()),
                _ => respond(StatusCode::BAD_REQUEST, Vec::new()),
            }
        }
        _ => respond(StatusCode::NOT_FOUND, Vec::new()),
    }
}

fn percent_decode(segment: &str) -> String {
    let query_value = segment.replace('+', "%2B");
    let url = Url::parse(&format!("http://fake/?name={query_value}")).unwrap();
    url.query_pairs().next().unwrap().1.into_owned()
}

pub struct TestIapKey {
    kid: String,
    pair: EcdsaKeyPair,
}

impl TestIapKey {
    pub fn new(kid: &str) -> Self {
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .unwrap();
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref()).unwrap();
        Self {
            kid: kid.into(),
            pair,
        }
    }

    pub fn jwk(&self) -> Value {
        let point = self.pair.public_key().as_ref();
        json!({
            "kid": self.kid,
            "kty": "EC",
            "crv": "P-256",
            "alg": "ES256",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        })
    }

    pub fn sign(&self, claims: &Value) -> String {
        self.sign_with_header(&json!({ "alg": "ES256", "kid": self.kid }), claims)
    }

    pub fn sign_with_header(&self, header: &Value, claims: &Value) -> String {
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = self
            .pair
            .sign(&SystemRandom::new(), signing_input.as_bytes())
            .unwrap();
        format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature.as_ref())
        )
    }
}

pub struct TestRsaKey {
    kid: String,
    pair: RsaKeyPair,
}

impl TestRsaKey {
    pub fn new(kid: &str) -> Self {
        Self {
            kid: kid.into(),
            pair: RsaKeyPair::generate(KeySize::Rsa2048).unwrap(),
        }
    }

    pub fn jwk(&self) -> Value {
        let public = self.pair.public_key();
        json!({
            "kid": self.kid,
            "kty": "RSA",
            "alg": "RS256",
            "n": URL_SAFE_NO_PAD.encode(public.modulus().big_endian_without_leading_zero()),
            "e": URL_SAFE_NO_PAD.encode(public.exponent().big_endian_without_leading_zero()),
        })
    }

    pub fn sign(&self, claims: &Value) -> String {
        self.sign_with_kid(&self.kid, claims)
    }

    pub fn sign_with_kid(&self, kid: &str, claims: &Value) -> String {
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(json!({ "alg": "RS256", "kid": kid }).to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let mut signature = vec![0; self.pair.public_modulus_len()];
        self.pair
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                signing_input.as_bytes(),
                &mut signature,
            )
            .unwrap();
        format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature))
    }
}

fn respond(status: StatusCode, body: Vec<u8>) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    response
}
