//! One download task (FIL-3, TRF-5, TRF-6): HeadObject, a pre-allocated `.s3ops-part` file,
//! ranged GETs with `If-Match` written in place, journaled chunks, then a rename.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use aws_sdk_s3::Client;
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::operation::get_object::GetObjectError;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::body::RateLimiter;
use super::conflict::Conflicts;
use super::journal::{Journal, Progress};
use super::plan::{chunk_size, parts};
use super::retry::{backoff, is_retryable, with_retry};
use super::{ConflictChoice, Failure, TaskId, TaskInfo};
use crate::config::{NetworkSettings, Settings};
use crate::s3::S3Session;

/// Received data is written to disk in pieces of at most this size, so a running range never
/// buffers more than this (NFR-3).
const WRITE_BUF: usize = 1 << 20;
/// Server-side changes tolerated during one run before the task fails.
const MAX_RESTARTS: u32 = 3;

/// `<target>.s3ops-part`, the file a download is written to until it completes.
pub(crate) fn part_path(target: &Path) -> PathBuf {
    let mut name = OsString::from(target.as_os_str());
    name.push(".s3ops-part");
    PathBuf::from(name)
}

pub(super) struct Download {
    pub session: Arc<S3Session>,
    pub task: TaskInfo,
    pub progress: Arc<AtomicU64>,
    pub limiter: Option<Arc<RateLimiter>>,
    pub cancel: CancellationToken,
    pub warn: Box<dyn Fn(String) + Send + Sync>,
    /// Shared with the manager; survives Pause/Resume within a session.
    pub state: Arc<Mutex<Progress>>,
    pub journal: Option<Journal>,
    pub conflicts: Conflicts,
}

/// Why fetching the chunks stopped.
enum Stop {
    /// ETag or size changed on the server: start over.
    Changed,
    Failed(Failure),
}

impl From<Failure> for Stop {
    fn from(f: Failure) -> Self {
        Self::Failed(f)
    }
}

impl Download {
    pub async fn run(mut self) -> Result<(), Failure> {
        let cancel = self.cancel.clone();
        tokio::select! {
            () = cancel.cancelled() => Err(Failure::Cancelled),
            r = self.transfer() => r,
        }
    }

