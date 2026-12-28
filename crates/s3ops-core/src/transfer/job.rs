//! What the manager hands to a protocol's transfer worker.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use super::TaskInfo;
use super::body::RateLimiter;
use super::conflict::Conflicts;
use super::journal::{Journal, Progress};

/// State every worker shares with the manager.
pub(crate) struct Job {
    pub task: TaskInfo,
    /// Bytes done; deleted objects for Delete tasks.
    pub progress: Arc<AtomicU64>,
    pub cancel: CancellationToken,
    /// Logs a warning prefixed with the task's key.
    pub warn: Arc<dyn Fn(String) + Send + Sync>,
}

pub(crate) struct UploadJob {
    pub job: Job,
    pub limiter: Option<Arc<RateLimiter>>,
    pub conflicts: Conflicts,
}

pub(crate) struct DownloadJob {
    pub job: Job,
    pub limiter: Option<Arc<RateLimiter>>,
    pub conflicts: Conflicts,
    /// Shared with the manager; survives Pause/Resume within a session.
    pub state: Arc<Mutex<Progress>>,
    pub journal: Option<Journal>,
}

impl Deref for UploadJob {
    type Target = Job;

    fn deref(&self) -> &Job {
        &self.job
    }
}

impl DerefMut for UploadJob {
    fn deref_mut(&mut self) -> &mut Job {
        &mut self.job
    }
}

impl Deref for DownloadJob {
    type Target = Job;

    fn deref(&self) -> &Job {
        &self.job
    }
}

impl DerefMut for DownloadJob {
    fn deref_mut(&mut self) -> &mut Job {
        &mut self.job
    }
}
