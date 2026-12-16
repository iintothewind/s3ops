//! One upload task (FIL-2, TRF-3, TRF-10): PutObject below the multipart threshold, otherwise
//! a multipart upload with `parts_per_file` concurrent parts.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aws_sdk_s3::Client;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{ChecksumAlgorithm, CompletedMultipartUpload, CompletedPart};
use bytes::Bytes;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::body::{ProgressBody, RateLimiter};
use super::conflict::Conflicts;
use super::plan::{MIB, part_size, parts};
use super::retry::{retry_sdk, status, with_retry};
use super::{ConflictChoice, Failure, TaskInfo};
use crate::config::{NetworkSettings, Settings};
use crate::s3::S3Session;

/// Shared per-task state handed to the worker.
pub(super) struct Upload {
    pub session: Arc<S3Session>,
    pub task: TaskInfo,
    pub progress: Arc<AtomicU64>,
    pub limiter: Option<Arc<RateLimiter>>,
    pub cancel: CancellationToken,
    pub warn: Arc<dyn Fn(String) + Send + Sync>,
    pub conflicts: Conflicts,
}

impl Upload {
    pub async fn run(mut self) -> Result<(), Failure> {
        let (client, warning) = self
            .session
            .upload_client(&self.task.bucket)
            .await
            .map_err(Failure::error)?;
        if let Some(w) = warning {
            (self.warn)(w);
        }
        let settings = self.session.settings().clone();
        self.resolve_conflict(&client, &settings.network).await?;
        let content_type = mime_guess::from_path(&self.task.local_path)
            .first_or_octet_stream()
            .to_string();
        let threshold = u64::from(settings.upload.multipart_threshold_mib) * MIB;
        if self.task.size < threshold {
            let data = read_range(self.task.local_path.clone(), 0, self.task.size).await?;
            let crc = crc32(&data);
            let tracker = Attempts::new(self.progress.clone(), self.limiter.clone());
            let put = with_retry(
                &settings.network,
                || {
                    client
                        .put_object()
                        .bucket(&self.task.bucket)
                        .key(&self.task.key)
                        .content_type(&content_type)
                        .content_length(data.len() as i64)
                        .checksum_crc32(&crc)
                        .body(tracker.body(data.clone()))
                        .customize()
                        .disable_payload_signing()
                        .send()
                },
                |note| {
                    tracker.rollback();
                    (self.warn)(format!("PutObject failed: {note}"));
                },
            );
            tokio::select! {
                () = self.cancel.cancelled() => Err(Failure::Cancelled),
                r = put => r.map(drop),
            }
        } else {
            self.multipart(&client, &settings, &content_type).await
        }
    }

    /// TRF-9: an existing key is overwritten, skipped or the upload renamed, as answered. When
    /// the key cannot be checked (e.g. no s3:GetObject permission) the upload goes ahead.
    async fn resolve_conflict(&mut self, client: &Client, net: &NetworkSettings) -> Result<(), Failure> {
        let bucket = self.task.bucket.clone();
        let exists = |key: String| key_exists(client.clone(), net.clone(), bucket.clone(), key);
        match exists(self.task.key.clone()).await {
            Ok(false) => Ok(()),
            Ok(true) => {
                let name = format!("{bucket}/{}", self.task.key);
                match self.conflicts.ask(name.clone()).await? {
                    ConflictChoice::Overwrite => Ok(()),
                    ConflictChoice::Skip => Err(Failure::Skipped(format!("{name} already exists"))),
                    ConflictChoice::Rename => {
                        self.task.key = self.conflicts.rename_key(&bucket, &self.task.key, exists).await?;
                        Ok(())
                    }
                }
            }
            Err(e) => {
                (self.warn)(format!("cannot check for an existing object ({e}); uploading anyway"));
                Ok(())
            }
        }
    }

