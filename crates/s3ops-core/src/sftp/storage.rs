//! [`Storage`] for SFTP: browsing, renames and deletes; transfers are in `upload` and `download`.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use russh_sftp::protocol::FileAttributes;

use super::download::Download;
use super::session::{Channel, Lease, Listing, SftpSession, Use, path, sftp_error};
use super::upload::Upload;
use crate::config::{Account, Settings};
use crate::format::{human_size, local_time};
use crate::s3::ObjectHead;
use crate::storage::{BucketInfo, ObjectInfo, OnObjects, Page, Storage};
use crate::transfer::{CopyEntry, DownloadJob, Failure, Job, TaskKind, UploadJob, backoff};
use crate::{CoreError, Result};

/// Batch size of a recursive listing.
const BATCH: usize = 1000;
/// Symlinks looked up at once.
const LOOKUPS: usize = 32;

fn info(key: String, a: &FileAttributes) -> ObjectInfo {
    ObjectInfo {
        key,
        size: a.size.unwrap_or(0),
        last_modified: a.mtime.map(i64::from),
        storage_class: a.permissions.map(|_| mode_text(a)),
    }
}

/// As in `ls -l`, e.g. `-rw-r--r--`.
fn mode_text(a: &FileAttributes) -> String {
    let kind = match a.permissions.unwrap_or(0) & 0o170000 {
        0o040000 => 'd',
        0o120000 => 'l',
        0o010000 => 'p',
        0o020000 => 'c',
        0o060000 => 'b',
        0o140000 => 's',
        _ => '-',
    };
    format!("{kind}{}", a.permissions())
}

/// Entries below `prefix`, sorted. Symlinks count as what they point to.
async fn list(channel: &Channel, prefix: &str) -> Result<Listing> {
    let mut listing = Listing::default();
    let mut links = Vec::new();
    for (name, attrs) in channel.read_folder(&path(prefix)).await? {
        let key = format!("{prefix}{name}");
        if attrs.is_symlink() {
            links.push((key, attrs));
        } else if attrs.is_dir() {
            listing.folders.push(format!("{key}/"));
        } else {
            listing.files.push(info(key, &attrs));
        }
    }
    let mut links = links.into_iter();
    let mut lookups = FuturesUnordered::new();
    loop {
        while lookups.len() < LOOKUPS
            && let Some((key, link)) = links.next()
        {
            lookups.push(async move {
                let target = channel.stat(path(&key)).await.map(|a| a.attrs);
                (key, link, target)
            });
        }
        let Some((key, link, target)) = lookups.next().await else {
            break;
        };
        match target {
            Ok(a) if a.is_dir() => listing.folders.push(format!("{key}/")),
            Ok(a) => listing.files.push(ObjectInfo {
                storage_class: Some(mode_text(&link)),
                ..info(key, &a)
            }),
            // Dangling, or not ours to look at.
            Err(_) => listing.files.push(info(key, &link)),
        }
    }
    listing.folders.sort();
    listing.files.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(listing)
}

fn page(listing: &Listing, start: usize, size: usize) -> Page {
    let folders = listing.folders.len();
    let total = folders + listing.files.len();
    let (start, end) = (start.min(total), start.saturating_add(size).min(total));
    Page {
        folders: listing.folders[start.min(folders)..end.min(folders)].to_vec(),
        objects: listing.files[start.max(folders) - folders..end.max(folders) - folders].to_vec(),
        next_token: (end < total).then(|| end.to_string()),
    }
}

#[async_trait]
impl Storage for SftpSession {
    fn account(&self) -> &Account {
        &self.account
    }

    fn settings(&self) -> &Settings {
        &self.settings
    }

    fn with_settings(&self, settings: Settings) -> Arc<dyn Storage> {
        Arc::new(Self {
            settings,
            ..self.clone()
        })
    }

