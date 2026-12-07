//! Transfer engine (TRF-1..TRF-10): task queue, uploads, downloads, journal, progress, retries.

mod body;
mod conflict;
mod download;
mod journal;
mod manager;
mod plan;
mod retry;
mod upload;

use std::fmt;
use std::path::PathBuf;

use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};

pub use body::RateLimiter;
pub(crate) use journal::Journal;
pub(crate) use manager::{Manager, ManagerHandle, Msg, Restored};
pub use plan::{
    DownloadEntry, MAX_PARTS, MIB, UploadEntry, chunk_size, download_target, numbered_name, part_size, parts,
    upload_entries,
};
pub use retry::{backoff_cap, retryable_response};

pub type TaskId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKind {
    Upload,
    Download,
}

/// `Paused` is shown as "Stopped" in the Tasks tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: TaskId,
    pub kind: TaskKind,
    pub bucket: String,
    pub key: String,
    pub local_path: PathBuf,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskAction {
    Pause,
    Resume,
    Cancel,
    Retry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskAllAction {
    /// Paused → Queued.
    StartAll,
    /// Queued/Running → Paused.
    StopAll,
    /// Every unfinished task → Cancelled.
    CancelAll,
    /// Forget Completed and Cancelled tasks.
    ClearCompleted,
}

/// What to do when a transfer target already exists (TRF-9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Overwrite,
    Skip,
    /// `name (1).ext`, the first free number.
    Rename,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

/// Why a transfer worker stopped without completing.
#[derive(Debug)]
pub(crate) enum Failure {
    Cancelled,
    /// Download target already exists (TRF-9 until the conflict prompt lands in M5).
    Skipped(String),
    Error(String),
}

impl Failure {
    fn error(e: impl fmt::Display) -> Self {
        Self::Error(e.to_string())
    }

    fn sdk<E>(e: SdkError<E>) -> Self
    where
        E: ProvideErrorMetadata + std::error::Error + 'static,
    {
        Self::Error(crate::s3::s3_error(e).to_string())
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Skipped(why) => write!(f, "skipped: {why}"),
            Self::Error(e) => f.write_str(e),
        }
    }
}
