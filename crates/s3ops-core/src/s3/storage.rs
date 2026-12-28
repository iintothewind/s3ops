//! [`Storage`] for S3: browsing delegates to [`S3Session`], transfers to the S3 workers.

use std::sync::Arc;

use async_trait::async_trait;

use super::copy::ObjectCopy;
use super::delete::Deletion;
use super::download::Download;
use super::upload::Upload;
use super::{ObjectHead, S3Session};
use crate::config::{Account, Settings};
use crate::storage::{BucketInfo, OnObjects, Page, Storage};
use crate::transfer::{CopyEntry, DownloadJob, Failure, Job, UploadJob};
use crate::{CoreError, Result};

#[async_trait]
impl Storage for S3Session {
    fn account(&self) -> &Account {
        self.account()
    }

    fn settings(&self) -> &Settings {
        self.settings()
    }

    fn with_settings(&self, settings: Settings) -> Arc<dyn Storage> {
        Arc::new(self.with_settings(settings))
    }

    fn s3(&self) -> Option<&S3Session> {
        Some(self)
    }

    async fn list_buckets(&self) -> Result<Vec<BucketInfo>> {
        self.list_buckets().await
    }

    async fn list_page(&self, bucket: &str, prefix: &str, start_token: Option<String>, page_size: u32) -> Result<Page> {
        self.list_page(bucket, prefix, start_token, page_size).await
    }

    async fn list_flat(&self, bucket: &str, prefix: &str, on_objects: OnObjects<'_>) -> Result<()> {
        self.list_flat(bucket, prefix, on_objects).await
    }

    async fn head_object(&self, bucket: &str, key: &str) -> Result<ObjectHead> {
        self.head_object(bucket, key).await
    }

    async fn create_folder(&self, bucket: &str, key: &str) -> Result<bool> {
        self.create_folder(bucket, key).await
    }

    /// S3 has no rename: it is a server-side Move of every object involved (one for a file, all
    /// below the prefix for a folder); each move task deletes its own source. A failure after
    /// some folders' pages were queued leaves those moves running (as with Copy & Paste).
    async fn rename(
        &self,
        bucket: &str,
        key: &str,
        new_key: &str,
        queue: &mut (dyn FnMut(Vec<CopyEntry>) + Send),
    ) -> Result<()> {
        let folder = key.ends_with('/');
        // Refuse to clobber: an exact object for files (see `first_object`), anything below for folders.
        if let Some((k, _)) = self.first_object(bucket, new_key).await?
            && (folder || k == new_key)
        {
            return Err(CoreError::Refused(format!("{bucket}/{new_key} already exists.")));
        }
        if folder {
            let mut moved = 0usize;
            self.list_flat(bucket, key, &mut |objects, _| {
                let entries: Vec<CopyEntry> = objects
                    .iter()
                    .map(|o| CopyEntry {
                        dest_key: format!("{new_key}{}", o.key.strip_prefix(key).unwrap_or(&o.key)),
                        key: o.key.clone(),
                        size: o.size,
                    })
                    .collect();
                moved += entries.len();
                queue(entries);
                true
            })
            .await?;
            if moved == 0 {
                return Err(CoreError::Refused(format!(
                    "Nothing to rename: {bucket}/{key} has no objects."
                )));
            }
        } else {
            let size = match self.first_object(bucket, key).await? {
                Some((k, s)) if k == key => s,
                _ => return Err(CoreError::Refused(format!("{bucket}/{key} no longer exists."))),
            };
            queue(vec![CopyEntry {
                key: key.to_owned(),
                dest_key: new_key.to_owned(),
                size,
            }]);
        }
        Ok(())
    }

    async fn upload(self: Arc<Self>, job: UploadJob) -> Result<(), Failure> {
        Upload { session: self, job }.run().await
    }

    async fn download(self: Arc<Self>, job: DownloadJob) -> Result<(), Failure> {
        Download { session: self, job }.run().await
    }

    async fn copy(self: Arc<Self>, job: Job) -> Result<(), Failure> {
        ObjectCopy { session: self, job }.run().await
    }

    async fn delete(self: Arc<Self>, job: Job) -> Result<(), Failure> {
        Deletion { session: self, job }.run().await
    }
}
