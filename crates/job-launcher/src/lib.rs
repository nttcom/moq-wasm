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
    /// `env` is a local child's environment, a Kubernetes Secret its container
    /// reads as environment, and a Cloud Run execution's container override
    /// environment. A Cloud Run execution's overrides are visible to whoever
    /// can view the execution, so they must never carry a credential that is
    /// sufficient on its own: a bot's binding key only works with its Google
    /// ID token.
    /// Fails when the child process cannot be spawned, the metadata server
    /// does not answer, or the Cloud Run Admin API or the Kubernetes API
    /// refuses the job.
    pub async fn launch(
        &self,
        name: &str,
        args: Vec<String>,
        env: Vec<(String, String)>,
    ) -> Result<()> {
        match self {
            Self::Local { program } => {
                let mut child = tokio::process::Command::new(program)
                    .args(&args)
                    .envs(env)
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
                    .json(&cloud_run_run_body(args, env))
                    .send()
                    .await
                    .with_context(|| format!("cannot run {job}"))?;
                let status = response.status();
                if !status.is_success() {
                    let body = response.text().await.unwrap_or_default();
                    anyhow::bail!("running {job} answered {status}: {body}");
                }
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

#[cfg(test)]
mod tests {
    use super::*;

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
