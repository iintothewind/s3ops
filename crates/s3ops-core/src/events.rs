//! Messages between the GUI thread and core (docs/design.md §3). Variants are added with the
//! milestone that first uses them.

use std::path::PathBuf;

use uuid::Uuid;

use crate::config::{Account, Settings};
use crate::redact::SecretString;
use crate::s3::{ObjectHead, PropValue, UrlInfo};
use crate::secrets::Secret;
use crate::sftp::HostKey;
use crate::storage::{BucketInfo, Page, SearchChunk};
use crate::transfer::{ConflictChoice, LogLevel, TaskAction, TaskAllAction, TaskId, TaskInfo, TaskKind, TaskState};

/// Correlates a request with its response; the GUI drops responses whose id is stale.
pub type ReqId = u64;

#[derive(Debug)]
pub enum Command {
    /// Make `account` active. Core loads its keys and answers with `AccountReady`,
    /// `NeedMasterPassword` or `AccountError`.
    SetAccount {
        account: Account,
        settings: Settings,
    },
    /// Master password for the account that asked for it.
    Unlock {
        account_id: Uuid,
        password: SecretString,
    },
    /// List buckets of the active account.
    ListBuckets,
    ListPage {
        req_id: ReqId,
        bucket: String,
        prefix: String,
        start_token: Option<String>,
        page_size: u32,
    },
    /// Recursive search under `prefix`; answered by `Search` events until `done`.
    Search {
        req_id: ReqId,
        bucket: String,
        prefix: String,
        pattern: String,
    },
    BucketProps {
        req_id: ReqId,
        bucket: String,
    },
    HeadObject {
        req_id: ReqId,
        bucket: String,
        key: String,
    },
    WebUrls {
        req_id: ReqId,
        bucket: String,
        keys: Vec<String>,
    },
    Presign {
        req_id: ReqId,
        bucket: String,
        key: String,
        expires_s: u32,
    },
    /// Cancels an in-flight request; it then produces no further event.
    CancelRequest {
        req_id: ReqId,
    },
    /// Queue uploads of local files/folders into `bucket`/`prefix` (FIL-2).
    EnqueueUploads {
        bucket: String,
        prefix: String,
        paths: Vec<PathBuf>,
    },
    /// Queue downloads into `target_dir` (FIL-3): `files` as `(key, size)`, and every object
    /// below each of `prefixes`, listed in the background. Local paths are the keys relative
    /// to `root` (the listed folder).
    EnqueueDownloads {
        bucket: String,
        root: String,
        files: Vec<(String, u64)>,
        prefixes: Vec<String>,
        target_dir: PathBuf,
    },
    /// Queue server-side copies of `files` (`(key, size)`), expanding each folder in `prefixes`
    /// by listing it. Dest keys mirror the selection under `dest_prefix`, relative to `root`.
    /// Same bucket only; refused with a log entry when that is violated (see `copy_blocker`).
    /// `as_move` deletes each source once its copy completed.
    EnqueueCopies {
        bucket: String,
        root: String,
        dest_prefix: String,
        files: Vec<(String, u64)>,
        prefixes: Vec<String>,
        as_move: bool,
    },
    /// Queue deletions of the given keys; a key ending in `/` deletes everything below that folder.
    EnqueueDeletes {
        bucket: String,
        keys: Vec<String>,
    },
    /// Create folder `key` (ends in `/`, built by `storage::folder_key`) and missing ancestors; answered by `FolderCreated`.
    CreateFolder { bucket: String, key: String },
    /// Rename item `key` (object or folder prefix ending in `/`) to the single-segment name `name`
    /// (`storage::renamed_key`); on S3 a server-side move of every object involved. Answered by `Renamed`.
    Rename { bucket: String, key: String, name: String },
    /// Answer to `Event::ConflictPrompt` (TRF-9); `apply_all` answers the rest of its batch.
    ResolveConflict {
        prompt_id: u64,
        choice: ConflictChoice,
        apply_all: bool,
    },
    /// Saved Options (SET-1): used by files started from now on.
    UpdateSettings(Settings),
    TaskCtl {
        id: TaskId,
        action: TaskAction,
    },
    TaskCtlAll(TaskAllAction),
    /// ListBuckets with unsaved dialog values (ACC-5). `secret: None` uses the stored secret
    /// of an already unlocked or keyring-backed account.
    /// The user vouches for the key of an `UnknownHostKey` event. Takes effect before commands
    /// sent after it.
    TrustHostKey(HostKey),
    TestConnection {
        req_id: ReqId,
        account: Account,
        settings: Settings,
        secret: Option<Secret>,
    },
}

#[derive(Debug)]
pub enum Event {
    AccountReady {
        account_id: Uuid,
    },
    NeedMasterPassword {
        account_id: Uuid,
        wrong_password: bool,
    },
    AccountError {
        account_id: Uuid,
        message: String,
    },
    Buckets {
        account_id: Uuid,
        result: Result<Vec<BucketInfo>, String>,
    },
    Page {
        req_id: ReqId,
        result: Result<Page, String>,
    },
    Search {
        req_id: ReqId,
        result: Result<SearchChunk, String>,
    },
    BucketProps {
        req_id: ReqId,
        result: Result<Vec<(String, PropValue)>, String>,
    },
    ObjectHead {
        req_id: ReqId,
        result: Result<ObjectHead, String>,
    },
    WebUrls {
        req_id: ReqId,
        result: Result<Vec<UrlInfo>, String>,
    },
    Presigned {
        req_id: ReqId,
        result: Result<String, String>,
    },
    /// A server presented a key nobody has vouched for: the request that connected (`test`:
    /// TestConnection, else ListBuckets) failed and can be sent again after `TrustHostKey`.
    UnknownHostKey {
        key: HostKey,
        test: bool,
    },
    /// `Ok` carries the number of buckets seen.
    ConnectionTested {
        req_id: ReqId,
        result: Result<usize, String>,
    },
    TaskAdded(TaskInfo),
    /// A task's key or local path changed (conflict Rename, TRF-9).
    TaskUpdated(TaskInfo),
    /// A transfer target exists; answer with `Command::ResolveConflict`. One prompt is
    /// outstanding at a time.
    ConflictPrompt {
        prompt_id: u64,
        kind: TaskKind,
        /// Local path (download) or `bucket/key` (upload).
        path: String,
    },
    /// `speed` in bytes/s over the last 5 s.
    TaskProgress {
        id: TaskId,
        bytes_done: u64,
        speed: f64,
    },
    TaskState {
        id: TaskId,
        state: TaskState,
        error: Option<String>,
    },
    TasksRemoved(Vec<TaskId>),
    /// `Ok(true)` = created, `Ok(false)` = already existed (nothing written).
    FolderCreated { bucket: String, key: String, result: Result<bool, String> },
    /// `key` renamed; without a native rename the move tasks run in the transfer manager and
    /// refresh the listing.
    Renamed { bucket: String, key: String, result: Result<(), String> },
    Log {
        level: LogLevel,
        message: String,
    },
}
