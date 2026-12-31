use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use crate::{REQUEST_TIMEOUT, check_status};

#[derive(Clone)]
pub struct KubernetesApi {
    url: String,
    service_account_dir: PathBuf,
}

impl KubernetesApi {
    /// The files of the Pod's service account are read at each launch, since
    /// its token rotates.
    pub fn in_cluster() -> Self {
        Self {
            url: "https://kubernetes.default.svc".to_string(),
            service_account_dir: PathBuf::from("/var/run/secrets/kubernetes.io/serviceaccount"),
        }
    }

    pub(crate) async fn create_job(
        &self,
        template: &Value,
        name: &str,
        args: Vec<String>,
        env: Vec<(String, String)>,
    ) -> Result<()> {
        let job = job_manifest(template, name, args, !env.is_empty())?;
        let job_name = job["metadata"]["name"].as_str().unwrap_or_default();
        let namespace = self.read("namespace").await?;
        let token = self.read("token").await?;
        let ca = self.read("ca.crt").await?;
        let client = reqwest::Client::builder()
            .tls_certs_only(reqwest::Certificate::from_pem_bundle(ca.as_bytes())?)
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        let namespace = namespace.trim();
        let token = token.trim();
        let jobs_url = format!("{}/apis/batch/v1/namespaces/{namespace}/jobs", self.url);

        let created = post(&client, token, &jobs_url, &job)
            .await
            .with_context(|| format!("cannot create the Job {job_name}"))?;
        if env.is_empty() {
            return Ok(());
        }
        let secret = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {
                "name": job_name,
                "ownerReferences": [{
                    "apiVersion": "batch/v1",
                    "kind": "Job",
                    "name": job_name,
                    "uid": created["metadata"]["uid"],
                }],
            },
            "stringData": env
                .into_iter()
                .map(|(name, value)| (name, Value::String(value)))
                .collect::<Map<String, Value>>(),
        });
        let secrets_url = format!("{}/api/v1/namespaces/{namespace}/secrets", self.url);
        if let Err(error) = post(&client, token, &secrets_url, &secret).await {
            // The Job's Pod waits for the Secret, so without it the Job would
            // hold its name and never start.
            let delete = client
                .delete(format!(
                    "{jobs_url}/{job_name}?propagationPolicy=Background"
                ))
                .bearer_auth(token)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status);
            if let Err(error) = delete {
                tracing::warn!(%error, "cannot delete the Job whose Secret was not created");
            }
            return Err(error.context(format!("cannot create the Secret of the Job {job_name}")));
        }
        Ok(())
    }

    async fn read(&self, file: &str) -> Result<String> {
        let path = self.service_account_dir.join(file);
        tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {}", path.display()))
    }
}

pub(crate) fn job_manifest(
    template: &Value,
    name: &str,
    args: Vec<String>,
    secret: bool,
) -> Result<Value> {
    let mut job = template.clone();
    let metadata = job
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .context("the Job manifest has no metadata")?;
    let prefix = metadata.remove("generateName");
    let job_name = format!(
        "{}{name}",
        prefix.as_ref().and_then(Value::as_str).unwrap_or_default()
    );
    metadata.insert("name".to_string(), json!(job_name));
    let container = job
        .pointer_mut("/spec/template/spec/containers/0")
        .and_then(Value::as_object_mut)
        .context("the Job manifest has no container")?;
    // Kubernetes expands $(NAME) in args from the container's environment; $$ is its escape.
    list(container, "args")?.extend(
        args.into_iter()
            .map(|arg| Value::String(arg.replace('$', "$$"))),
    );
    if secret {
        list(container, "envFrom")?.push(json!({ "secretRef": { "name": job_name } }));
    }
    Ok(job)
}

fn list<'a>(container: &'a mut Map<String, Value>, field: &str) -> Result<&'a mut Vec<Value>> {
    container
        .entry(field)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .with_context(|| format!("the container's {field} is not a list"))
}

