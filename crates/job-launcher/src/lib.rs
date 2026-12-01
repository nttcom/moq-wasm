mod kubernetes;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use google_cloud::MetadataToken;
use serde_json::{Value, json};

pub use kubernetes::KubernetesApi;

/// Starting an execution answers once the job is accepted; a request that
/// takes this long is stuck.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Starts one job without waiting for it: as a child process locally, as an
/// execution of a Cloud Run Job whose container arguments are replaced by the
/// given ones, or as a Kubernetes Job whose first container gets them appended.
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
    /// `secret_env` is a local child's environment and, for a Kubernetes Job,
    /// a Secret its container reads as environment. A Cloud Run execution's
    /// overrides are visible to whoever can view the execution, so they never
    /// carry it.
    /// Fails when the child process cannot be spawned, the metadata server
    /// does not answer, or the Cloud Run Admin API or the Kubernetes API
    /// refuses the job.
    pub async fn launch(
        &self,
        name: &str,
        args: Vec<String>,
        secret_env: Vec<(String, String)>,
    ) -> Result<()> {
        match self {
            Self::Local { program } => {
                let mut child = tokio::process::Command::new(program)
                    .args(&args)
                    .envs(secret_env)
                    .spawn()
                    .with_context(|| format!("cannot start {}", program.display()))?;
                tokio::spawn(async move {
                    match child.wait().await {
                        Ok(status) => tracing::info!(%status, "job exited"),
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
                    .json(&json!({ "overrides": { "containerOverrides": [{ "args": args }] } }))
                    .send()
                    .await
                    .with_context(|| format!("cannot run {job}"))?;
                let status = response.status();
                if !status.is_success() {
                    let body = response.text().await.unwrap_or_default();
                    anyhow::bail!("running {job} answered {status}: {body}");
                }
            }
            Self::Kubernetes { job, api } => api.create_job(job, name, args, secret_env).await?,
        }
        Ok(())
    }
}
