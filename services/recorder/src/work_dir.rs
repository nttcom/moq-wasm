use std::path::{Path as LocalPath, PathBuf};

use anyhow::{Context, Result};

/// Work directory of one job for a recording, kept apart from the other jobs
/// launched for the same recording.
pub(crate) fn job_work_dir(root: &LocalPath, id: &str, job: &str) -> PathBuf {
    root.join(id).join(job)
}

pub(crate) async fn create_work_dir(work_dir: &LocalPath) -> Result<()> {
    tokio::fs::create_dir_all(work_dir)
        .await
        .with_context(|| format!("cannot create {}", work_dir.display()))
}

/// Removes a job's work directory, leaving the recording directory for other
/// jobs of the same recording.
pub(crate) async fn remove_work_dir(work_dir: &LocalPath) {
    if let Err(error) = tokio::fs::remove_dir_all(work_dir).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(file_path = %work_dir.display(), %error, "cannot remove the work directory");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::scratch_dir;

    #[tokio::test]
    async fn removes_only_the_job_directory_and_keeps_the_recording_directory() {
        // Arrange: two jobs of one recording under the work root
        let root = scratch_dir();
        let visual = job_work_dir(&root, "id", "visual");
        let composite = job_work_dir(&root, "id", "composite");
        tokio::fs::create_dir_all(&visual).await.unwrap();
        tokio::fs::create_dir_all(&composite).await.unwrap();

        // Act
        remove_work_dir(&visual).await;

        // Assert: the job directory is gone and its parent remains for the other job
        assert!(!visual.exists());
        assert!(composite.exists());
        assert!(root.join("id").is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
