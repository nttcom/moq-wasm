# job-launcher

Fire-and-forget job launcher abstracting local child processes, Google Cloud Run Jobs, Cloud Run services and Kubernetes Jobs behind one `JobLauncher` enum.

> **Workspace crate**: Internal library shared by [`services/recorder`](../../services/recorder/README.md) (launches `recorder composite`) and [`services/bot-dispatcher`](../../services/bot-dispatcher/README.md) (launches room bots). Native-only.

## Usage

Inside an `async fn` returning `anyhow::Result<()>`:

```rust
use std::{path::PathBuf, sync::Arc};
use google_cloud::MetadataToken;
use job_launcher::JobLauncher;

// Local development: spawns a child process
let local = JobLauncher::Local { program: PathBuf::from("./target/debug/recorder") };
let args = |store: &str| {
    ["composite", "--id", "rec-123", "--store", store].map(String::from).to_vec()
};
local.launch("rec-123", args("file:///tmp/recordings"), vec![("RUST_LOG".into(), "info".into())]).await?;

// Production: triggers a Cloud Run Job execution
let client = reqwest::Client::new();
let cloud = JobLauncher::CloudRun {
    job: "projects/my-proj/locations/asia-northeast1/jobs/recorder".into(),
    client: client.clone(),
    metadata_token: Arc::new(MetadataToken::new(client)),
};
cloud.launch("rec-123", args("gs://my-bucket/recordings"), vec![]).await?;

// Kubernetes: creates the Job `recorder-composite-rec-123` in the Pod's own namespace
let job = serde_json::json!({
    "metadata": { "generateName": "recorder-composite-" },
    "spec": { "template": { "spec": {
        "restartPolicy": "Never",
        "containers": [{ "name": "composite", "image": "recorder" }],
    } } },
});
let kubernetes = JobLauncher::kubernetes(job)?;
kubernetes.launch("rec-123", args("gs://my-bucket/recordings"), vec![]).await?;
```

## API

| Item | Role |
| --- | --- |
| `JobLauncher::Local { program }` | Spawns `program` with `args` and `env`, then waits in a detached Tokio task (logs exit status) |
| `JobLauncher::CloudRun { job, client, metadata_token }` | Calls `POST https://run.googleapis.com/v2/{job}:run` with `containerOverrides[0].args` and `containerOverrides[0].env` |
| `JobLauncher::CloudRunService { url, client }` | Calls `POST {url}/run` with a Google ID token for `url` and `{"args", "env"}` in the JSON body; returns at the response head and drains the streamed body in a detached task |
| `JobLauncher::kubernetes(job)` | A launcher that creates the `batch/v1` Job manifest `job` in the cluster and namespace the process runs in, named `metadata.generateName` + `name`, with `args` appended to its first container's |
| `JobLauncher::launch(&self, name, args, env)` | Starts the job and returns once spawned, accepted by Cloud Run or Kubernetes, or the Cloud Run service answers its response head |

## Behavior & caveats

- **Fire-and-forget**: `launch()` returns as soon as the process spawns, the Cloud Run or Kubernetes API accepts the job, or the Cloud Run service answers its response head—invalid job CLI arguments still return `Ok(())` and fail asynchronously inside the job.
- **`name`**: tells the launcher's jobs apart; only `JobLauncher::Kubernetes` uses it, as the end of the Job's name, so pass lowercase letters, digits and `-`.
- **`env` reaches every launcher**: it is a `JobLauncher::Local` child's environment, a Kubernetes Secret of the Job's name that the first container reads as environment and that is deleted with the Job, a `JobLauncher::CloudRun` execution's `containerOverrides[0].env`, and a `JobLauncher::CloudRunService` request body. Cloud Run execution overrides (`args` included) are visible to anyone with view permissions on executions, so never pass a credential there that is sufficient on its own; a bot's binding key is paired with its Google ID token and only binds that token to one bot. A Cloud Run service request body is readable only by the service, but it uses the same binding key. Never pass secrets in `args`.
- **Cloud Run IAM & timeout**: Requires `run.jobs.runWithOverrides` on `job`. API requests time out after 10 s and return an error with HTTP status and response body on non-2xx responses.
- **Cloud Run service IAM & timeout**: Requires `run.routes.invoke` on the service. The request head times out after 30 s and a non-2xx response returns an error with HTTP status and a short body; the streamed body has no timeout because the bot can run for an hour.
- **Kubernetes RBAC**: The Pod's service account needs `create` on `jobs` and `secrets` and `delete` on `jobs` in its namespace. Requests time out after 10 s.

## Further reading

- Architecture: [docs/architecture/job-launcher/architecture.md](../../docs/architecture/job-launcher/architecture.md)
