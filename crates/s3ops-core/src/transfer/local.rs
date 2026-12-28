//! Local side of a download, shared by all protocols: the part file and moving it into place.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{ConflictChoice, DownloadJob, Failure};

/// `<target>.s3ops-part`, the file a download is written to until it completes.
pub(crate) fn part_path(target: &Path) -> PathBuf {
    let mut name = OsString::from(target.as_os_str());
    name.push(".s3ops-part");
    PathBuf::from(name)
}

/// Moves the finished part file into place (replacing the target when Overwrite was chosen),
/// unless something appeared there meanwhile.
pub(crate) async fn finish(part: PathBuf, target: PathBuf, overwrite: bool) -> Result<(), Failure> {
    blocking(move || {
        if !overwrite && target.try_exists()? {
            return Ok(Err(Failure::Skipped(format!("{} already exists", target.display()))));
        }
        std::fs::rename(&part, &target)?;
        Ok(Ok(()))
    })
    .await?
}

async fn exists(path: &Path) -> Result<bool, Failure> {
    let path = path.to_owned();
    blocking(move || path.try_exists()).await
}

/// TRF-9: an existing target is overwritten, skipped or the download renamed, as answered.
/// Returns whether the target may be replaced.
pub(crate) async fn replaceable(job: &mut DownloadJob) -> Result<bool, Failure> {
    let target = job.task.local_path.clone();
    if !exists(&target).await? {
        return Ok(false);
    }
    match job.conflicts.ask(target.display().to_string()).await? {
        ConflictChoice::Overwrite => Ok(true),
        ConflictChoice::Skip => Err(Failure::Skipped(format!("{} already exists", target.display()))),
        ConflictChoice::Rename => {
            let renamed = job.conflicts.rename_path(&target).await?;
            // Partial data of a resumed download moves along.
            let (from, to) = (part_path(&target), part_path(&renamed));
            blocking(move || match std::fs::rename(&from, &to) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            })
            .await?;
            job.task.local_path = renamed;
            Ok(false)
        }
    }
}

/// Runs local file access off the async workers.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(Failure::error)?
        .map_err(|e| Failure::Error(format!("local file error: {e}")))
}
