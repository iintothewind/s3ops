//! One SFTP upload: written to a temporary name next to the target, then moved into place, so
//! nobody sees half a file. An interrupted upload starts over.

use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::StreamExt;
use futures_util::stream::FuturesOrdered;
use russh_sftp::protocol::{FileAttributes, OpenFlags};

use super::session::{Lease, SftpSession, Use, path, sftp_error};
use crate::transfer::local::blocking;
use crate::transfer::{ConflictChoice, Failure, UploadJob, backoff};
use crate::{CoreError, Result};

/// Data sent but not yet confirmed.
const WINDOW: usize = 2 << 20;

pub(super) struct Upload {
    session: Arc<SftpSession>,
    job: UploadJob,
    /// Path of the temporary file once it may exist.
    temp: Option<String>,
    overwrite: bool,
}

/// `Failure` for problems on this side, which no retry fixes.
enum Stop {
    Remote(CoreError),
    Local(Failure),
}

impl From<CoreError> for Stop {
    fn from(e: CoreError) -> Self {
        Self::Remote(e)
    }
}

impl Upload {
    pub fn new(session: Arc<SftpSession>, job: UploadJob) -> Self {
        Self {
            session,
            job,
            temp: None,
            overwrite: false,
        }
    }

    pub async fn run(mut self) -> Result<(), Failure> {
        let cancel = self.job.cancel.clone();
        let result = tokio::select! {
            () = cancel.cancelled() => Err(Failure::Cancelled),
            r = self.transfer() => r,
        };
        if result.is_err()
            && let Some(temp) = &self.temp
        {
            let temp = temp.as_str();
            let removed = self
                .session
                .run(|sftp| async move {
                    match sftp.remove(temp).await {
                        Ok(_) => Ok(()),
                        Err(e) if sftp.lstat_opt(temp).await?.is_some() => Err(sftp_error("remove", e)),
                        Err(_) => Ok(()),
                    }
                })
                .await;
            if let Err(e) = removed {
                (self.job.warn)(format!("could not remove the partial upload {temp}: {e}"));
            }
        }
        result
    }

    async fn transfer(&mut self) -> Result<(), Failure> {
        self.resolve_conflict().await?;
        let net = self.session.settings.network.clone();
        let mut attempt = 0;
        loop {
            self.job.progress.store(0, Ordering::Relaxed);
            let result = async {
                let lease = self.session.lease(Use::Transfer).await?;
                let sent = self.send(&lease).await;
                match &sent {
                    Ok(()) => lease.keep(),
                    Err(Stop::Remote(e)) if e.is_transient() => self.session.discard(&lease).await,
                    Err(_) => {}
                }
                sent
            }
            .await;
            match result {
                Ok(()) => return Ok(()),
                Err(Stop::Local(f)) => return Err(f),
                Err(Stop::Remote(e)) if e.is_transient() && attempt < net.max_retries => {
                    let delay = backoff(attempt, &net);
                    attempt += 1;
                    (self.job.warn)(format!(
                        "{e}; retry {attempt}/{} in {:.1}s",
                        net.max_retries,
                        delay.as_secs_f64()
                    ));
                    tokio::time::sleep(delay).await;
                }
                Err(Stop::Remote(e)) => return Err(Failure::error(e)),
            }
        }
    }

    /// TRF-9, asked before a transfer channel is taken.
    async fn resolve_conflict(&mut self) -> Result<(), Failure> {
        let session = self.session.clone();
        let exists = async |key: String| {
            let full = path(&key);
            let full = full.as_str();
            session
                .run(|sftp| async move { sftp.lstat_opt(full).await })
                .await
                .map_err(Failure::error)
        };
        let full = path(&self.job.task.key);
        let Some(_) = exists(self.job.task.key.clone()).await? else {
            return Ok(());
        };
        match self.job.conflicts.ask(full.clone()).await? {
            ConflictChoice::Overwrite => self.overwrite = true,
            ConflictChoice::Skip => return Err(Failure::Skipped(format!("{full} already exists"))),
            ConflictChoice::Rename => {
                let session = self.session.clone();
                let taken = |key: String| {
                    let session = session.clone();
                    async move {
                        let full = path(&key);
                        let full = full.as_str();
                        let found = session.run(|sftp| async move { sftp.lstat_opt(full).await }).await;
                        found.map(|a| a.is_some()).map_err(Failure::error)
                    }
                };
                self.job.task.key = self
                    .job
                    .conflicts
                    .rename_key(&self.job.task.bucket, &self.job.task.key, taken)
                    .await?;
            }
        }
        Ok(())
    }

