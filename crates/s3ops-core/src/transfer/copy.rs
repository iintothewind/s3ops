//! One server-side copy task (TRF-3, TRF-7, TRF-10): CopyObject below the multipart threshold,
//! otherwise a multipart upload with `parts_per_file` concurrent UploadPartCopy parts. A Move is
//! a Copy whose source object is deleted once the copy completed. The destination object is
//! overwritten without asking; no data passes through this machine.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use aws_sdk_s3::Client;
use aws_sdk_s3::types::CompletedPart;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::plan::{MIB, part_size, parts};
use super::retry::with_retry;
use super::upload::MultipartUpload;
use super::{CopyTarget, Failure, TaskInfo, TaskKind};
use crate::config::NetworkSettings;
use crate::s3::{S3Session, encode_key};

/// Shared per-task state handed to the worker.
pub(super) struct ObjectCopy {
    pub session: Arc<S3Session>,
    pub task: TaskInfo,
    pub progress: Arc<AtomicU64>,
    pub cancel: CancellationToken,
    pub warn: Box<dyn Fn(String) + Send + Sync>,
}

/// What the source HeadObject gives a multipart copy: size and ETag drive the parts, the rest is
/// carried over to the destination object.
struct SourceMeta {
    size: u64,
    etag: String,
    content_type: Option<String>,
    content_encoding: Option<String>,
    content_disposition: Option<String>,
    content_language: Option<String>,
    cache_control: Option<String>,
    metadata: std::collections::HashMap<String, String>,
}

impl ObjectCopy {
    pub async fn run(self) -> Result<(), Failure> {
        let dest = self.task.dest.clone().expect("copy tasks have a destination");
        // Client of the bucket the copy lands in; cross-region copies are handled server-side.
        let client = self.session.bucket_client(&dest.bucket).await.map_err(Failure::error)?;
        let settings = self.session.settings().clone();
        let net = &settings.network;
        let source = format!("{}/{}", self.task.bucket, encode_key(&self.task.key));

        // No existence check on the destination (no HeadObject): it is simply overwritten.
        let threshold = u64::from(settings.upload.multipart_threshold_mib) * MIB;
        if self.task.size == 0 || self.task.size < threshold {
            let copy = with_retry(
                net,
                || {
                    client
                        .copy_object()
                        .bucket(&dest.bucket)
                        .key(&dest.key)
                        .copy_source(&source)
                        .send()
                },
                |_| {},
            );
            tokio::select! {
                () = self.cancel.cancelled() => return Err(Failure::Cancelled),
                r = copy => r.map(drop)?,
            }
            self.progress.store(self.task.size, Ordering::Relaxed);
        } else {
            let (upload_id, meta) = self.create_dest_multipart(&client, &dest.bucket, &dest.key).await?;
            let result = tokio::select! {
                () = self.cancel.cancelled() => Err(Failure::Cancelled),
                r = self.copy_parts(&client, &dest.bucket, &dest.key, &source, &upload_id, &meta) => r,
            };
            MultipartUpload {
                client: &client,
                net,
                bucket: &dest.bucket,
                key: &dest.key,
                upload_id: &upload_id,
            }
            .finish(result, &self.cancel, &*self.warn)
            .await?;
        }

        if self.task.kind == TaskKind::Move {
            self.delete_source(net, &dest).await?;
        }
        Ok(())
    }