    async fn multipart(&self, client: &Client, settings: &Settings, content_type: &str) -> Result<(), Failure> {
        let net = &settings.network;
        let (bucket, key) = (&self.task.bucket, &self.task.key);
        let created = with_retry(
            net,
            || {
                client
                    .create_multipart_upload()
                    .bucket(bucket)
                    .key(key)
                    .content_type(content_type)
                    .checksum_algorithm(ChecksumAlgorithm::Crc32)
                    .send()
            },
            |note| (self.warn)(format!("CreateMultipartUpload failed: {note}")),
        )
        .await?;
        let upload_id = created
            .upload_id()
            .ok_or_else(|| Failure::Error("CreateMultipartUpload returned no upload id".into()))?
            .to_owned();

        let result = tokio::select! {
            () = self.cancel.cancelled() => Err(Failure::Cancelled),
            r = self.upload_parts(client, settings, &upload_id) => r,
        };
        MultipartUpload {
            client,
            net,
            bucket,
            key,
            upload_id: &upload_id,
        }
        .finish(result, &self.cancel, &*self.warn)
        .await
    }

    async fn upload_parts(
        &self,
        client: &Client,
        settings: &Settings,
        upload_id: &str,
    ) -> Result<Vec<CompletedPart>, Failure> {
        let size = part_size(self.task.size, settings.upload.part_size_mib);
        let ranges = parts(self.task.size, size);
        let count = ranges.len();
        let permits = Arc::new(Semaphore::new(settings.upload.parts_per_file as usize));
        let mut jobs = JoinSet::new();
        for (index, (offset, len)) in ranges.into_iter().enumerate() {
            let number = index as i32 + 1;
            let part = Part {
                client: client.clone(),
                bucket: self.task.bucket.clone(),
                key: self.task.key.clone(),
                upload_id: upload_id.to_owned(),
                path: self.task.local_path.clone(),
                number,
                count,
                offset,
                len,
                progress: self.progress.clone(),
                limiter: self.limiter.clone(),
                settings: settings.clone(),
                warn: self.warn.clone(),
            };
            let permits = permits.clone();
            jobs.spawn(async move {
                let _permit = permits.acquire_owned().await.expect("semaphore is never closed");
                part.send().await
            });
        }
        let mut completed = Vec::new();
        while let Some(joined) = jobs.join_next().await {
            // An error drops `jobs`, aborting the remaining parts.
            let part = joined.map_err(|e| Failure::Error(e.to_string()))??;
            completed.push(part);
        }
        completed.sort_by_key(|p| p.part_number());
        Ok(completed)
    }
}

/// Builds one progress body per attempt and rolls back what a failed attempt reported, so the
/// task progress never counts bytes twice. `with_retry` awaits each attempt before the next.
struct Attempts {
    progress: Arc<AtomicU64>,
    limiter: Option<Arc<RateLimiter>>,
    current: Mutex<Arc<AtomicU64>>,
}

impl Attempts {
    fn new(progress: Arc<AtomicU64>, limiter: Option<Arc<RateLimiter>>) -> Self {
        Self {
            progress,
            limiter,
            current: Mutex::default(),
        }
    }

    fn body(&self, data: Bytes) -> ByteStream {
        let attempt = Arc::new(AtomicU64::new(0));
        *self.current.lock().expect("attempt slot poisoned") = attempt.clone();
        ByteStream::from_body_1_x(ProgressBody::new(
            data,
            self.progress.clone(),
            attempt,
            self.limiter.clone(),
        ))
    }

    fn rollback(&self) {
        let sent = self
            .current
            .lock()
            .expect("attempt slot poisoned")
            .load(Ordering::Relaxed);
        self.progress.fetch_sub(sent, Ordering::Relaxed);
    }
}

/// Server-side multipart state of one (re)started upload, shared with the copy/move worker.
pub(super) struct MultipartUpload<'a> {
    pub client: &'a Client,
    pub net: &'a crate::config::NetworkSettings,
    pub bucket: &'a str,
    pub key: &'a str,
    pub upload_id: &'a str,
}

