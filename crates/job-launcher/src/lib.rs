mod kubernetes;

use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use google_cloud::{MetadataToken, identity_token};
use serde_json::{Value, json};
use telemetry_otlp::{Dependency, Outcome, counted_dependency_call};

pub use kubernetes::KubernetesApi;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CLOUD_RUN_SERVICE_START_TIMEOUT: Duration = Duration::from_secs(30);
const ERROR_BODY_CHARS: usize = 200;

/// A launch the API or the service answered with a failure status, told apart
/// from one that never got an answer.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct Answered {
    status: reqwest::StatusCode,
    message: String,
}

/// The one check of a launch's answer, so that `launch` sees every failure
/// status. The error reads `{what} answered {status}: {body}`, with at most
/// `body_chars` characters of the body.
async fn check_status(
    response: reqwest::Response,
    what: &str,
    body_chars: usize,
) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    let body: String = body.chars().take(body_chars).collect();
    let message = format!("{what} answered {status}: {body}");
    Err(Answered { status, message }.into())
}

/// Starts one job without waiting for it: as a child process locally, as an
/// execution of a Cloud Run Job whose container arguments are replaced by the
/// given ones, as a Cloud Run service request that holds one bot for the life
/// of the request, or as a Kubernetes Job whose first container gets them
/// appended.
#[derive(Clone)]
pub enum JobLauncher {
    Local {
        program: PathBuf,
    },
    CloudRun {
        /// `projects/<project>/locations/<region>/jobs/<job>`
        job: String,
        client: reqwest::Client,
        /// Its service account needs `run.jobs.runWithOverrides` on `job`.
        metadata_token: Arc<MetadataToken>,
    },
    CloudRunService {
        /// The service's base URL, also the ID-token audience. The caller's
        /// service account needs `run.routes.invoke`.
        url: String,
        client: reqwest::Client,
    },
    Kubernetes {
        /// The `batch/v1` Job to create; `metadata.generateName` comes
        /// before the launch's name.
        job: Value,
        /// Its service account needs to create Jobs and Secrets and to
        /// delete Jobs in its namespace.
        api: KubernetesApi,
    },
}

impl JobLauncher {
    /// A launcher of `job` in the cluster this process runs in. Fails when
    /// the manifest has no `metadata` object or no first container.
    pub fn kubernetes(job: Value) -> Result<Self> {
        kubernetes::job_manifest(&job, "", Vec::new(), false)?;
        Ok(Self::Kubernetes {
            job,
            api: KubernetesApi::in_cluster(),
        })
    }

    /// `name` tells the launcher's jobs apart and names the Kubernetes Job,
    /// so it must be lowercase letters, digits and `-`.
    /// `env` is a local child's environment, a Kubernetes Secret its container
    /// reads as environment, and a Cloud Run execution's container override
    /// environment, or a Cloud Run service request's JSON body. A Cloud Run
    /// execution's overrides are visible to whoever can view the execution,
    /// so they must never carry a credential that is sufficient on its own: a
    /// bot's binding key only works with its Google ID token. A Cloud Run
    /// service launch still uses that binding key.
    /// Fails when the child process cannot be spawned, the metadata server
    /// does not answer, the Cloud Run service does not answer within 30 s, or
    /// the Cloud Run Admin API or the Kubernetes API refuses the job.
    pub async fn launch(
        &self,
        name: &str,
        args: Vec<String>,
        env: Vec<(String, String)>,
    ) -> Result<()> {
        counted_dependency_call(
            Dependency::JobLauncher,
            self.start(name, args, env),
            |started| match started {
                Ok(()) => Outcome::Ok,
                Err(error) => match error.downcast_ref::<Answered>() {
                    Some(answer) if answer.status.is_client_error() => Outcome::Refused,
                    _ => Outcome::Error,
                },
            },
        )
        .await
    }