    /// Source HeadObject plus CreateMultipartUpload on the destination with the source's metadata.
    async fn create_dest_multipart(
        &self,
        client: &Client,
        dest_bucket: &str,
        dest_key: &str,
    ) -> Result<(String, SourceMeta), Failure> {
        let net = &self.session.settings().network;
        let src_client = self
            .session
            .bucket_client(&self.task.bucket)
            .await
            .map_err(Failure::error)?;
        let head = with_retry(
            net,
            || {
                src_client
                    .head_object()
                    .bucket(&self.task.bucket)
                    .key(&self.task.key)
                    .send()
            },
            |_| {},
        )
        .await?;
        let meta = SourceMeta {
            size: head.content_length().unwrap_or(0).max(0) as u64,
            etag: head.e_tag().unwrap_or_default().to_owned(),
            content_type: head.content_type().map(str::to_owned),
            content_encoding: head.content_encoding().map(str::to_owned),
            content_disposition: head.content_disposition().map(str::to_owned),
            content_language: head.content_language().map(str::to_owned),
            cache_control: head.cache_control().map(str::to_owned),
            metadata: head.metadata().cloned().unwrap_or_default(),
        };
        // Same defaults as CopyObject: no checksum algorithm, no storage class.
        let created = with_retry(
            net,
            || {
                client
                    .create_multipart_upload()
                    .bucket(dest_bucket)
                    .key(dest_key)
                    .set_content_type(meta.content_type.clone())
                    .set_content_encoding(meta.content_encoding.clone())
                    .set_content_disposition(meta.content_disposition.clone())
                    .set_content_language(meta.content_language.clone())
                    .set_cache_control(meta.cache_control.clone())
                    .set_metadata(Some(meta.metadata.clone()))
                    .send()
            },
            |_| {},
        )
        .await?;
        let upload_id = created
            .upload_id()
            .ok_or_else(|| Failure::Error("CreateMultipartUpload returned no upload id".into()))?
            .to_owned();
        Ok((upload_id, meta))
    }

    /// Every part via UploadPartCopy; a failed join aborts the remaining parts. Progress counts
    /// bytes of successfully copied parts, so a retried part is never counted twice.
    async fn copy_parts(
        &self,
        client: &Client,
        dest_bucket: &str,
        dest_key: &str,
        source: &str,
        upload_id: &str,
        meta: &SourceMeta,
    ) -> Result<Vec<CompletedPart>, Failure> {
        let settings = self.session.settings().clone();
        let size = meta.size.max(1); // `parts` always yields at least one part.
        let chunk = part_size(size, settings.upload.part_size_mib);
        let permits = Arc::new(Semaphore::new(settings.upload.parts_per_file as usize));
        let mut jobs = JoinSet::new();
        for (index, (offset, len)) in parts(size, chunk).into_iter().enumerate() {
            let number = index as i32 + 1;
            let part_client: Client = client.clone();
            let dest_bucket = dest_bucket.to_owned();
            let dest_key = dest_key.to_owned();
            let source = source.to_owned();
            let upload_id = upload_id.to_owned();
            let etag = meta.etag.clone();
            let progress = self.progress.clone();
            let permits = permits.clone();
            let net_settings = settings.clone();
            jobs.spawn(async move {
                let _permit = permits.acquire_owned().await.expect("semaphore is never closed");
                let out = with_retry(
                    &net_settings.network,
                    || {
                        part_client
                            .upload_part_copy()
                            .bucket(&dest_bucket)
                            .key(&dest_key)
                            .copy_source(&source)
                            // A source rewritten mid-copy fails this part instead of mixing versions.
                            .copy_source_range(format!("bytes={offset}-{}", offset + len - 1))
                            .copy_source_if_match(&etag)
                            .part_number(number)
                            .upload_id(&upload_id)
                            .send()
                    },
                    |_| {},
                )
                .await?;
                progress.fetch_add(len, Ordering::Relaxed);
                let e_tag = out.copy_part_result().and_then(|r| r.e_tag()).unwrap_or_default();
                Ok(CompletedPart::builder().part_number(number).e_tag(e_tag).build())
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

    /// Deletes the source object of a Move once the copy is complete (TRF-10 covers half-finished
    /// multipart uploads; here only the leftover source may remain, reported as an error).
    async fn delete_source(&self, net: &NetworkSettings, dest: &CopyTarget) -> Result<(), Failure> {
        let client = self
            .session
            .bucket_client(&self.task.bucket)
            .await
            .map_err(Failure::error)?;
        let delete = with_retry(
            net,
            || {
                client
                    .delete_object()
                    .bucket(&self.task.bucket)
                    .key(&self.task.key)
                    .send()
            },
            |_| {},
        );
        tokio::select! {
            () = self.cancel.cancelled() => return Err(Failure::Cancelled),
            r = delete => r.map(drop).map_err(|e| Failure::Error(format!(
                "copied to {}/{}, but deleting the source failed: {}", dest.bucket, dest.key, e)))?,
        }
        Ok(())
    }
}
