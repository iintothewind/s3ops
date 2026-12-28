//! One SFTP download: a single stream of read-ahead requests into the part file. Progress is
//! journaled in chunks, so Pause, a lost connection or a restart continues where it stopped as
//! long as the remote file (size, modification time) is the same (TRF-6).

use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::StreamExt;
use futures_util::stream::FuturesOrdered;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{FileAttributes, OpenFlags, SftpHandle, StatusCode};

use super::session::{Lease, SftpSession, Use, path, sftp_error};
use crate::transfer::local::{blocking, finish, part_path, replaceable};
use crate::transfer::{DownloadJob, Failure, MIB, Progress, backoff};
use crate::{CoreError, Result};

/// Data requested but not yet received.
const WINDOW: usize = 2 << 20;
const WRITE_BUF: usize = 1 << 20;
/// Remote changes tolerated during one run before the task fails.
const MAX_RESTARTS: u32 = 3;

pub(super) struct Download {
    pub session: Arc<SftpSession>,
    pub job: DownloadJob,
}

enum Stop {
    /// The remote file changed: start over.
    Changed,
    Remote(CoreError),
    Local(Failure),
}

impl From<CoreError> for Stop {
    fn from(e: CoreError) -> Self {
        Self::Remote(e)
    }
}

/// Identifies the version of a remote file.
fn version(a: &FileAttributes) -> (u64, Option<String>) {
    (a.size.unwrap_or(0), a.mtime.map(|t| format!("mtime-{t}")))
}

impl Download {
    pub async fn run(mut self) -> Result<(), Failure> {
        let cancel = self.job.cancel.clone();
        tokio::select! {
            () = cancel.cancelled() => Err(Failure::Cancelled),
            r = self.transfer() => r,
        }
    }