    /// TRF-9: an existing target is overwritten, skipped or the download renamed, as answered.
    /// Returns whether the target may be replaced.
    async fn resolve_conflict(&mut self) -> Result<bool, Failure> {
        let target = self.task.local_path.clone();
        if !exists(&target).await? {
            return Ok(false);
        }
        match self.conflicts.ask(target.display().to_string()).await? {
            ConflictChoice::Overwrite => Ok(true),
            ConflictChoice::Skip => Err(Failure::Skipped(format!("{} already exists", target.display()))),
            ConflictChoice::Rename => {
                let renamed = self.conflicts.rename_path(&target).await?;
                // Partial data of a resumed download moves along.
                let (from, to) = (part_path(&target), part_path(&renamed));
                blocking(move || match std::fs::rename(&from, &to) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    other => other,
                })
                .await?;
                self.task.local_path = renamed;
                Ok(false)
            }
        }
    }

    async fn transfer(&mut self) -> Result<(), Failure> {
        let overwrite = self.resolve_conflict().await?;
        let target = self.task.local_path.clone();
        let settings = self.session.settings().clone();
        let client = self
            .session
            .bucket_client(&self.task.bucket)
            .await
            .map_err(Failure::error)?;
        let part = part_path(&target);
        for _ in 0..=MAX_RESTARTS {
            let head = with_retry(
                &settings.network,
                || {
                    client
                        .head_object()
                        .bucket(&self.task.bucket)
                        .key(&self.task.key)
                        .send()
                },
                |_| {},
            )
            .await?;
            let size = head.content_length().unwrap_or(0).max(0) as u64;
            let etag = head.e_tag().map(str::to_owned);
            let file = self.prepare(&part, size, etag, &settings).await?;
            match self.fetch_chunks(&client, file, &settings).await {
                Ok(()) => return finish(part, target, overwrite).await,
                Err(Stop::Changed) => {
                    (self.warn)(format!(
                        "{} changed on the server during the download; restarting from zero",
                        self.task.key
                    ));
                    *self.state.lock().expect("download state poisoned") = Progress::default();
                }
                Err(Stop::Failed(f)) => return Err(f),
            }
        }
        Err(Failure::Error("the object keeps changing on the server".into()))
    }

    /// Opens the part file, keeping finished chunks when the object (ETag, size) and the part
    /// file are unchanged; otherwise starts over with a fresh pre-allocated file.
    async fn prepare(
        &self,
        part: &Path,
        size: u64,
        etag: Option<String>,
        settings: &Settings,
    ) -> Result<Arc<File>, Failure> {
        let previous = self.state.lock().expect("download state poisoned").clone();
        let on_disk = {
            let part = part.to_owned();
            blocking(move || Ok(std::fs::metadata(&part).ok().map(|m| m.len()))).await?
        };
        let resume = previous.started() && previous.etag == etag && previous.size == size && on_disk == Some(size);
        if !resume && previous.started() {
            let why = if previous.etag != etag || previous.size != size {
                "changed on the server (ETag or size)"
            } else {
                "lost its partial file"
            };
            (self.warn)(format!("{} {why}; downloading from zero", self.task.key));
        }
        let file = {
            let part = part.to_owned();
            blocking(move || {
                if resume {
                    return OpenOptions::new().write(true).open(&part);
                }
                if let Some(dir) = part.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let file = OpenOptions::new().create(true).write(true).truncate(true).open(&part)?;
                file.set_len(size)?;
                Ok(file)
            })
            .await?
        };
        if !resume {
            let fresh = Progress {
                etag,
                size,
                chunk_size: chunk_size(
                    size,
                    settings.download.multithread_threshold_mib,
                    settings.download.chunk_size_mib,
                ),
                done: Default::default(),
            };
            if let Some(j) = &self.journal {
                j.begin(self.task.id, &fresh);
            }
            *self.state.lock().expect("download state poisoned") = fresh;
        }
        let done = self.state.lock().expect("download state poisoned").done_bytes();
        self.progress.store(done, Ordering::Relaxed);
        Ok(Arc::new(file))
    }

    async fn fetch_chunks(&self, client: &Client, file: Arc<File>, settings: &Settings) -> Result<(), Stop> {
        let state = self.state.lock().expect("download state poisoned").clone();
        let permits = Arc::new(Semaphore::new(settings.download.ranges_per_file.max(1) as usize));
        let mut jobs = JoinSet::new();
        for (idx, (offset, len)) in parts(state.size, state.chunk_size).into_iter().enumerate() {
            let idx = idx as u64;
            if state.done.contains(&idx) {
                continue;
            }
            let chunk = Chunk {
                client: client.clone(),
                bucket: self.task.bucket.clone(),
                key: self.task.key.clone(),
                etag: state.etag.clone(),
                file: file.clone(),
                offset,
                len,
                progress: self.progress.clone(),
                limiter: self.limiter.clone(),
                net: settings.network.clone(),
            };
            let (task_id, done, journal) = (self.task.id, self.state.clone(), self.journal.clone());
            let permits = permits.clone();
            jobs.spawn(async move {
                let _permit = permits.acquire_owned().await.expect("semaphore is never closed");
                chunk.fetch().await?;
                record(task_id, idx, &done, journal.as_ref());
                Ok::<(), Stop>(())
            });
        }
        while let Some(joined) = jobs.join_next().await {
            // An error drops `jobs`, aborting the other ranges.
            joined.map_err(|e| Stop::Failed(Failure::error(e)))??;
        }
        Ok(())
    }
}

fn record(id: TaskId, idx: u64, state: &Mutex<Progress>, journal: Option<&Journal>) {
    state.lock().expect("download state poisoned").done.insert(idx);
    if let Some(j) = journal {
        j.chunk(id, idx);
    }
}

/// One ranged GET of `len` bytes at `offset`.
struct Chunk {
    client: Client,
    bucket: String,
    key: String,
    etag: Option<String>,
    file: Arc<File>,
    offset: u64,
    len: u64,
    progress: Arc<AtomicU64>,
    limiter: Option<Arc<RateLimiter>>,
    net: NetworkSettings,
}

