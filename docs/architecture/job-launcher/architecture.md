# `job-launcher` Architecture

`JobLauncher` starts a background job and returns immediately without waiting for completion.

| Backend | Behavior |
| --- | --- |
| `Local` | Spawns a child process locally (development). |
| `CloudRun` | Triggers a Cloud Run Job execution via the Admin API (`jobs:run`), overrides container arguments, and authenticates with the workload's service account (`google-cloud`). |
| `Kubernetes` | Creates a `batch/v1` Job from a manifest in the Pod's own namespace via the Kubernetes API, appends the arguments to the first container's, and authenticates with the Pod's service account (`KubernetesApi`). |

## Kubernetes Jobs
- The Job is named `metadata.generateName` followed by the launch's name, so that the name is known before the Job exists.
- Secret environment goes into a Secret of the Job's name that the container reads through `envFrom`. The Job is created first and owns the Secret, so Kubernetes deletes both together; the Pod waits for the Secret. When the Secret cannot be created, the Job is deleted.
- The service account's token, CA and namespace are read at every launch: the token rotates.

## Security Note
Job arguments are visible to anyone with permission to view job executions or Job manifests. Secret environment never reaches a Cloud Run execution; on Kubernetes it is readable only with permission to read Secrets.

## Callers
- `recorder` — starts `recorder composite`.
- `bot-dispatcher` — starts each bot job.