    async fn send(&mut self, sftp: &Lease) -> Result<(), Stop> {
        let mut target = path(&self.job.task.key);
        let folder = target[..target.rfind('/').unwrap_or(0)].to_owned();
        sftp.make_folders(&folder).await?;

        let mut mode = None;
        if let Some(old) = sftp.lstat_opt(&target).await? {
            let old = if old.is_symlink() {
                // Replace the file it points to, not the link.
                target = sftp.realpath_str(&target).await?;
                sftp.stat_opt(&target).await?
            } else {
                Some(old)
            };
            if old.as_ref().is_some_and(|a| a.is_dir()) {
                return Err(CoreError::ssh(format!("{target} is a folder")).into());
            }
            mode = old.and_then(|a| a.permissions).map(|p| p & 0o7777);
        }

        let temp = match &self.temp {
            Some(temp) => temp.clone(),
            None => {
                let folder = &target[..target.rfind('/').unwrap_or(0)];
                let id = getrandom::u64().unwrap_or(self.job.task.id);
                let temp = format!("{folder}/.s3ops-{id:016x}.part");
                self.temp = Some(temp.clone());
                temp
            }
        };
        let flags = OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::TRUNCATE;
        let handle = sftp
            .open(&temp, flags, FileAttributes::empty())
            .await
            .map_err(|e| sftp_error(format!("create a file in {folder}/"), e))?
            .handle;
        let failed = |e| sftp_error(format!("write {target}"), e);
        self.write(sftp, handle.as_bytes()).await?;
        if let Some(mode) = mode {
            let attrs = FileAttributes {
                permissions: Some(mode),
                ..FileAttributes::empty()
            };
            if let Err(e) = sftp.fsetstat(handle.clone(), attrs).await {
                (self.job.warn)(format!("the permissions of the old file were not kept: {e}"));
            }
        }
        let size = sftp.fstat(handle.clone()).await.map_err(failed)?.attrs.size;
        // Reports a full disk on some servers.
        sftp.close(handle).await.map_err(failed)?;
        if size.is_some_and(|s| s != self.job.task.size) {
            return Err(CoreError::ssh(format!(
                "{target}: the server stored {} of {} bytes",
                size.unwrap_or(0),
                self.job.task.size
            ))
            .into());
        }
        self.place(sftp, &temp, &target).await?;
        self.temp = None;
        Ok(())
    }

    async fn write(&self, sftp: &Lease, handle: &[u8]) -> Result<(), Stop> {
        let local = self.job.task.local_path.clone();
        let mut file = blocking(move || File::open(local)).await.map_err(Stop::Local)?;
        let packet = sftp.write_len as usize;
        let depth = (WINDOW / packet).max(2);
        let failed = |e| sftp_error(format!("write {}", path(&self.job.task.key)), e);
        let mut pending = FuturesOrdered::new();
        let mut left = self.job.task.size;
        let mut offset = 0u64;
        let mut buf = Vec::new();
        while left > 0 {
            let len = left.min(1 << 20) as usize;
            buf.resize(len, 0);
            (file, buf) = blocking(move || file.read_exact(&mut buf).map(|()| (file, buf)))
                .await
                .map_err(Stop::Local)?;
            for data in buf.chunks(packet) {
                if let Some(limiter) = &self.job.limiter {
                    tokio::time::sleep(limiter.reserve(data.len())).await;
                }
                while pending.len() >= depth {
                    self.confirmed(pending.next().await).map_err(failed)?;
                }
                let sent = sftp.write_nowait(handle, offset, data).map_err(failed)?;
                let n = data.len() as u64;
                pending.push_back(async move { sent.await.map(|_| n) });
                offset += n;
            }
            left -= len as u64;
        }
        while let Some(reply) = pending.next().await {
            self.confirmed(Some(reply)).map_err(failed)?;
        }
        Ok(())
    }

    fn confirmed<E>(&self, reply: Option<Result<u64, E>>) -> Result<(), E> {
        let n = reply.transpose()?.unwrap_or(0);
        self.job.progress.fetch_add(n, Ordering::Relaxed);
        Ok(())
    }

    /// Moves the finished file to `target`; without Overwrite nothing is replaced.
    async fn place(&self, sftp: &Lease, temp: &str, target: &str) -> Result<(), Stop> {
        let failed = |e| sftp_error(format!("move the upload to {target}"), e);
        if self.overwrite && sftp.posix_rename {
            sftp.posix_rename(temp, target).await.map_err(failed)?;
            return Ok(());
        }
        if sftp.lstat_opt(target).await?.is_some() {
            if !self.overwrite {
                return Err(Stop::Local(Failure::Skipped(format!("{target} already exists"))));
            }
            // The plain rename of SFTP 3 refuses to replace a file.
            sftp.remove(target).await.map_err(failed)?;
        }
        sftp.rename(temp, target).await.map_err(failed)?;
        Ok(())
    }
}
