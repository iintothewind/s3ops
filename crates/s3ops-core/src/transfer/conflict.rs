//! Transfer conflicts (TRF-9): workers ask the manager what to do with an existing target and
//! pick free `name (n).ext` names. Targets of unfinished tasks are claimed so two tasks never
//! rename onto (or download into) the same file or key.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::download::part_path;
use super::manager::Msg;
use super::plan::numbered_name;
use super::{ConflictChoice, Failure, TaskId};

/// Highest ` (n)` tried before giving up.
const MAX_RENAME: u32 = 10_000;

#[derive(Default)]
pub(crate) struct Claims {
    keys: Mutex<HashSet<(String, String)>>,
    paths: Mutex<HashSet<PathBuf>>,
}

impl Claims {
    /// False when another task already claimed it.
    pub fn claim_key(&self, bucket: &str, key: &str) -> bool {
        self.keys
            .lock()
            .expect("claims poisoned")
            .insert((bucket.to_owned(), key.to_owned()))
    }

    pub fn release_key(&self, bucket: &str, key: &str) {
        self.keys
            .lock()
            .expect("claims poisoned")
            .remove(&(bucket.to_owned(), key.to_owned()));
    }

    pub fn claim_path(&self, path: &Path) -> bool {
        self.paths.lock().expect("claims poisoned").insert(path.to_owned())
    }

    pub fn release_path(&self, path: &Path) {
        self.paths.lock().expect("claims poisoned").remove(path);
    }
}

/// A worker's line to the manager for conflict decisions and renames.
pub(crate) struct Conflicts {
    pub task: TaskId,
    pub tx: mpsc::UnboundedSender<Msg>,
    pub claims: Arc<Claims>,
    pub cancel: CancellationToken,
}

impl Conflicts {
    /// Waits for the user's (or the batch's) decision about `path`.
    pub async fn ask(&self, path: String) -> Result<ConflictChoice, Failure> {
        let (reply, answer) = oneshot::channel();
        let _ = self.tx.send(Msg::Conflict {
            id: self.task,
            path,
            reply,
        });
        tokio::select! {
            () = self.cancel.cancelled() => Err(Failure::Cancelled),
            choice = answer => choice.map_err(|_| Failure::Cancelled),
        }
    }

    /// First free `name (n).ext` next to `target` (no file, no partial file, unclaimed); it is
    /// claimed and reported to the manager.
    pub async fn rename_path(&self, target: &Path) -> Result<PathBuf, Failure> {
        let target = target.to_owned();
        let claims = self.claims.clone();
        let found = tokio::task::spawn_blocking(move || {
            let dir = target.parent().unwrap_or(Path::new(""));
            let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
            for n in 1..=MAX_RENAME {
                let candidate = dir.join(numbered_name(&name, n));
                if candidate.try_exists()? || part_path(&candidate).try_exists()? {
                    continue;
                }
                if claims.claim_path(&candidate) {
                    return Ok(Some(candidate));
                }
            }
            Ok::<_, std::io::Error>(None)
        })
        .await
        .map_err(Failure::error)?
        .map_err(|e| Failure::Error(format!("local file error: {e}")))?;
        let path = found.ok_or_else(|| Failure::Error("no free name for Rename".into()))?;
        let _ = self.tx.send(Msg::Renamed {
            id: self.task,
            key: None,
            path: Some(path.clone()),
        });
        Ok(path)
    }

    /// First free `key (n).ext` for which `exists` says no; claimed and reported.
    pub async fn rename_key<F, Fut>(&self, bucket: &str, key: &str, exists: F) -> Result<String, Failure>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<bool, Failure>>,
    {
        for n in 1..=MAX_RENAME {
            let candidate = numbered_name(key, n);
            if !self.claims.claim_key(bucket, &candidate) {
                continue;
            }
            match exists(candidate.clone()).await {
                Ok(false) => {
                    let _ = self.tx.send(Msg::Renamed {
                        id: self.task,
                        key: Some(candidate.clone()),
                        path: None,
                    });
                    return Ok(candidate);
                }
                Ok(true) => self.claims.release_key(bucket, &candidate),
                Err(e) => {
                    self.claims.release_key(bucket, &candidate);
                    return Err(e);
                }
            }
        }
        Err(Failure::Error("no free name for Rename".into()))
    }
}
