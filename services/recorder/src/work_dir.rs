use std::path::{Path as LocalPath, PathBuf};

/// Work directory of one job for a recording, kept apart from the other jobs
/// launched for the same recording.
pub(crate) fn job_work_dir(root: &LocalPath, id: &str, job: &str) -> PathBuf {
    root.join(id).join(job)
}

/// Removes a job's work directory, and its recording directory when no other
/// job still uses it.
pub(crate) async fn remove_work_dir(work_dir: &LocalPath) {
    if let Err(error) = tokio::fs::remove_dir_all(work_dir).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(file_path = %work_dir.display(), %error, "cannot remove the work directory");
    }
    if let Some(parent) = work_dir.parent()
        && let Err(error) = tokio::fs::remove_dir(parent).await
        && !matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
        )
    {
        tracing::warn!(file_path = %parent.display(), %error, "cannot remove the parent work directory");
    }
}