    /// The file system as the one container, with the folder to open first.
    async fn list_buckets(&self) -> Result<Vec<BucketInfo>> {
        self.reset_refusal().await;
        let start = self.config()?.start_dir.trim();
        let start = match start.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => rest.trim_start_matches('/'),
            _ => start,
        };
        let start = if start.is_empty() { "." } else { start };
        let home = self
            .run(|sftp| async move {
                let full = sftp.realpath_str(start).await?;
                match sftp.stat_opt(&full).await? {
                    Some(a) if a.is_dir() => Ok(full),
                    Some(_) => Err(CoreError::ssh(format!("the start folder {full} is not a folder"))),
                    None => Err(CoreError::ssh(format!("the start folder {full} does not exist"))),
                }
            })
            .await?;
        let home = home.trim_matches('/');
        Ok(vec![BucketInfo {
            name: String::new(),
            created: None,
            region: None,
            home: Some(if home.is_empty() {
                String::new()
            } else {
                format!("{home}/")
            }),
        }])
    }

    /// SFTP has no paged listing: the folder is read once and later pages come from memory.
    async fn list_page(
        &self,
        _bucket: &str,
        prefix: &str,
        start_token: Option<String>,
        page_size: u32,
    ) -> Result<Page> {
        let start = start_token.as_deref().and_then(|t| t.parse().ok()).unwrap_or(0);
        if start > 0 {
            let cached = self.shared.listing.lock().expect("listing cache poisoned").clone();
            if let Some((_, listing)) = cached.filter(|(p, _)| p == prefix) {
                return Ok(page(&listing, start, page_size as usize));
            }
        }
        let listing = self
            .run(|sftp| async move { list(&sftp, prefix).await })
            .await
            .map(Arc::new)?;
        *self.shared.listing.lock().expect("listing cache poisoned") = Some((prefix.to_owned(), listing.clone()));
        Ok(page(&listing, start, page_size as usize))
    }

    /// Files only. Symlinked folders below `prefix` are not entered (they may form loops), and
    /// neither devices, pipes nor sockets are reported.
    async fn list_flat(&self, _bucket: &str, prefix: &str, on_objects: OnObjects<'_>) -> Result<()> {
        let mut pending = vec![prefix.to_owned()];
        let mut batch: Vec<ObjectInfo> = Vec::new();
        while let Some(folder) = pending.pop() {
            let entries = self
                .run(|sftp| {
                    let folder = path(&folder);
                    async move { sftp.read_folder(&folder).await }
                })
                .await;
            let mut entries = match entries {
                Ok(entries) => entries,
                // One unreadable folder does not spoil a search of the whole tree.
                Err(e) if folder != prefix && !e.is_transient() => {
                    tracing::warn!("skipped: {e}");
                    continue;
                }
                Err(e) => return Err(e),
            };
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut folders = Vec::new();
            for (name, attrs) in entries {
                let key = format!("{folder}{name}");
                if attrs.is_dir() {
                    folders.push(format!("{key}/"));
                } else if attrs.is_symlink() {
                    let target = self
                        .run(|sftp| {
                            let path = path(&key);
                            async move { sftp.stat_opt(&path).await }
                        })
                        .await;
                    if let Ok(Some(a)) = target
                        && a.is_regular()
                    {
                        batch.push(info(key, &a));
                    }
                } else if attrs.is_regular() || attrs.permissions.is_none() {
                    batch.push(info(key, &attrs));
                }
            }
            pending.extend(folders.into_iter().rev());
            while batch.len() >= BATCH {
                let rest = batch.split_off(BATCH);
                if !on_objects(&std::mem::replace(&mut batch, rest), false) {
                    return Ok(());
                }
            }
        }
        on_objects(&batch, true);
        Ok(())
    }

    async fn head_object(&self, _bucket: &str, key: &str) -> Result<ObjectHead> {
        let full = path(key);
        let full = full.as_str();
        let (link, target) = self
            .run(|sftp| async move {
                let own = sftp
                    .lstat_opt(full)
                    .await?
                    .ok_or_else(|| CoreError::ssh(format!("{full} no longer exists")))?;
                if !own.is_symlink() {
                    return Ok((None, Some(own)));
                }
                let to = sftp.readlink(full).await.ok().and_then(|n| n.files.into_iter().next());
                let to = to.map(|f| f.filename).unwrap_or_default();
                Ok((Some(to), sftp.stat_opt(full).await?))
            })
            .await?;
        let mut rows = vec![("Path".to_owned(), full.to_owned())];
        let mut row = |name: &str, value: Option<String>| {
            if let Some(value) = value {
                rows.push((name.to_owned(), value));
            }
        };
        row("Symlink to", link);
        match target {
            Some(a) => {
                row("Size", a.size.map(|n| format!("{} ({n} bytes)", human_size(n))));
                row("Last Modified", a.mtime.map(|t| local_time(t.into())));
                row("Last Accessed", a.atime.map(|t| local_time(t.into())));
                row(
                    "Permissions",
                    a.permissions.map(|p| format!("{} ({:04o})", mode_text(&a), p & 0o7777)),
                );
                row("Owner (UID)", a.uid.map(|n| n.to_string()));
                row("Group (GID)", a.gid.map(|n| n.to_string()));
            }
            None => row("Target", Some("missing".to_owned())),
        }
        Ok(ObjectHead {
            headers: Vec::new(),
            details: rows,
        })
    }

    async fn create_folder(&self, _bucket: &str, key: &str) -> Result<bool> {
        let full = path(key);
        let full = full.as_str();
        self.run(|sftp| async move { sftp.make_folders(full).await }).await
    }

    /// Native rename; nothing is queued.
    async fn rename(
        &self,
        _bucket: &str,
        key: &str,
        new_key: &str,
        _queue: &mut (dyn FnMut(Vec<CopyEntry>) + Send),
    ) -> Result<()> {
        let lease = self.lease(Use::Browse).await?;
        let done = rename(&lease, key, new_key).await;
        match &done {
            Ok(()) => lease.keep(),
            Err(e) if e.is_transient() => self.discard(&lease).await,
            Err(_) => {}
        }
        done
    }

    async fn upload(self: Arc<Self>, job: UploadJob) -> Result<(), Failure> {
        Upload::new(self, job).run().await
    }

    async fn download(self: Arc<Self>, job: DownloadJob) -> Result<(), Failure> {
        Download { session: self, job }.run().await
    }

    /// Moves are renames; SFTP cannot copy on the server.
    async fn copy(self: Arc<Self>, job: Job) -> Result<(), Failure> {
        let Some(dest) = job.task.dest.as_ref().filter(|_| job.task.kind == TaskKind::Move) else {
            return Err(Failure::Error("SFTP cannot copy on the server".into()));
        };
        let work = async {
            let lease = self.lease(Use::Transfer).await?;
            let done = rename(&lease, &job.task.key, &dest.key).await;
            match &done {
                Ok(()) => lease.keep(),
                Err(e) if e.is_transient() => self.discard(&lease).await,
                Err(_) => {}
            }
            done
        };
        tokio::select! {
            () = job.cancel.cancelled() => Err(Failure::Cancelled),
            r = work => r.map_err(Failure::error),
        }
    }

    async fn delete(self: Arc<Self>, job: Job) -> Result<(), Failure> {
        let mut attempt = 0;
        loop {
            let result = tokio::select! {
                () = job.cancel.cancelled() => return Err(Failure::Cancelled),
                r = self.delete_once(&job) => r,
            };
            match result {
                Err(e) if e.is_transient() && attempt < self.settings.network.max_retries => {
                    (job.warn)(format!("{e}; trying again"));
                    let pause = tokio::time::sleep(backoff(attempt, &self.settings.network));
                    tokio::select! {
                        () = job.cancel.cancelled() => return Err(Failure::Cancelled),
                        () = pause => attempt += 1,
                    }
                }
                other => return other.map_err(Failure::error),
            }
        }
    }
}

