//! Protocol-neutral storage access. The dispatcher and the transfer manager only know
//! [`Storage`]; each protocol implements it together with its own transfer workers.

mod keys;
mod search;

use std::sync::Arc;

use async_trait::async_trait;

pub use keys::{check_name, child_name, folder_key, parent_prefix, parse_location, renamed_key};
pub(crate) use search::search;
pub use search::{Matcher, SearchChunk};

use crate::config::{Account, AccountKind, Settings};
use crate::s3::{ObjectHead, S3Session};
use crate::secrets::Secret;
use crate::sftp::{SftpSession, SshPaths};
use crate::transfer::{CopyEntry, DownloadJob, Failure, Job, UploadJob};
use crate::{CoreError, Result};

/// One top-level container: an S3 bucket, or a whole SFTP file system (named `""`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketInfo {
    pub name: String,
    /// Unix seconds.
    pub created: Option<i64>,
    pub region: Option<String>,
    /// Folder to open first.
    pub home: Option<String>,
}

/// One object from a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
    /// Unix seconds.
    pub last_modified: Option<i64>,
    /// SFTP: the permissions, as in `ls -l`.
    pub storage_class: Option<String>,
}

/// One UI page of a delimited listing (FIL-7).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// Full common prefixes, e.g. `photos/2026/`.
    pub folders: Vec<String>,
    pub objects: Vec<ObjectInfo>,
    /// Continuation token that starts the next page; `None` when the listing is complete.
    pub next_token: Option<String>,
}

impl Page {
    pub fn len(&self) -> usize {
        self.folders.len() + self.objects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Receives one batch of a recursive listing and whether it is the last; returns false to stop.
pub(crate) type OnObjects<'a> = &'a mut (dyn FnMut(&[ObjectInfo], bool) -> bool + Send);

/// Access to one account. `bucket` is a name from [`Storage::list_buckets`]; keys use `/`
/// separators and folder keys end with `/`.
#[async_trait]
pub(crate) trait Storage: Send + Sync {
    fn account(&self) -> &Account;

    fn settings(&self) -> &Settings;

    /// Same account and secret with new settings (SET-1).
    fn with_settings(&self, settings: Settings) -> Arc<dyn Storage>;

    /// S3-only features (bucket properties, web and presigned URLs); `None` for other protocols.
    fn s3(&self) -> Option<&S3Session> {
        None
    }

    async fn list_buckets(&self) -> Result<Vec<BucketInfo>>;

    async fn list_page(&self, bucket: &str, prefix: &str, start_token: Option<String>, page_size: u32) -> Result<Page>;

    /// Every object below `prefix`, recursively, batch by batch.
    async fn list_flat(&self, bucket: &str, prefix: &str, on_objects: OnObjects<'_>) -> Result<()>;

    async fn head_object(&self, bucket: &str, key: &str) -> Result<ObjectHead>;

    /// Creates folder `key` and missing ancestors; false when it already exists.
    async fn create_folder(&self, bucket: &str, key: &str) -> Result<bool>;

    /// Renames an object or folder; refused when `new_key` is taken. Storage without a native
    /// rename passes the moves that make it up to `queue`, which runs them as tasks.
    async fn rename(
        &self,
        bucket: &str,
        key: &str,
        new_key: &str,
        queue: &mut (dyn FnMut(Vec<CopyEntry>) + Send),
    ) -> Result<()>;

    async fn upload(self: Arc<Self>, job: UploadJob) -> Result<(), Failure>;

    async fn download(self: Arc<Self>, job: DownloadJob) -> Result<(), Failure>;

    /// Copy or Move task within the storage, without data passing this machine.
    async fn copy(self: Arc<Self>, job: Job) -> Result<(), Failure>;

    async fn delete(self: Arc<Self>, job: Job) -> Result<(), Failure>;
}

/// Opens `account` with its secret. No I/O happens until the first request.
pub(crate) fn connect(
    account: Account,
    settings: Settings,
    secret: Secret,
    ssh: &SshPaths,
) -> Result<Arc<dyn Storage>> {
    match (account.kind, secret) {
        (AccountKind::AmazonS3 | AccountKind::S3Compatible, Secret::S3Keys(keys)) => {
            Ok(Arc::new(S3Session::new(account, settings, keys)))
        }
        (AccountKind::Sftp, secret @ (Secret::Password(_) | Secret::Passphrase(_) | Secret::None)) => {
            Ok(Arc::new(SftpSession::new(account, settings, secret, ssh.clone())))
        }
        _ => Err(CoreError::SecretMismatch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_rejects_a_secret_of_another_protocol() {
        let account = Account::new("a", AccountKind::AmazonS3);
        let result = connect(account, Settings::default(), Secret::Password("pw".into()), &SshPaths::default());
        assert!(matches!(result, Err(CoreError::SecretMismatch)));
    }
}