    async fn transfer(&mut self) -> Result<(), Failure> {
        let overwrite = replaceable(&mut self.job).await?;
        let target = self.job.task.local_path.clone();
        let part = part_path(&target);
        let net = self.session.settings.network.clone();
        let (mut attempt, mut restarts, mut reached) = (0, 0, 0);
        loop {
            let result = async {
                let lease = self.session.lease(Use::Transfer).await?;
                let got = self.receive(&lease, &part).await;
                match &got {
                    Ok(()) => lease.keep(),
                    Err(Stop::Remote(e)) if e.is_transient() => self.session.discard(&lease).await,
                    Err(_) => {}
                }
                got
            }
            .await;
            match result {
                Ok(()) => return finish(part, target, overwrite).await,
                Err(Stop::Local(f)) => return Err(f),
                Err(Stop::Changed) if restarts < MAX_RESTARTS => {
                    restarts += 1;
                    (self.job.warn)("changed on the server during the download; restarting from zero".into());
                    *self.job.state.lock().expect("download state poisoned") = Progress::default();
                }
                Err(Stop::Changed) => return Err(Failure::Error("the file keeps changing on the server".into())),
                Err(Stop::Remote(e)) => {
                    // Retries count per obstacle: progress since the last one starts over.
                    let done = self.job.state.lock().expect("download state poisoned").done_bytes();
                    if done > reached {
                        (reached, attempt) = (done, 0);
                    }
                    if !e.is_transient() || attempt >= net.max_retries {
                        return Err(Failure::error(e));
                    }
                    let delay = backoff(attempt, &net);
                    attempt += 1;
                    (self.job.warn)(format!(
                        "{e}; retry {attempt}/{} in {:.1}s",
                        net.max_retries,
                        delay.as_secs_f64()
                    ));
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn receive(&self, sftp: &Lease, part: &Path) -> Result<(), Stop> {
        let source = path(&self.job.task.key);
        let failed = |e| sftp_error(format!("read {source}"), e);
        // Before opening: that would block forever on a pipe.
        let Some(attrs) = sftp.stat_opt(&source).await? else {
            return Err(CoreError::ssh(format!("{source} no longer exists")).into());
        };
        if !attrs.is_regular() && attrs.permissions.is_some() {
            return Err(CoreError::ssh(format!("{source} is not a regular file")).into());
        }
        let handle = sftp
            .open(&source, OpenFlags::READ, FileAttributes::empty())
            .await
            .map_err(failed)?
            .handle;
        let before = version(&sftp.fstat(handle.clone()).await.map_err(failed)?.attrs);
        let file = self.prepare(part, &before).await.map_err(Stop::Local)?;
        self.fetch(sftp, &handle, file).await?;
        let after = version(&sftp.fstat(handle.clone()).await.map_err(failed)?.attrs);
        let _ = sftp.close(handle).await;
        if after != before { Err(Stop::Changed) } else { Ok(()) }
    }

    /// Opens the part file, keeping finished chunks when the remote file and the part file are
    /// unchanged; otherwise starts over with a fresh one.
    async fn prepare(&self, part: &Path, (size, etag): &(u64, Option<String>)) -> Result<Arc<File>, Failure> {
        let size = *size;
        let previous = self.job.state.lock().expect("download state poisoned").clone();
        let same = previous.etag == *etag && previous.size == size;
        let path = part.to_owned();
        let started = previous.started();
        let (file, resumed) = blocking(move || {
            let on_disk = std::fs::metadata(&path).ok().map(|m| m.len());
            if started && same && on_disk == Some(size) {
                return Ok((OpenOptions::new().write(true).open(&path)?, true));
            }
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let file = OpenOptions::new().create(true).write(true).truncate(true).open(&path)?;
            file.set_len(size)?;
            Ok((file, false))
        })
        .await?;
        if !resumed {
            if started {
                let why = if same {
                    "lost its partial file"
                } else {
                    "changed on the server"
                };
                (self.job.warn)(format!("{why}; downloading from zero"));
            }
            let fresh = Progress {
                etag: etag.clone(),
                size,
                chunk_size: u64::from(self.session.settings.download.chunk_size_mib.max(1)) * MIB,
                done: Default::default(),
            };
            if let Some(j) = &self.job.journal {
                j.begin(self.job.task.id, &fresh);
            }
            *self.job.state.lock().expect("download state poisoned") = fresh;
        }
        Ok(Arc::new(file))
    }

    async fn fetch(&self, sftp: &Lease, handle: &SftpHandle, file: Arc<File>) -> Result<(), Stop> {
        let state = self.job.state.lock().expect("download state poisoned").clone();
        // Chunks complete in order, so the first missing one is where the last run stopped.
        let mut chunk = (0..).find(|i| !state.done.contains(i)).unwrap_or(0);
        let mut requested = (chunk * state.chunk_size).min(state.size);
        let mut written = requested;
        self.job.progress.store(requested, Ordering::Relaxed);
        let packet = u64::from(sftp.read_len);
        let depth = (WINDOW as u64 / packet).max(2) as usize;
        let mut pending = FuturesOrdered::new();
        let mut buf: Vec<u8> = Vec::with_capacity(WRITE_BUF + packet as usize);
        loop {
            while pending.len() < depth && requested < state.size {
                let len = packet.min(state.size - requested) as u32;
                pending.push_back(read_full(sftp, handle, requested, len));
                requested += u64::from(len);
            }
            let next = pending.next().await;
            let finished = next.is_none();
            if let Some(data) = next {
                let data = data.map_err(|e| match e {
                    // Shorter than it was.
                    SftpError::Status(s) if s.status_code == StatusCode::Eof => Stop::Changed,
                    e => sftp_error(format!("read {}", path(&self.job.task.key)), e).into(),
                })?;
                if let Some(limiter) = &self.job.limiter {
                    tokio::time::sleep(limiter.reserve(data.len())).await;
                }
                self.job.progress.fetch_add(data.len() as u64, Ordering::Relaxed);
                buf.extend_from_slice(&data);
            }
            if buf.len() >= WRITE_BUF || (finished && !buf.is_empty()) {
                let (out, at) = (file.clone(), written);
                buf = blocking(move || crate::platform::write_at(&out, &buf, at).map(|()| buf))
                    .await
                    .map_err(Stop::Local)?;
                written += buf.len() as u64;
                buf.clear();
                self.record(&file, &state, &mut chunk, written)
                    .await
                    .map_err(Stop::Local)?;
            }
            if finished {
                return Ok(());
            }
        }
    }

    /// Journals the chunks that lie completely below `written`, once they are on disk.
    async fn record(&self, file: &Arc<File>, state: &Progress, chunk: &mut u64, written: u64) -> Result<(), Failure> {
        let end = |i: u64| ((i + 1) * state.chunk_size).min(state.size);
        if written < end(*chunk) {
            return Ok(());
        }
        let out = file.clone();
        blocking(move || out.sync_data()).await?;
        while *chunk * state.chunk_size < state.size && end(*chunk) <= written {
            self.job
                .state
                .lock()
                .expect("download state poisoned")
                .done
                .insert(*chunk);
            if let Some(j) = &self.job.journal {
                j.chunk(self.job.task.id, *chunk);
            }
            *chunk += 1;
        }
        Ok(())
    }
}

/// Servers may answer with less than requested.
async fn read_full(sftp: &Lease, handle: &SftpHandle, offset: u64, len: u32) -> Result<Vec<u8>, SftpError> {
    let mut data = sftp.read(handle.clone(), offset, len).await?.data;
    while data.len() < len as usize {
        let rest = len - data.len() as u32;
        let more = sftp.read(handle.clone(), offset + data.len() as u64, rest).await?.data;
        if more.is_empty() {
            return Err(SftpError::UnexpectedBehavior("empty read".into()));
        }
        data.extend_from_slice(&more);
    }
    if data.len() > len as usize {
        return Err(SftpError::UnexpectedBehavior("more data than requested".into()));
    }
    Ok(data)
}
