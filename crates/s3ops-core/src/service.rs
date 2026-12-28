//! Core runtime: a tokio runtime on its own threads that executes [`Command`]s and reports
//! [`Event`]s, so the GUI thread never waits on I/O (NFR-1).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::{Account, SecretRef, Settings};
use crate::events::{Command, Event, ReqId};
use crate::s3::S3Session;
use crate::secrets::{Secret, load_secret};
use crate::sftp::{SshPaths, trust};
use crate::storage::{Matcher, Storage, connect, renamed_key, search};
use crate::transfer::{
    CopyEntry, DownloadEntry, Journal, LogLevel, Manager, ManagerHandle, Msg, Restored, copy_blocker, copy_target,
    download_target, upload_entries,
};
use crate::{CoreError, Result, logging};

/// Wakes the GUI after events were queued (wraps `egui::Context::request_repaint`).
pub type Repaint = Arc<dyn Fn() + Send + Sync>;

/// GUI-side handle; dropping it shuts the core runtime down and flushes the transfer journal.
pub struct CoreHandle {
    commands: mpsc::UnboundedSender<Command>,
    events: crossbeam_channel::Receiver<Event>,
    runtime: Option<Runtime>,
    journal_writer: Option<JoinHandle<()>>,
}

impl CoreHandle {
    /// `journal_file` is the download journal (`transfers.db`, TRF-6). When it cannot be
    /// opened, downloads still work but do not survive a restart; an error is logged.
    /// `ssh` is only used by SFTP accounts.
    pub fn start(repaint: Repaint, journal_file: &Path, ssh: SshPaths) -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("s3ops-core")
            .build()?;
        let (commands, rx) = mpsc::unbounded_channel();
        let (tx, events) = crossbeam_channel::unbounded();
        let emitter = Emitter { tx, repaint };
        let journal_errors = emitter.clone();
        let (restored, journal_writer) = match Journal::open(journal_file, move |message| {
            journal_errors.emit(Event::Log {
                level: LogLevel::Error,
                message,
            })
        }) {
            Ok(o) => (
                Some(Restored {
                    journal: o.journal,
                    tasks: o.tasks,
                    next_id: o.next_id,
                }),
                Some(o.writer),
            ),
            Err(e) => {
                emitter.emit(Event::Log {
                    level: LogLevel::Error,
                    message: format!(
                        "Cannot open the transfer journal {}: {e}; downloads will not resume after a restart",
                        journal_file.display()
                    ),
                });
                (None, None)
            }
        };
        let transfers = {
            let _guard = runtime.enter();
            let sink = emitter.clone();
            Manager::spawn(Arc::new(move |event| sink.emit(event)), restored)
        };
        let dispatcher = Dispatcher {
            emitter,
            transfers,
            session: None,
            pending: None,
            unlocked: HashMap::new(),
            ssh,
            cancels: Arc::default(),
        };
        runtime.spawn(dispatcher.run(rx));
        Ok(Self {
            commands,
            events,
            runtime: Some(runtime),
            journal_writer,
        })
    }

    pub fn send(&self, command: Command) {
        // Fails only after the runtime is gone, i.e. during shutdown.
        let _ = self.commands.send(command);
    }

    pub fn try_recv(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

impl Drop for CoreHandle {
    fn drop(&mut self) {
        // Stopping the runtime drops every journal sender; the writer then commits what it
        // still holds and exits.
        drop(self.runtime.take());
        if let Some(writer) = self.journal_writer.take() {
            let _ = writer.join();
        }
    }
}

#[derive(Clone)]
struct Emitter {
    tx: crossbeam_channel::Sender<Event>,
    repaint: Repaint,
}

impl Emitter {
    /// Every Event log line also goes to the file log, and every failed request adds one
    /// (LOG-1).
    fn emit(&self, event: Event) {
        if let Some(message) = failure(&event) {
            self.emit(Event::Log {
                level: LogLevel::Error,
                message,
            });
        }
        if let Event::Log { level, message } = &event {
            logging::write(*level, message);
        }
        if self.tx.send(event).is_ok() {
            (self.repaint)();
        }
    }
}

/// Event log line for a failed request.
fn failure(event: &Event) -> Option<String> {
    let (what, error) = match event {
        Event::AccountError { message, .. } => ("Opening the account", message),
        Event::Buckets { result: Err(e), .. } => ("ListBuckets", e),
        Event::Page { result: Err(e), .. } => ("Listing", e),
        Event::Search { result: Err(e), .. } => ("Search", e),
        Event::BucketProps { result: Err(e), .. } => ("Bucket properties", e),
        Event::ObjectHead { result: Err(e), .. } => ("HeadObject", e),
        Event::WebUrls { result: Err(e), .. } => ("Web URLs", e),
        Event::Presigned { result: Err(e), .. } => ("Presign", e),
        Event::ConnectionTested { result: Err(e), .. } => ("Test connection", e),
        Event::FolderCreated { result: Err(e), .. } => ("Create folder", e),
        Event::Renamed { result: Err(e), .. } => ("Rename", e),
        _ => return None,
    };
    Some(format!("{what} failed: {error}"))
}

/// Renames `key` to the single-segment name `name`; moves that make up the rename are queued.
async fn rename_item(
    session: Arc<dyn Storage>,
    transfers: ManagerHandle,
    bucket: &str,
    key: &str,
    name: &str,
) -> std::result::Result<(), String> {
    let free_names = session.account().kind.capabilities().free_names;
    let new_key = renamed_key(key, name, free_names)?;
    if new_key == key {
        return Err("Enter a different name.".into());
    }
    let mut queue = |entries: Vec<CopyEntry>| {
        if !entries.is_empty() {
            transfers.send(Msg::EnqueueCopies {
                session: session.clone(),
                bucket: bucket.to_owned(),
                entries,
                as_move: true,
            });
        }
    };
    session
        .rename(bucket, key, &new_key, &mut queue)
        .await
        .map_err(|e| e.to_string())
}

/// Text of `e`; an unknown host key is also put to the user.
fn ask_about_host_key(emitter: &Emitter, e: CoreError, test: bool) -> String {
    let text = e.to_string();
    if let CoreError::UnknownHostKey(key) = e {
        emitter.emit(Event::UnknownHostKey { key: *key, test });
    }
    text
}

/// The S3-only side of `session`, or why the request cannot be answered.
fn s3_only(session: &dyn Storage) -> std::result::Result<&S3Session, String> {
    session
        .s3()
        .ok_or_else(|| "not available for this account type".to_owned())
}

struct Dispatcher {
    emitter: Emitter,
    transfers: ManagerHandle,
    session: Option<Arc<dyn Storage>>,
    /// Master-password account waiting for `Unlock`.
    pending: Option<(Account, Settings)>,
    /// Secrets decrypted this session, keyed by account; valid while the ciphertext is unchanged.
    unlocked: HashMap<Uuid, (SecretRef, Secret)>,
    ssh: SshPaths,
    cancels: Arc<Mutex<HashMap<ReqId, CancellationToken>>>,
}

impl Dispatcher {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Command>) {
        while let Some(command) = rx.recv().await {
            self.handle(command).await;
        }
    }

    async fn handle(&mut self, command: Command) {
        match command {
            Command::SetAccount { account, settings } => self.set_account(account, settings).await,
            Command::Unlock { account_id, password } => {
                let Some((account, settings)) = self.pending.take_if(|(a, _)| a.id == account_id) else {
                    return;
                };
                let loaded = {
                    let account = account.clone();
                    blocking(move || load_secret(&account, Some(password.expose()))).await
                };
                match loaded {
                    Ok(secret) => {
                        self.unlocked
                            .insert(account.id, (account.secret.clone(), secret.clone()));
                        self.activate(account, settings, secret);
                    }
                    Err(CoreError::WrongPassword) => {
                        self.pending = Some((account, settings));
                        self.emitter.emit(Event::NeedMasterPassword {
                            account_id,
                            wrong_password: true,
                        });
                    }
                    Err(e) => self.emitter.emit(Event::AccountError {
                        account_id,
                        message: e.to_string(),
                    }),
                }
            }
            Command::ListBuckets => {
                let Some(session) = self.session.clone() else { return };
                let emitter = self.emitter.clone();
                tokio::spawn(async move {
                    let result = session.list_buckets().await.map_err(|e| ask_about_host_key(&emitter, e, false));
                    emitter.emit(Event::Buckets {
                        account_id: session.account().id,
                        result,
                    });
                });
            }
            Command::ListPage {
                req_id,
                bucket,
                prefix,
                start_token,
                page_size,
            } => self.request(
                req_id,
                |e| Event::Page { req_id, result: Err(e) },
                move |s, emitter| async move {
                    let result = s.list_page(&bucket, &prefix, start_token, page_size).await;
                    emitter.emit(Event::Page {
                        req_id,
                        result: result.map_err(|e| e.to_string()),
                    });
                },
            ),
            Command::Search {
                req_id,
                bucket,
                prefix,
                pattern,
            } => self.request(
                req_id,
                |e| Event::Search { req_id, result: Err(e) },
                move |s, emitter| async move {
                    let matcher = match Matcher::new(&pattern) {
                        Ok(m) => m,
                        Err(e) => return emitter.emit(Event::Search { req_id, result: Err(e) }),
                    };
                    let max_results = s.settings().general.search_max_results as usize;
                    let chunks = |chunk| {
                        emitter.emit(Event::Search {
                            req_id,
                            result: Ok(chunk),
                        })
                    };
                    if let Err(e) = search(&*s, &bucket, &prefix, &matcher, max_results, chunks).await {
                        emitter.emit(Event::Search {
                            req_id,
                            result: Err(e.to_string()),
                        });
                    }
                },
            ),
            Command::BucketProps { req_id, bucket } => self.request(
                req_id,
                |e| Event::BucketProps { req_id, result: Err(e) },
                move |s, emitter| async move {
                    let result = match s3_only(&*s) {
                        Ok(s3) => s3.bucket_props(&bucket).await.map_err(|e| e.to_string()),
                        Err(e) => Err(e),
                    };
                    emitter.emit(Event::BucketProps { req_id, result });
                },
            ),
            Command::HeadObject { req_id, bucket, key } => self.request(
                req_id,
                |e| Event::ObjectHead { req_id, result: Err(e) },
                move |s, emitter| async move {
                    let result = s.head_object(&bucket, &key).await.map_err(|e| e.to_string());
                    emitter.emit(Event::ObjectHead { req_id, result });
                },
            ),
            Command::WebUrls { req_id, bucket, keys } => self.request(
                req_id,
                |e| Event::WebUrls { req_id, result: Err(e) },
                move |s, emitter| async move {
                    let result = match s3_only(&*s) {
                        Ok(s3) => s3.web_urls(&bucket, keys).await.map_err(|e| e.to_string()),
                        Err(e) => Err(e),
                    };
                    emitter.emit(Event::WebUrls { req_id, result });
                },
            ),
            Command::Presign {
                req_id,
                bucket,
                key,
                expires_s,
            } => self.request(
                req_id,
                |e| Event::Presigned { req_id, result: Err(e) },
                move |s, emitter| async move {
                    let result = match s3_only(&*s) {
                        Ok(s3) => s3.presign_get(&bucket, &key, expires_s).await.map_err(|e| e.to_string()),
                        Err(e) => Err(e),
                    };
                    emitter.emit(Event::Presigned { req_id, result });
                },
            ),
            Command::EnqueueUploads { bucket, prefix, paths } => {
                let Some(session) = self.session.clone() else {
                    self.emitter.emit(Event::Log {
                        level: LogLevel::Error,
                        message: "Cannot upload: no active account".into(),
                    });
                    return;
                };
                let (transfers, emitter) = (self.transfers.clone(), self.emitter.clone());
                tokio::spawn(async move {
                    let walked = tokio::task::spawn_blocking(move || upload_entries(&prefix, &paths)).await;
                    match walked {
                        Ok(Ok(entries)) if entries.is_empty() => emitter.emit(Event::Log {
                            level: LogLevel::Warn,
                            message: "Nothing to upload: the selection contains no files".into(),
                        }),
                        Ok(Ok(entries)) => transfers.send(Msg::Enqueue {
                            session,
                            bucket,
                            entries,
                        }),
                        Ok(Err(e)) => emitter.emit(Event::Log {
                            level: LogLevel::Error,
                            message: format!("Cannot read the selected files: {e}"),
                        }),
                        Err(e) => emitter.emit(Event::Log {
                            level: LogLevel::Error,
                            message: e.to_string(),
                        }),
                    }
                });
            }
            Command::EnqueueDownloads {
                bucket,
                root,
                files,
                prefixes,
                target_dir,
            } => {
                let Some(session) = self.session.clone() else {
                    self.emitter.emit(Event::Log {
                        level: LogLevel::Error,
                        message: "Cannot download: no active account".into(),
                    });
                    return;
                };
                let (transfers, emitter) = (self.transfers.clone(), self.emitter.clone());
                tokio::spawn(async move {
                    let entry = |key: &str, size: u64| {
                        download_target(&target_dir, &root, key).map(|path| DownloadEntry {
                            key: key.to_owned(),
                            path,
                            size,
                        })
                    };
                    let send = |entries: Vec<DownloadEntry>| {
                        if !entries.is_empty() {
                            transfers.send(Msg::EnqueueDownloads {
                                session: session.clone(),
                                bucket: bucket.clone(),
                                entries,
                            });
                        }
                    };
                    send(files.iter().filter_map(|(key, size)| entry(key, *size)).collect());
                    // Folders are expanded one listing page at a time, so a huge folder starts
                    // downloading before it is fully listed (FIL-3).
                    for prefix in prefixes {
                        let mut found = 0;
                        let listed = session
                            .list_flat(&bucket, &prefix, &mut |objects, _| {
                                let entries: Vec<DownloadEntry> = objects
                                    .iter()
                                    .filter_map(|o| entry(&o.key, o.size))
                                    .collect();
                                found += entries.len();
                                send(entries);
                                true
                            })
                            .await;
                        match listed {
                            Err(e) => emitter.emit(Event::Log {
                                level: LogLevel::Error,
                                message: format!("Cannot list {prefix} for download: {e}"),
                            }),
                            Ok(()) if found == 0 => emitter.emit(Event::Log {
                                level: LogLevel::Warn,
                                message: format!("Nothing to download in {prefix}"),
                            }),
                            Ok(()) => {}
                        }
                    }
                });
            }
            Command::EnqueueCopies {
                bucket,
                root,
                dest_prefix,
                files,
                prefixes,
                as_move,
            } => {
                let Some(session) = self.session.clone() else {
                    self.emitter.emit(Event::Log {
                        level: LogLevel::Error,
                        message: "Cannot copy: no active account".into(),
                    });
                    return;
                };
                if let Some(why) = copy_blocker(&bucket, &root, &prefixes, &bucket, &dest_prefix) {
                    self.emitter.emit(Event::Log {
                        level: LogLevel::Warn,
                        message: format!("Paste refused: {why}"),
                    });
                    return;
                }
                let can = session.account().kind.capabilities();
                if !as_move && !can.server_copy {
                    self.emitter.emit(Event::Log {
                        level: LogLevel::Warn,
                        message: "Paste refused: this account type can only move (Cut), not copy".into(),
                    });
                    return;
                }
                let (transfers, emitter) = (self.transfers.clone(), self.emitter.clone());
                tokio::spawn(async move {
                    let entry = |key: &str, size: u64| CopyEntry {
                        key: key.to_owned(),
                        dest_key: copy_target(&dest_prefix, &root, key),
                        size,
                    };
                    let send = |entries: Vec<CopyEntry>| {
                        if !entries.is_empty() {
                            transfers.send(Msg::EnqueueCopies {
                                session: session.clone(),
                                bucket: bucket.clone(),
                                entries,
                                as_move,
                            });
                        }
                    };
                    send(files.iter().map(|(key, size)| entry(key, *size)).collect());
                    if can.native_rename {
                        return send(prefixes.iter().map(|prefix| entry(prefix, 0)).collect());
                    }
                    // Folders are expanded one listing page at a time so a huge folder starts
                    // copying before it is fully listed (as with downloads).
                    for prefix in prefixes {
                        let mut found = 0;
                        let listed = session
                            .list_flat(&bucket, &prefix, &mut |objects, _| {
                                let entries: Vec<CopyEntry> =
                                    objects.iter().map(|o| entry(&o.key, o.size)).collect();
                                found += entries.len();
                                send(entries);
                                true
                            })
                            .await;
                        match listed {
                            Err(e) => emitter.emit(Event::Log {
                                level: LogLevel::Error,
                                message: format!("Cannot list {prefix} for copying: {e}"),
                            }),
                            Ok(()) if found == 0 => emitter.emit(Event::Log {
                                level: LogLevel::Warn,
                                message: format!("Nothing to copy in {prefix}"),
                            }),
                            Ok(()) => {}
                        }
                    }
                });
            }
            Command::EnqueueDeletes { bucket, keys } => {
                let Some(session) = self.session.clone() else {
                    self.emitter.emit(Event::Log {
                        level: LogLevel::Error,
                        message: "Cannot delete: no active account".into(),
                    });
                    return;
                };
                if !keys.is_empty() {
                    self.transfers.send(Msg::EnqueueDeletes { session, bucket, keys });
                }
            }
            Command::CreateFolder { bucket, key } => {
                let Some(session) = self.session.clone() else {
                    self.emitter.emit(Event::FolderCreated { bucket, key, result: Err("no active account".into()) });
                    return;
                };
                let emitter = self.emitter.clone();
                tokio::spawn(async move {
                    let result = session.create_folder(&bucket, &key).await.map_err(|e| e.to_string());
                    if result == Ok(true) {
                        emitter.emit(Event::Log { level: LogLevel::Info, message: format!("Created folder {bucket}/{key}") });
                    }
                    emitter.emit(Event::FolderCreated { bucket, key, result });
                });
            }
            Command::Rename { bucket, key, name } => {
                let Some(session) = self.session.clone() else {
                    self.emitter.emit(Event::Renamed { bucket, key, result: Err("no active account".into()) });
                    return;
                };
                let (emitter, transfers) = (self.emitter.clone(), self.transfers.clone());
                tokio::spawn(async move {
                    let result = rename_item(session, transfers, &bucket, &key, &name).await;
                    emitter.emit(Event::Renamed { bucket, key, result });
                });
            }
            Command::ResolveConflict {
                prompt_id,
                choice,
                apply_all,
            } => self.transfers.send(Msg::Resolve {
                prompt_id,
                choice,
                apply_all,
            }),
            Command::UpdateSettings(settings) => {
                if let Some((_, pending)) = &mut self.pending {
                    *pending = settings.clone();
                }
                // Running transfers keep the session (and settings) they started with.
                if let Some(session) = &self.session {
                    let session = session.with_settings(settings);
                    self.transfers.send(Msg::Session(Some(session.clone())));
                    self.session = Some(session);
                }
            }
            Command::TaskCtl { id, action } => self.transfers.send(Msg::Ctl(id, action)),
            Command::TaskCtlAll(action) => self.transfers.send(Msg::CtlAll(action)),
            Command::CancelRequest { req_id } => {
                if let Some(token) = self.cancels.lock().expect("cancel registry poisoned").remove(&req_id) {
                    token.cancel();
                }
            }
            Command::TrustHostKey(key) => {
                let ssh = self.ssh.clone();
                let (host, fingerprint) = (key.host.clone(), key.fingerprint.clone());
                let (level, message) = match blocking(move || trust(&ssh, &key)).await {
                    Ok(()) => (LogLevel::Info, format!("Host key of {host} accepted: {fingerprint}")),
                    Err(e) => (LogLevel::Error, format!("Cannot store the host key of {host}: {e}")),
                };
                self.emitter.emit(Event::Log { level, message });
            }
            Command::TestConnection {
                req_id,
                account,
                settings,
                secret,
            } => {
                let emitter = self.emitter.clone();
                let ssh = self.ssh.clone();
                let cached = self
                    .unlocked
                    .get(&account.id)
                    .filter(|(stored, _)| *stored == account.secret)
                    .map(|(_, secret)| secret.clone());
                tokio::spawn(async move {
                    let secret = match secret.or(cached) {
                        Some(secret) => Ok(secret),
                        None => {
                            let account = account.clone();
                            blocking(move || load_secret(&account, None)).await
                        }
                    };
                    let session = secret.and_then(|secret| connect(account, settings, secret, &ssh));
                    let result = match session {
                        Ok(session) => session
                            .list_buckets()
                            .await
                            .map(|b| b.len())
                            .map_err(|e| ask_about_host_key(&emitter, e, true)),
                        Err(CoreError::NeedPassword) => Err("unlock the account or enter its keys first".into()),
                        Err(e) => Err(e.to_string()),
                    };
                    emitter.emit(Event::ConnectionTested { req_id, result });
                });
            }
        }
    }

    async fn set_account(&mut self, account: Account, settings: Settings) {
        self.pending = None;
        self.session = None;
        self.transfers.send(Msg::Session(None));
        let account_id = account.id;
        if let Some((_, secret)) = self.unlocked.get(&account_id).filter(|(s, _)| *s == account.secret) {
            let secret = secret.clone();
            self.activate(account, settings, secret);
            return;
        }
        if matches!(account.secret, SecretRef::Master(_)) {
            self.pending = Some((account, settings));
            self.emitter.emit(Event::NeedMasterPassword {
                account_id,
                wrong_password: false,
            });
            return;
        }
        let loaded = {
            let account = account.clone();
            blocking(move || load_secret(&account, None)).await
        };
        match loaded {
            Ok(secret) => self.activate(account, settings, secret),
            Err(e) => self.emitter.emit(Event::AccountError {
                account_id,
                message: e.to_string(),
            }),
        }
    }

    fn activate(&mut self, account: Account, settings: Settings, secret: Secret) {
        let account_id = account.id;
        let session = match connect(account, settings, secret, &self.ssh) {
            Ok(session) => session,
            Err(e) => {
                return self.emitter.emit(Event::AccountError {
                    account_id,
                    message: e.to_string(),
                });
            }
        };
        self.transfers.send(Msg::Session(Some(session.clone())));
        self.session = Some(session);
        self.emitter.emit(Event::AccountReady { account_id });
    }

    /// Runs a cancellable request against the active session. Without one, `missing` builds the
    /// error event.
    fn request<F, Fut>(&self, req_id: ReqId, missing: impl FnOnce(String) -> Event, run: F)
    where
        F: FnOnce(Arc<dyn Storage>, Emitter) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let Some(session) = self.session.clone() else {
            self.emitter.emit(missing("no active account".into()));
            return;
        };
        let token = CancellationToken::new();
        self.cancels
            .lock()
            .expect("cancel registry poisoned")
            .insert(req_id, token.clone());
        let cancels = self.cancels.clone();
        let work = run(session, self.emitter.clone());
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = token.cancelled() => {}
                () = work => {}
            }
            cancels.lock().expect("cancel registry poisoned").remove(&req_id);
        });
    }
}

/// Runs keyring access / key derivation off the async workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| CoreError::Io(std::io::Error::other(e)))?
}