impl MultipartUpload<'_> {
    /// Completes with `parts`, or aborts (TRF-10) if the parts failed or `cancel` fired; returns
    /// an error while a completion fails to be confirmed. Never leaves a half-finished upload
    /// (and its storage) behind.
    pub async fn finish(
        &self,
        parts: Result<Vec<CompletedPart>, Failure>,
        cancel: &CancellationToken,
        warn: &(dyn Fn(String) + Send + Sync),
    ) -> Result<(), Failure> {
        let completed = match parts {
            Ok(parts) => {
                let complete = with_retry(
                    self.net,
                    || {
                        self.client
                            .complete_multipart_upload()
                            .bucket(self.bucket)
                            .key(self.key)
                            .upload_id(self.upload_id)
                            .multipart_upload(
                                CompletedMultipartUpload::builder()
                                    .set_parts(Some(parts.clone()))
                                    .build(),
                            )
                            .send()
                    },
                    |note| warn(format!("CompleteMultipartUpload failed: {note}")),
                );
                tokio::select! {
                    () = cancel.cancelled() => Err(Failure::Cancelled),
                    r = complete => r.map(drop),
                }
            }
            Err(e) => Err(e),
        };
        if completed.is_err() {
            let abort = with_retry(
                self.net,
                || {
                    self.client
                        .abort_multipart_upload()
                        .bucket(self.bucket)
                        .key(self.key)
                        .upload_id(self.upload_id)
                        .send()
                },
                |_| {},
            )
            .await;
            if let Err(e) = abort {
                warn(format!("Could not abort multipart upload of {}: {e}", self.key));
            }
        }
        completed
    }
}

struct Part {
    client: Client,
    bucket: String,
    key: String,
    upload_id: String,
    path: PathBuf,
    number: i32,
    /// Number of parts in the upload, for messages.
    count: usize,
    offset: u64,
    len: u64,
    progress: Arc<AtomicU64>,
    limiter: Option<Arc<RateLimiter>>,
    settings: Settings,
    warn: Arc<dyn Fn(String) + Send + Sync>,
}

impl Part {
    async fn send(self) -> Result<CompletedPart, Failure> {
        let data = read_range(self.path.clone(), self.offset, self.len).await?;
        let crc = crc32(&data);
        let tracker = Attempts::new(self.progress.clone(), self.limiter.clone());
        let out = with_retry(
            &self.settings.network,
            || {
                self.client
                    .upload_part()
                    .bucket(&self.bucket)
                    .key(&self.key)
                    .upload_id(&self.upload_id)
                    .part_number(self.number)
                    .content_length(data.len() as i64)
                    .checksum_crc32(&crc)
                    .body(tracker.body(data.clone()))
                    .customize()
                    .disable_payload_signing()
                    .send()
            },
            |note| {
                tracker.rollback();
                (self.warn)(format!("part {}/{} failed: {note}", self.number, self.count));
            },
        )
        .await?;
        Ok(CompletedPart::builder()
            .part_number(self.number)
            .set_e_tag(out.e_tag().map(str::to_owned))
            .checksum_crc32(crc)
            .build())
    }
}

/// HeadObject: 404 = free.
async fn key_exists(client: Client, net: NetworkSettings, bucket: String, key: String) -> Result<bool, Failure> {
    match retry_sdk(&net, || client.head_object().bucket(&bucket).key(&key).send(), |_| {}).await {
        Ok(_) => Ok(true),
        Err(e) if status(e.as_ref()) == Some(404) => Ok(false),
        Err(e) => Err(Failure::sdk(*e)),
    }
}

/// Base64 of the big-endian CRC32, as S3 expects in `x-amz-checksum-crc32`. The server
/// verifies it, so unsigned (streamed) payloads are still integrity-checked.
fn crc32(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(crc32fast::hash(data).to_be_bytes())
}

async fn read_range(path: PathBuf, offset: u64, len: u64) -> Result<Bytes, Failure> {
    tokio::task::spawn_blocking(move || read_range_blocking(&path, offset, len))
        .await
        .map_err(|e| Failure::Error(e.to_string()))?
        .map_err(|e| Failure::Error(format!("cannot read local file: {e}")))
}

fn read_range_blocking(path: &Path, offset: u64, len: u64) -> std::io::Result<Bytes> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0; len as usize];
    file.read_exact(&mut buf)?;
    Ok(Bytes::from(buf))
}