    async fn start(&self, name: &str, args: Vec<String>, env: Vec<(String, String)>) -> Result<()> {
        match self {
            Self::Local { program } => {
                let mut child = tokio::process::Command::new(program)
                    .args(&args)
                    .envs(env)
                    .spawn()
                    .with_context(|| format!("cannot start {}", program.display()))?;
                tokio::spawn(async move {
                    match child.wait().await {
                        Ok(status) => tracing::info!(exit_status = %status, "job exited"),
                        Err(error) => tracing::warn!(%error, "cannot wait for the job"),
                    }
                });
            }
            Self::CloudRun {
                job,
                client,
                metadata_token,
            } => {
                let token = metadata_token
                    .bearer_token()
                    .await
                    .context("cannot get a token from the metadata server")?;
                let response = client
                    .post(format!("https://run.googleapis.com/v2/{job}:run"))
                    .timeout(REQUEST_TIMEOUT)
                    .bearer_auth(token)
                    .json(&cloud_run_run_body(args, env))
                    .send()
                    .await
                    .with_context(|| format!("cannot run {job}"))?;
                check_status(response, &format!("running {job}"), usize::MAX).await?;
            }
            Self::CloudRunService { url, client } => {
                let token = identity_token(client, url)
                    .await
                    .context("cannot get an ID token from the metadata server")?;
                let response = cloud_run_service_request(url, client, &token, args, env).await?;
                tokio::spawn(drain_cloud_run_service(response));
            }
            Self::Kubernetes { job, api } => api.create_job(job, name, args, env).await?,
        }
        Ok(())
    }
}

fn cloud_run_run_body(args: Vec<String>, env: Vec<(String, String)>) -> Value {
    let mut container = json!({ "args": args });
    if !env.is_empty() {
        container["env"] = env
            .into_iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
    }
    json!({ "overrides": { "containerOverrides": [container] } })
}

fn cloud_run_service_body(args: Vec<String>, env: Vec<(String, String)>) -> Value {
    json!({
        "args": args,
        "env": env.into_iter().collect::<BTreeMap<_, _>>(),
    })
}

async fn cloud_run_service_request(
    url: &str,
    client: &reqwest::Client,
    token: &str,
    args: Vec<String>,
    env: Vec<(String, String)>,
) -> Result<reqwest::Response> {
    let request = client
        .post(format!("{url}/run"))
        .bearer_auth(token)
        .json(&cloud_run_service_body(args, env));
    let response = tokio::time::timeout(CLOUD_RUN_SERVICE_START_TIMEOUT, request.send())
        .await
        .with_context(|| {
            format!(
                "{url} did not answer within {} s",
                CLOUD_RUN_SERVICE_START_TIMEOUT.as_secs()
            )
        })?
        .with_context(|| format!("cannot launch on {url}"))?;
    check_status(response, url, ERROR_BODY_CHARS).await
}