/// Never replaces anything: `new_key` must be free.
async fn rename(sftp: &Lease, key: &str, new_key: &str) -> Result<()> {
    let (from, to) = (path(key), path(new_key));
    if sftp.lstat_opt(&to).await?.is_some() {
        return Err(CoreError::Refused(format!("{to} already exists.")));
    }
    if sftp.lstat_opt(&from).await?.is_none() {
        return Err(CoreError::Refused(format!("{from} no longer exists.")));
    }
    let done = sftp.rename(&from, &to).await;
    done.map(drop)
        .map_err(|e| sftp_error(format!("rename {from} to {to} (not possible between file systems)"), e))
}

/// Path to delete for `key`; the root and `.`/`..` are refused.
fn delete_target(key: &str) -> Result<String> {
    let target = path(key);
    match target.rsplit('/').next() {
        None | Some("" | "." | "..") => Err(CoreError::Refused(format!("{target} cannot be deleted."))),
        Some(_) => Ok(target),
    }
}

/// Whether deleting must descend: real folders only, a symlink is removed itself.
fn has_children(a: &FileAttributes) -> bool {
    a.is_dir() && !a.is_symlink()
}

impl SftpSession {
    /// Deletes a file, or a folder with everything in it. Symlinks are removed, never followed.
    async fn delete_once(&self, job: &Job) -> Result<()> {
        let top = delete_target(&job.task.key)?;
        let lease = self.lease(Use::Transfer).await?;
        let done = self.delete_tree(&lease, &top, job).await;
        match &done {
            Ok(()) => lease.keep(),
            Err(e) if e.is_transient() => self.discard(&lease).await,
            Err(_) => {}
        }
        done
    }