enum Attempt {
    Retry(String),
    Stop(Stop),
}

impl Chunk {
    /// Fetches and durably writes the range, retrying like `with_retry` (TRF-7); a failed
    /// attempt's bytes are taken back out of the progress counter.
    async fn fetch(&self) -> Result<(), Stop> {
        if self.len == 0 {
            return Ok(());
        }
        let mut attempt = 0;
        loop {
            let mut counted = 0;
            match self.once(&mut counted).await {
                Ok(()) => break,
                Err(e) => {
                    self.progress.fetch_sub(counted, Ordering::Relaxed);
                    match e {
                        Attempt::Retry(_) if attempt < self.net.max_retries => {
                            tokio::time::sleep(backoff(attempt, &self.net)).await;
                            attempt += 1;
                        }
                        Attempt::Retry(msg) => return Err(Stop::Failed(Failure::Error(msg))),
                        Attempt::Stop(stop) => return Err(stop),
                    }
                }
            }
        }
        // Only chunks that reached the disk are journaled as done.
        let file = self.file.clone();
        blocking(move || file.sync_data()).await?;
        Ok(())
    }

    async fn once(&self, counted: &mut u64) -> Result<(), Attempt> {
        let last = self.offset + self.len - 1;
        let out = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(&self.key)
            .range(format!("bytes={}-{last}", self.offset))
            .set_if_match(self.etag.clone())
            .send()
            .await
            .map_err(classify)?;
        let mut body = out.body;
        let mut buf = Vec::with_capacity(WRITE_BUF.min(self.len as usize));
        let mut pos = self.offset;
        while let Some(bytes) = body.next().await {
            let bytes = bytes.map_err(|e| Attempt::Retry(format!("download interrupted: {e}")))?;
            if pos - self.offset + (buf.len() + bytes.len()) as u64 > self.len {
                return Err(Attempt::Stop(Stop::Changed));
            }
            if let Some(limiter) = &self.limiter {
                tokio::time::sleep(limiter.reserve(bytes.len())).await;
            }
            *counted += bytes.len() as u64;
            self.progress.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            buf.extend_from_slice(&bytes);
            if buf.len() >= WRITE_BUF {
                buf = self.write(buf, pos).await?;
                pos += buf.len() as u64;
                buf.clear();
            }
        }
        if !buf.is_empty() {
            buf = self.write(buf, pos).await?;
            pos += buf.len() as u64;
        }
        if pos - self.offset != self.len {
            return Err(Attempt::Retry(format!(
                "short read: got {} of {} bytes",
                pos - self.offset,
                self.len
            )));
        }
        Ok(())
    }

    /// Writes `buf` at `offset` off the async workers; hands the buffer back for reuse.
    async fn write(&self, buf: Vec<u8>, offset: u64) -> Result<Vec<u8>, Attempt> {
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || crate::platform::write_at(&file, &buf, offset).map(|()| buf))
            .await
            .map_err(|e| Attempt::Stop(Stop::Failed(Failure::error(e))))?
            .map_err(|e| Attempt::Stop(Stop::Failed(Failure::Error(format!("cannot write local file: {e}")))))
    }
}

fn classify(err: SdkError<GetObjectError>) -> Attempt {
    // 412: If-Match failed; 416: the object shrank below the range.
    if let Some(412 | 416) = err.raw_response().map(|r| r.status().as_u16()) {
        return Attempt::Stop(Stop::Changed);
    }
    if is_retryable(&err) {
        Attempt::Retry(crate::s3::s3_error(err).to_string())
    } else {
        Attempt::Stop(Stop::Failed(Failure::sdk(err)))
    }
}

/// Moves the finished part file into place (replacing the target when Overwrite was chosen),
/// unless something appeared there meanwhile.
async fn finish(part: PathBuf, target: PathBuf, overwrite: bool) -> Result<(), Failure> {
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

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> Result<T, Failure> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(Failure::error)?
        .map_err(|e| Failure::Error(format!("local file error: {e}")))
}
