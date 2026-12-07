//! Core runtime: a tokio runtime on its own threads that executes [`Command`]s and reports
//! [`Event`]s, so the GUI thread never waits on I/O (NFR-1).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::{Account, SecretRef, Settings};
use crate::events::{Command, Event, ReqId};
use crate::s3::S3Session;
use crate::secrets::{Credentials, load_credentials};
use crate::{CoreError, Result};

/// Wakes the GUI after events were queued (wraps `egui::Context::request_repaint`).
pub type Repaint = Arc<dyn Fn() + Send + Sync>;

/// GUI-side handle; dropping it shuts the core runtime down.
pub struct CoreHandle {
    commands: mpsc::UnboundedSender<Command>,
    events: crossbeam_channel::Receiver<Event>,
    _runtime: Runtime,
}

impl CoreHandle {
    pub fn start(repaint: Repaint) -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("s3ops-core")
            .build()?;
        let (commands, rx) = mpsc::unbounded_channel();
        let (tx, events) = crossbeam_channel::unbounded();
        let dispatcher = Dispatcher {
            emitter: Emitter { tx, repaint },
            session: None,
            pending: None,
            unlocked: HashMap::new(),
            cancels: Arc::default(),
        };
        runtime.spawn(dispatcher.run(rx));
        Ok(Self {
            commands,
            events,
            _runtime: runtime,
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

#[derive(Clone)]
struct Emitter {
    tx: crossbeam_channel::Sender<Event>,
    repaint: Repaint,
}

impl Emitter {
    fn emit(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            (self.repaint)();
        }
    }
}

struct Dispatcher {
    emitter: Emitter,
    session: Option<Arc<S3Session>>,
    /// Master-password account waiting for `Unlock`.
    pending: Option<(Account, Settings)>,
    /// Keys decrypted this session, keyed by account; valid while the ciphertext is unchanged.
    unlocked: HashMap<Uuid, (SecretRef, Credentials)>,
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
                    blocking(move || load_credentials(&account, Some(password.expose()))).await
                };
                match loaded {
                    Ok(creds) => {
                        self.unlocked
                            .insert(account.id, (account.secret.clone(), creds.clone()));
                        self.activate(account, settings, creds);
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
                    let result = session.list_buckets().await.map_err(|e| e.to_string());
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
            } => {
                let Some(session) = self.session.clone() else {
                    self.emitter.emit(Event::Page {
                        req_id,
                        result: Err("no active account".into()),
                    });
                    return;
                };
                let token = self.register(req_id);
                let (emitter, cancels) = (self.emitter.clone(), self.cancels.clone());
                tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        () = token.cancelled() => {}
                        result = session.list_page(&bucket, &prefix, start_token, page_size) => {
                            emitter.emit(Event::Page { req_id, result: result.map_err(|e| e.to_string()) });
                        }
                    }
                    cancels.lock().expect("cancel registry poisoned").remove(&req_id);
                });
            }
            Command::CancelRequest { req_id } => {
                if let Some(token) = self.cancels.lock().expect("cancel registry poisoned").remove(&req_id) {
                    token.cancel();
                }
            }
            Command::TestConnection {
                req_id,
                account,
                settings,
                credentials,
            } => {
                let emitter = self.emitter.clone();
                let cached = self
                    .unlocked
                    .get(&account.id)
                    .filter(|(secret, _)| *secret == account.secret)
                    .map(|(_, creds)| creds.clone());
                tokio::spawn(async move {
                    let creds = match credentials.or(cached) {
                        Some(creds) => Ok(creds),
                        None => {
                            let account = account.clone();
                            blocking(move || load_credentials(&account, None)).await
                        }
                    };
                    let result = match creds {
                        Ok(creds) => S3Session::new(account, settings, creds)
                            .list_buckets()
                            .await
                            .map(|b| b.len())
                            .map_err(|e| e.to_string()),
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
        let account_id = account.id;
        if let Some((_, creds)) = self.unlocked.get(&account_id).filter(|(s, _)| *s == account.secret) {
            let creds = creds.clone();
            self.activate(account, settings, creds);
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
            blocking(move || load_credentials(&account, None)).await
        };
        match loaded {
            Ok(creds) => self.activate(account, settings, creds),
            Err(e) => self.emitter.emit(Event::AccountError {
                account_id,
                message: e.to_string(),
            }),
        }
    }

    fn activate(&mut self, account: Account, settings: Settings, creds: Credentials) {
        let account_id = account.id;
        self.session = Some(Arc::new(S3Session::new(account, settings, creds)));
        self.emitter.emit(Event::AccountReady { account_id });
    }

    fn register(&self, req_id: ReqId) -> CancellationToken {
        let token = CancellationToken::new();
        self.cancels
            .lock()
            .expect("cancel registry poisoned")
            .insert(req_id, token.clone());
        token
    }
}

/// Runs keyring access / key derivation off the async workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| CoreError::Io(std::io::Error::other(e)))?
}