    async fn delete_tree(&self, sftp: &Lease, top: &str, job: &Job) -> Result<()> {
        let count = || job.progress.fetch_add(1, Ordering::Relaxed);
        let Some(attrs) = sftp.lstat_opt(top).await? else {
            return Ok(()); // already gone, e.g. on Retry
        };
        if !has_children(&attrs) {
            remove_file(sftp, top).await?;
            count();
            return Ok(());
        }
        // Folders are visited twice: to empty them, then to remove them.
        let mut pending = vec![top.to_owned()];
        let mut emptied = HashSet::new();
        while let Some(folder) = pending.last().cloned() {
            if emptied.contains(&folder) {
                pending.pop();
                sftp.rmdir(&folder)
                    .await
                    .map_err(|e| sftp_error(format!("delete folder {folder}"), e))?;
                count();
                continue;
            }
            for (name, attrs) in sftp.read_folder(&folder).await? {
                let child = format!("{folder}/{name}");
                if has_children(&attrs) {
                    pending.push(child);
                } else {
                    remove_file(sftp, &child).await?;
                    count();
                }
            }
            emptied.insert(folder);
        }
        Ok(())
    }
}

async fn remove_file(sftp: &Lease, path: &str) -> Result<()> {
    match sftp.remove(path).await {
        Ok(_) => Ok(()),
        Err(e) => match sftp.lstat_opt(path).await? {
            None => Ok(()),
            Some(_) => Err(sftp_error(format!("delete {path}"), e)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_cover_folders_then_files() {
        let listing = Listing {
            folders: vec!["a/".into(), "b/".into(), "c/".into()],
            files: ["x", "y"].map(|k| info(k.into(), &FileAttributes::empty())).to_vec(),
        };
        let names = |p: &Page| {
            let files = p.objects.iter().map(|o| o.key.clone());
            p.folders.iter().cloned().chain(files).collect::<Vec<_>>()
        };
        let first = page(&listing, 0, 2);
        assert_eq!(
            (names(&first), first.next_token.as_deref()),
            (vec!["a/".into(), "b/".into()], Some("2"))
        );
        let second = page(&listing, 2, 2);
        assert_eq!(
            (names(&second), second.next_token.as_deref()),
            (vec!["c/".into(), "x".into()], Some("4"))
        );
        let last = page(&listing, 4, 2);
        assert_eq!((names(&last), last.next_token), (vec!["y".into()], None));
        assert!(page(&listing, 9, 2).is_empty());
    }

    #[test]
    fn deletes_neither_the_root_nor_through_symlinks() {
        for key in ["", "/", "//", ".", "..", "a/..", "a/../"] {
            assert!(delete_target(key).is_err(), "{key:?}");
        }
        assert_eq!(delete_target("a/b/").unwrap(), "/a/b");
        let with = |permissions| FileAttributes {
            permissions: Some(permissions),
            ..FileAttributes::empty()
        };
        assert!(has_children(&with(0o040755)));
        assert!(!has_children(&with(0o120777)) && !has_children(&with(0o100644)));
        assert!(!has_children(&FileAttributes::empty()));
    }

    #[test]
    fn paths() {
        assert_eq!(path(""), "/");
        assert_eq!(path("a/b/"), "/a/b");
        assert_eq!(path("a/b"), "/a/b");
    }
}