async fn drain_cloud_run_service(response: reqwest::Response) {
    match response.text().await {
        Ok(body) => {
            for line in body.lines() {
                if let Some(code) = line.strip_prefix("exited ")
                    && let Ok(exit_code) = code.trim().parse::<i32>()
                {
                    tracing::debug!(exit_code, "bot exited");
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "cannot read the bot's Cloud Run service stream");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        pin::Pin,
        sync::Mutex,
        task::{Context, Poll},
    };

    use http_body_util::BodyExt;
    use http_server::HttpServer;
    use hyper::{
        HeaderMap, Method, Request, Response, StatusCode,
        body::{Body, Bytes, Frame, Incoming},
    };
    use tokio::{
        net::TcpListener,
        sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    };

    use super::*;

    type Chunk = Result<Frame<Bytes>, Infallible>;

    struct ChannelBody {
        receiver: UnboundedReceiver<Chunk>,
    }

    impl Body for ChannelBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            self.receiver.poll_recv(cx)
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Call {
        method: Method,
        uri: String,
        headers: HeaderMap,
        body: Value,
    }

    struct FakeService {
        url: String,
        calls: Arc<Mutex<Vec<Call>>>,
        senders: Arc<Mutex<Vec<UnboundedSender<Chunk>>>>,
        _http: HttpServer,
    }

    impl FakeService {
        async fn run(status: StatusCode, first_chunk: &'static str, keep_open: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let calls = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&calls);
            let senders = Arc::new(Mutex::new(Vec::new()));
            let kept_senders = Arc::clone(&senders);
            let http = HttpServer::run(listener, move |request: Request<Incoming>, _peer| {
                let recorded = Arc::clone(&recorded);
                let kept_senders = Arc::clone(&kept_senders);
                async move {
                    let (parts, body) = request.into_parts();
                    let body = body.collect().await.unwrap().to_bytes();
                    recorded.lock().unwrap().push(Call {
                        method: parts.method,
                        uri: parts.uri.to_string(),
                        headers: parts.headers,
                        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                    });
                    let (sender, receiver) = unbounded_channel();
                    sender
                        .send(Ok(Frame::data(Bytes::from_static(first_chunk.as_bytes()))))
                        .unwrap();
                    if keep_open {
                        kept_senders.lock().unwrap().push(sender);
                    }
                    let mut response = Response::new(ChannelBody { receiver });
                    *response.status_mut() = status;
                    response
                }
            });
            Self {
                url,
                calls,
                senders,
                _http: http,
            }
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        fn send(&self, chunk: &'static str) {
            for sender in self.senders.lock().unwrap().iter() {
                sender
                    .send(Ok(Frame::data(Bytes::from_static(chunk.as_bytes()))))
                    .unwrap();
            }
        }

        fn finish(&self) {
            self.senders.lock().unwrap().clear();
        }
    }

    #[tokio::test]
    async fn a_service_launch_returns_at_the_response_head_and_drains_the_stream() {
        // Arrange
        let service = FakeService::run(StatusCode::OK, "started\n", true).await;
        let client = reqwest::Client::new();

        // Act
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            cloud_run_service_request(
                &service.url,
                &client,
                "id-token",
                vec!["bot".to_string()],
                Vec::new(),
            ),
        )
        .await
        .expect("returns before the stream ends")
        .unwrap();
        let drain = tokio::spawn(drain_cloud_run_service(response));
        service.send("exited 0\n");
        service.finish();
        drain.await.unwrap();

        // Assert
        assert_eq!(service.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_busy_service_launch_fails_with_its_status() {
        // Arrange
        let service = FakeService::run(StatusCode::CONFLICT, "bot already running", false).await;
        let client = reqwest::Client::new();

        // Act
        let result =
            cloud_run_service_request(&service.url, &client, "id-token", Vec::new(), Vec::new())
                .await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("409"), "{error}");
        assert!(error.contains("bot already running"), "{error}");
    }

    #[tokio::test]
    async fn a_service_launch_posts_its_args_and_env_in_the_body() {
        // Arrange
        let service = FakeService::run(StatusCode::OK, "started\nexited 0\n", false).await;
        let client = reqwest::Client::new();
        let args = vec!["bot".to_string(), "--flag".to_string()];
        let env = vec![(
            "BOT_DISPATCHER_BOT_BINDING_KEY".to_string(),
            "binding-key".to_string(),
        )];

        // Act
        let response = cloud_run_service_request(&service.url, &client, "id-token", args, env)
            .await
            .unwrap();
        drain_cloud_run_service(response).await;

        // Assert
        let calls = service.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, Method::POST);
        assert_eq!(calls[0].uri, "/run");
        assert_eq!(calls[0].headers["authorization"], "Bearer id-token");
        assert_eq!(
            calls[0].body,
            json!({
                "args": ["bot", "--flag"],
                "env": { "BOT_DISPATCHER_BOT_BINDING_KEY": "binding-key" },
            })
        );
        assert!(
            calls[0]
                .headers
                .values()
                .all(|value| !value.to_str().unwrap_or_default().contains("binding-key"))
        );
    }

    #[test]
    fn a_cloud_run_override_carries_its_environment() {
        // Arrange
        let args = vec!["bot".to_string()];
        let env = vec![(
            "BOT_DISPATCHER_BOT_BINDING_KEY".to_string(),
            "binding-key".to_string(),
        )];

        // Act
        let body = cloud_run_run_body(args, env);

        // Assert
        assert_eq!(
            body,
            json!({
                "overrides": {
                    "containerOverrides": [{
                        "args": ["bot"],
                        "env": [{
                            "name": "BOT_DISPATCHER_BOT_BINDING_KEY",
                            "value": "binding-key",
                        }],
                    }],
                },
            })
        );
    }

    #[test]
    fn a_cloud_run_override_without_environment_keeps_only_its_args() {
        // Arrange
        let args = vec!["bot".to_string()];

        // Act
        let body = cloud_run_run_body(args, Vec::new());

        // Assert
        assert_eq!(
            body,
            json!({ "overrides": { "containerOverrides": [{ "args": ["bot"] }] } })
        );
    }
}
