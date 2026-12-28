# `job-launcher` Architecture

`JobLauncher` starts a background job and returns immediately without waiting for completion.

| Backend | Behavior |
| --- | --- |
| `Local` | Spawns a child process locally (development). |
| `CloudRun` | Triggers a Cloud Run Job execution via the Admin API (`jobs:run`), overrides container arguments and environment, and authenticates with the workload's service account (`google-cloud`). |
| `CloudRunService` | Sends one `POST {url}/run` request to a Cloud Run service with a Google ID token for `url` as its audience and `args` and `env` in the JSON body. Returns once the service answers with a 2xx response head; a task then reads the streamed body until the bot exits. |
| `Kubernetes` | Creates a `batch/v1` Job from a manifest in the Pod's own namespace via the Kubernetes API, appends the arguments to the first container's, and authenticates with the Pod's service account (`KubernetesApi`). |

## Kubernetes Jobs
- The Job is named `metadata.generateName` followed by the launch's name, so that the name is known before the Job exists.
- Secret environment goes into a Secret of the Job's name that the container reads through `envFrom`. The Job is created first and owns the Secret, so Kubernetes deletes both together; the Pod waits for the Secret. When the Secret cannot be created, the Job is deleted.
- The service account's token, CA and namespace are read at every launch: the token rotates.
- Each launch argument has `$` doubled to `$$`, so Kubernetes does not expand `$(NAME)` in it from the container's environment.

## Security Note
Job arguments and Cloud Run environment overrides are visible to anyone with permission to view job executions or Job manifests. Environment passed to a Cloud Run job must therefore not be sufficient on its own (a bot's binding key only works together with its Google ID token); on Kubernetes it is readable only with permission to read Secrets. A Cloud Run service launch sends its environment in the request body, which only the service receives, but the bot still uses a binding key rather than a sufficient credential on its own.

## Callers
- `recorder` — starts `recorder composite`.
- `bot-dispatcher` — starts each bot job.
