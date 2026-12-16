//! One delete task (TRF-7, TRF-10): a single `DeleteObject`, or every object below a folder key
//! in DeleteObjects batches of up to 1000. Progress counts deleted objects, not bytes; it is kept
//! across Pause/Resume/Retry and re-listing the rest after Resume is harmless (delete is idempotent).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use aws_sdk_s3::Client;
use aws_sdk_s3::types::{Delete, ObjectIdentifier};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::retry::{retry_sdk, status, with_retry};
use super::{Failure, TaskInfo};
use crate::config::NetworkSettings;
use crate::s3::S3Session;

const BATCH: usize = 1000; // DeleteObjects limit; ListObjectsV2's default page fits one batch.
const KEY_DELETES: usize = 8; // concurrency of the per-key fallback

/// Servers without multi-object delete (or demanding Content-MD5) answer with these statuses.
fn unsupported(st: Option<u16>) -> bool {
    matches!(st, Some(400 | 405 | 501))
}

/// Shared per-task state handed to the worker. `warn` reports the fallback once.
pub(super) struct Deletion {
    pub session: Arc<S3Session>,
    pub task: TaskInfo,
    pub progress: Arc<AtomicU64>,
    pub cancel: CancellationToken,
    pub warn: Box<dyn Fn(String) + Send + Sync>,
}

/// What went wrong over a whole folder, and whether multi-object delete must be abandoned.
#[derive(Default)]
struct Tally {
    failed: usize,
    first: Option<String>,
    one_at_a_time: bool,
}

impl Deletion {
    pub async fn run(self) -> Result<(), Failure> {
        let client = self
            .session
            .bucket_client(&self.task.bucket)
            .await
            .map_err(Failure::error)?;
        let net = &self.session.settings().network;
        if !self.task.key.ends_with('/') {
            self.delete_one(&client, net, &self.task.key).await?;
            return Ok(());
        }

        let mut tally = Tally::default();
        // The continuation token keeps the listing moving past keys that fail to delete.
        let mut token: Option<String> = None;
        loop {
            if self.cancel.is_cancelled() {
                return Err(Failure::Cancelled);
            }
            let starting_token = token.clone();
            let bucket = self.task.bucket.clone();
            let prefix = self.task.key.clone();
            let list_client: Client = client.clone();
            let listed = tokio::select! {
                () = self.cancel.cancelled() => return Err(Failure::Cancelled),
                r = with_retry(net, move || {
                    let mut req = list_client.list_objects_v2().bucket(&bucket).prefix(&prefix);
                    if let Some(t) = starting_token.clone() {
                        req = req.continuation_token(t);
                    }
                    req.send()
                }, |_| {}) => r,
            };
            let listing = listed?;
            // Folder markers are ordinary objects here; deleting them is what makes the folder empty.
            let keys: Vec<String> = listing
                .contents()
                .iter()
                .filter_map(|o| o.key().map(str::to_owned))
                .collect();
            for chunk in keys.chunks(BATCH) {
                self.delete_keys(&client, net, chunk, &mut tally).await?;
            }
            match listing
                .next_continuation_token()
                .filter(|_| listing.is_truncated().unwrap_or(false))
            {
                Some(t) => token = Some(t.to_owned()),
                None => break,
            }
        }

        if tally.failed > 0 {
            return Err(Failure::Error(format!(
                "{} object(s) could not be deleted; first error: {}",
                tally.failed,
                tally.first.unwrap_or_default()
            )));
        }
        Ok(())
    }

    /// One batch of keys — or, once the server refuses DeleteObjects, each key on its own.
    async fn delete_keys(
        &self,
        client: &Client,
        net: &NetworkSettings,
        keys: &[String],
        tally: &mut Tally,
    ) -> Result<(), Failure> {
        if !tally.one_at_a_time {
            let objects: Vec<ObjectIdentifier> = keys
                .iter()
                .map(|k| ObjectIdentifier::builder().key(k).build())
                .collect::<Result<Vec<_>, _>>()
                .map_err(Failure::error)?;
            let delete = Delete::builder()
                .set_objects(Some(objects))
                .quiet(true)
                .build()
                .map_err(Failure::error)?;
            let bucket = self.task.bucket.clone();
            match tokio::select! {
                () = self.cancel.cancelled() => return Err(Failure::Cancelled),
                r = retry_sdk(net, move || client.delete_objects().bucket(&bucket).delete(delete.clone()).send(), |_| {}) => r,
            } {
                Ok(out) => {
                    let errors = out.errors();
                    if !errors.is_empty() && tally.first.is_none() {
                        let e = &errors[0];
                        tally.first = Some(format!(
                            "{}: {} {}",
                            e.key().unwrap_or_default(),
                            e.code().unwrap_or_default(),
                            e.message().unwrap_or_default()
                        ));
                    }
                    tally.failed += errors.len();
                    self.progress
                        .fetch_add((keys.len() - errors.len()) as u64, Ordering::Relaxed);
                    return Ok(());
                }
                Err(e) if unsupported(status(&e)) => {
                    (self.warn)(format!(
                        "DeleteObjects is not supported by this server ({e}); deleting one object at a time"
                    ));
                    tally.one_at_a_time = true;
                }
                Err(e) => return Err(Failure::sdk(*e)),
            }
        }
        self.delete_one_by_one(client, keys, tally).await
    }

    /// Per-key fallback: `KEY_DELETES` concurrent DeleteObjects; each failure is counted and the
    /// walk goes on — a single undeletable key must not stall the whole folder. Cancellation
    /// interrupts the batch (what was already deleted stays deleted; delete is idempotent).
    async fn delete_one_by_one(&self, client: &Client, keys: &[String], tally: &mut Tally) -> Result<(), Failure> {
        let permits = Arc::new(Semaphore::new(KEY_DELETES));
        let mut jobs = JoinSet::new();
        for key in keys {
            let part_client: Client = client.clone();
            let bucket = self.task.bucket.clone();
            let key = key.clone();
            let net_settings = self.session.settings().network.clone();
            let permits = permits.clone();
            jobs.spawn(async move {
                let _permit = permits.acquire_owned().await.expect("semaphore is never closed");
                with_retry(
                    &net_settings,
                    || part_client.delete_object().bucket(&bucket).key(&key).send(),
                    |_| {},
                )
                .await
                .map(drop)
                .map_err(|f| format!("{key}: {f}"))
            });
        }
        let progress = self.progress.clone();
        tokio::select! {
            () = self.cancel.cancelled() => Err(Failure::Cancelled),
            r = async {
                while let Some(joined) = jobs.join_next().await {
                    // A panicking task aborts the walk; API failures are counted, the rest goes on.
                    match joined.map_err(|e| Failure::Error(e.to_string()))? {
                        Ok(()) => {
                            progress.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(msg) => {
                            tally.failed += 1;
                            if tally.first.is_none() {
                                tally.first = Some(msg);
                            }
                        }
                    }
                }
                Ok::<(), Failure>(())
            } => r,
        }
    }

    async fn delete_one(&self, client: &Client, net: &NetworkSettings, key: &str) -> Result<(), Failure> {
        let bucket = self.task.bucket.clone();
        let key = key.to_owned();
        let delete = with_retry(
            net,
            move || client.delete_object().bucket(&bucket).key(&key).send(),
            |_| {},
        );
        tokio::select! {
            () = self.cancel.cancelled() => return Err(Failure::Cancelled),
            r = delete => r.map(drop)?,
        }
        self.progress.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}