async fn post(client: &reqwest::Client, token: &str, url: &str, body: &Value) -> Result<Value> {
    let response = client
        .post(url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await?;
    let response = check_status(response, url, usize::MAX).await?;
    let text = response.text().await.unwrap_or_default();
    serde_json::from_str(&text).with_context(|| format!("{url} did not answer JSON"))
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use http_body_util::{BodyExt, Full};
    use http_server::HttpServer;
    use hyper::{Method, Request, Response, StatusCode, body::Bytes, body::Incoming};
    use telemetry_otlp::{Dependency, Outcome, testing::take_dependency_calls};
    use tokio::net::TcpListener;

    use super::*;
    use crate::JobLauncher;

    const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBajCCARCgAwIBAgIURqe5eNjmG1JzzO1Gqvdy+xUUO4owCgYIKoZIzj0EAwIw
GjEYMBYGA1UEAwwPdGVzdC1jbHVzdGVyLWNhMCAXDTI2MTEzMDA4MTA0NFoYDzIx
MjYxMTA2MDgxMDQ0WjAaMRgwFgYDVQQDDA90ZXN0LWNsdXN0ZXItY2EwWTATBgcq
hkjOPQIBBggqhkjOPQMBBwNCAARXOvcySD7/nCpJH65aRdrLD2KmCkoTO/ZyzAb3
ofNmWT9cLX99jHIY+fXhArxSt6HEJozQ3n9fkTMzOjOsf7b/ozIwMDAdBgNVHQ4E
FgQURq6Y/wY5pTr4vhBMnD65KvrNGJEwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjO
PQQDAgNIADBFAiBgAOh9dHwOEbKLx3vSfxf9UGPeaZuyjxR14HsOINi6hQIhANmx
RcNGP/3tB+ZWJw/7d6zhDEx/PkjzN9Q4JyUgfut1
-----END CERTIFICATE-----
";

    #[derive(Debug, Clone, PartialEq)]
    struct Call {
        method: Method,
        path: String,
        authorization: String,
        body: Value,
    }

    struct FakeApi {
        api: KubernetesApi,
        calls: Arc<Mutex<Vec<Call>>>,
        _http: HttpServer,
    }

    impl FakeApi {
        async fn run(secrets_status: StatusCode) -> Self {
            static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
            let service_account_dir = std::env::temp_dir().join(format!(
                "job-launcher-service-account-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&service_account_dir).unwrap();
            for (file, content) in [
                ("namespace", "bots\n"),
                ("token", "sa-token\n"),
                ("ca.crt", TEST_CA_PEM),
            ] {
                std::fs::write(service_account_dir.join(file), content).unwrap();
            }
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let calls = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&calls);
            let http = HttpServer::run(listener, move |request: Request<Incoming>, _peer| {
                let recorded = Arc::clone(&recorded);
                async move {
                    let (parts, body) = request.into_parts();
                    let body = body.collect().await.unwrap().to_bytes();
                    let path = parts.uri.to_string();
                    let status = if parts.method == Method::POST && path.ends_with("/secrets") {
                        secrets_status
                    } else {
                        StatusCode::CREATED
                    };
                    recorded.lock().unwrap().push(Call {
                        method: parts.method,
                        path,
                        authorization: parts
                            .headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                    });
                    let mut response = Response::new(Full::new(Bytes::from_static(
                        br#"{"metadata": {"uid": "job-uid"}}"#,
                    )));
                    *response.status_mut() = status;
                    response
                }
            });
            Self {
                api: KubernetesApi {
                    url,
                    service_account_dir,
                },
                calls,
                _http: http,
            }
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Drop for FakeApi {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.api.service_account_dir);
        }
    }

    fn template() -> Value {
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "generateName": "bot-recorder-" },
            "spec": { "template": { "spec": { "containers": [
                { "name": "bot", "image": "recorder", "args": ["bot"] },
            ] } } },
        })
    }

    #[tokio::test]
    async fn a_job_without_secret_environment_is_created_alone() {
        // Arrange
        let fake = FakeApi::run(StatusCode::CREATED).await;

        // Act
        fake.api
            .create_job(
                &template(),
                "0d90e0a9",
                vec!["--bot-id".to_string(), "0d90e0a9".to_string()],
                Vec::new(),
            )
            .await
            .unwrap();

        // Assert
        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].method, Method::POST);
        assert_eq!(calls[0].path, "/apis/batch/v1/namespaces/bots/jobs");
        assert_eq!(calls[0].authorization, "Bearer sa-token");
        assert_eq!(
            calls[0].body["metadata"],
            json!({ "name": "bot-recorder-0d90e0a9" })
        );
        assert_eq!(
            calls[0].body["spec"]["template"]["spec"]["containers"][0],
            json!({ "name": "bot", "image": "recorder", "args": ["bot", "--bot-id", "0d90e0a9"] })
        );
    }

    #[tokio::test]
    async fn secret_environment_goes_into_a_secret_the_job_owns() {
        // Arrange
        let fake = FakeApi::run(StatusCode::CREATED).await;

        // Act
        fake.api
            .create_job(
                &template(),
                "0d90e0a9",
                Vec::new(),
                vec![("BOT_KEY".to_string(), "k".to_string())],
            )
            .await
            .unwrap();

        // Assert: the manifest names the Secret, never its value
        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert_eq!(
            calls[0].body["spec"]["template"]["spec"]["containers"][0]["envFrom"],
            json!([{ "secretRef": { "name": "bot-recorder-0d90e0a9" } }])
        );
        assert!(!calls[0].body.to_string().contains("BOT_KEY"));
        assert_eq!(calls[1].path, "/api/v1/namespaces/bots/secrets");
        assert_eq!(
            calls[1].body,
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {
                    "name": "bot-recorder-0d90e0a9",
                    "ownerReferences": [{
                        "apiVersion": "batch/v1", "kind": "Job",
                        "name": "bot-recorder-0d90e0a9", "uid": "job-uid",
                    }],
                },
                "stringData": { "BOT_KEY": "k" },
            })
        );
    }

    #[tokio::test]
    async fn a_job_whose_secret_is_refused_is_deleted() {
        // Arrange
        let fake = FakeApi::run(StatusCode::FORBIDDEN).await;

        // Act
        let result = fake
            .api
            .create_job(
                &template(),
                "0d90e0a9",
                Vec::new(),
                vec![("BOT_KEY".to_string(), "k".to_string())],
            )
            .await;

        // Assert
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("cannot create the Secret"), "{error}");
        assert!(error.contains("403"), "{error}");
        let last = fake.calls().pop().unwrap();
        assert_eq!(last.method, Method::DELETE);
        assert_eq!(
            last.path,
            "/apis/batch/v1/namespaces/bots/jobs/bot-recorder-0d90e0a9?propagationPolicy=Background"
        );
    }

    #[tokio::test]
    async fn each_launch_is_counted_by_what_the_api_answered() {
        // Arrange
        let created = FakeApi::run(StatusCode::CREATED).await;
        let forbidden = FakeApi::run(StatusCode::FORBIDDEN).await;
        let failing = FakeApi::run(StatusCode::INTERNAL_SERVER_ERROR).await;
        take_dependency_calls();

        // Act
        for fake in [&created, &forbidden, &failing] {
            let launcher = JobLauncher::Kubernetes {
                job: template(),
                api: fake.api.clone(),
            };
            let env = vec![("BOT_KEY".to_string(), "k".to_string())];
            let _ = launcher.launch("0d90e0a9", Vec::new(), env).await;
        }

        // Assert
        assert_eq!(
            take_dependency_calls(),
            [Outcome::Ok, Outcome::Refused, Outcome::Error]
                .map(|outcome| (Dependency::JobLauncher, outcome))
        );
    }

    #[test]
    fn launch_arguments_escape_dollar_signs() {
        // Arrange
        let mut template = template();
        template["spec"]["template"]["spec"]["containers"][0]["args"] =
            json!(["bot", "$(POD_NAME)"]);

        // Act
        let job = job_manifest(
            &template,
            "0d90e0a9",
            vec![
                "--options".to_string(),
                r#"{"stt":"$(GOOGLE_API_KEY)"}"#.to_string(),
                "$".to_string(),
                "$$".to_string(),
            ],
            false,
        )
        .unwrap();

        // Assert: the template's arguments keep Kubernetes expansion; the launch's arguments do not
        assert_eq!(
            job["spec"]["template"]["spec"]["containers"][0]["args"],
            json!([
                "bot",
                "$(POD_NAME)",
                "--options",
                r#"{"stt":"$$(GOOGLE_API_KEY)"}"#,
                "$$",
                "$$$$",
            ])
        );
    }

    #[test]
    fn a_manifest_without_a_container_is_refused() {
        // Arrange
        let template =
            json!({ "metadata": {}, "spec": { "template": { "spec": { "containers": [] } } } });

        // Act
        let result = job_manifest(&template, "name", Vec::new(), false);

        // Assert
        assert!(format!("{:#}", result.unwrap_err()).contains("no container"));
    }
}
