use std::sync::{Arc, Mutex};

use aws_lc_rs::{
    rand::SystemRandom,
    rsa::KeySize,
    signature::{
        ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair, RSA_PKCS1_SHA256, RsaKeyPair,
    },
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::BodyExt;
use http_server::{HttpServer, json_response};
use hyper::{StatusCode, header::CONTENT_TYPE};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use crate::ObjectTokens;

/// What the token exchange of a [`FakeTokenExchange`] was sent.
#[derive(Clone)]
pub struct Exchange {
    pub path: String,
    pub content_type: String,
    pub fields: Vec<(String, String)>,
}

/// A metadata server handing out `source-token`, and a token exchange.
pub struct FakeTokenExchange {
    url: String,
    exchanges: Arc<Mutex<Vec<Exchange>>>,
    source_reads: Arc<Mutex<usize>>,
    _server: HttpServer,
}

impl FakeTokenExchange {
    /// Both tokens live an hour; the narrowed one is `scoped-token`.
    pub async fn run() -> Self {
        let answer = json!({ "access_token": "scoped-token", "expires_in": 3600 });
        Self::answering(3600, StatusCode::OK.as_u16(), answer).await
    }

    /// `source-token` lives `source_expires_in` seconds, and the exchange
    /// answers `status` with `answer`.
    pub async fn answering(source_expires_in: u64, status: u16, answer: Value) -> Self {
        let status = StatusCode::from_u16(status).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let exchanges: Arc<Mutex<Vec<Exchange>>> = Arc::default();
        let source_reads = Arc::new(Mutex::new(0));
        let seen = Arc::clone(&exchanges);
        let reads = Arc::clone(&source_reads);
        let server = HttpServer::run(listener, move |request, _| {
            let seen = Arc::clone(&seen);
            let reads = Arc::clone(&reads);
            let answer = answer.clone();
            async move {
                if request.uri().path() == "/metadata" {
                    *reads.lock().unwrap() += 1;
                    let token =
                        json!({ "access_token": "source-token", "expires_in": source_expires_in });
                    return json_response(StatusCode::OK, &token);
                }
                let path = request.uri().path().to_string();
                let content_type = request.headers()[CONTENT_TYPE].to_str().unwrap().into();
                let body = request.into_body().collect().await.unwrap().to_bytes();
                let form = format!("http://form/?{}", String::from_utf8_lossy(&body));
                let fields = Url::parse(&form)
                    .unwrap()
                    .query_pairs()
                    .into_owned()
                    .collect();
                seen.lock().unwrap().push(Exchange {
                    path,
                    content_type,
                    fields,
                });
                json_response(status, &answer)
            }
        });
        Self {
            url,
            exchanges,
            source_reads,
            _server: server,
        }
    }

    /// Tokens for the objects of `bucket`, taken from this fake.
    pub fn tokens(&self, bucket: &str) -> ObjectTokens {
        ObjectTokens::new(Client::new(), bucket.to_string()).with_urls(
            format!("{}/metadata", self.url),
            format!("{}/v1/token", self.url),
        )
    }

    pub fn exchanges(&self) -> Vec<Exchange> {
        self.exchanges.lock().unwrap().clone()
    }

    pub fn source_reads(&self) -> usize {
        *self.source_reads.lock().unwrap()
    }

    /// The condition each exchange narrowed its token with.
    pub fn expressions(&self) -> Vec<String> {
        self.exchanges()
            .iter()
            .flat_map(|exchange| &exchange.fields)
            .filter(|(name, _)| name == "options")
            .map(|(_, options)| {
                let options: Value = serde_json::from_str(options).unwrap();
                let rule = &options["accessBoundary"]["accessBoundaryRules"][0];
                let expression = &rule["availabilityCondition"]["expression"];
                expression.as_str().unwrap().to_string()
            })
            .collect()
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
}

async fn hold_connections(listener: TcpListener) {
    let mut connections = Vec::new();
    loop {
        connections.push(listener.accept().await.unwrap().0);
    }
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
