//! One SSH connection per account, shared by browsing and transfers, with a pool of SFTP
//! channels on it. A lost connection is replaced by the next request.

use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, Handle};
use russh::keys::{Algorithm, PublicKeyOrCertificate};
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::rawsession::Limits;
use russh_sftp::protocol::{FileAttributes, StatusCode};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use super::auth::Target;
use super::{SshPaths, host_keys};
use crate::config::{Account, Settings, SftpConfig};
use crate::secrets::Secret;
use crate::storage::ObjectInfo;
use crate::{CoreError, Result};

/// OpenSSH allows 10 channels per connection by default.
const TRANSFER_CHANNELS: usize = 6;
const BROWSE_CHANNELS: usize = 2;
/// Covers confirming a signature in the agent (touch, password manager).
const LOGIN_TIMEOUT: Duration = Duration::from_secs(120);
const KEEPALIVE: Duration = Duration::from_secs(15);
/// Data packet size every server must support; larger ones only when the server says so.
const PACKET: u32 = 32 * 1024;
const MAX_PACKET: u64 = 255 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Use {
    Browse,
    Transfer,
}

#[derive(Clone)]
pub(crate) struct SftpSession {
    pub(super) account: Account,
    pub(super) settings: Settings,
    pub(super) secret: Secret,
    pub(super) paths: SshPaths,
    pub(super) shared: Arc<Shared>,
}

pub(super) struct Shared {
    connection: tokio::sync::Mutex<State>,
    transfers: Arc<Semaphore>,
    browsing: Arc<Semaphore>,
    /// Last listed folder, so its next pages need no new listing.
    pub listing: Mutex<Option<(String, Arc<Listing>)>>,
}

#[derive(Default)]
pub(super) struct Listing {
    pub folders: Vec<String>,
    pub files: Vec<ObjectInfo>,
}

enum State {
    Closed,
    Open(Arc<Connection>),
    /// Login refused. Not tried again until the user does something: repeated failures (one per
    /// queued file) get clients banned.
    Refused(String),
}

struct Connection {
    handle: Handle<Client>,
    idle: Mutex<Vec<Channel>>,
}

/// An SFTP channel and what its server allows.
pub(super) struct Channel {
    raw: RawSftpSession,
    pub posix_rename: bool,
    pub read_len: u32,
    pub write_len: u32,
}

impl Deref for Channel {
    type Target = RawSftpSession;

    fn deref(&self) -> &RawSftpSession {
        &self.raw
    }
}

/// A borrowed channel. It goes back to the pool only after [`Lease::keep`]: an interrupted
/// operation may leave open handles behind, which closing the channel cleans up.
pub(super) struct Lease {
    channel: Option<Channel>,
    connection: Arc<Connection>,
    clean: AtomicBool,
    _permit: OwnedSemaphorePermit,
}

impl Lease {
    pub fn keep(&self) {
        self.clean.store(true, Ordering::Relaxed);
    }
}

impl Deref for Lease {
    type Target = Channel;

    fn deref(&self) -> &Channel {
        self.channel.as_ref().expect("taken only on drop")
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.clean.load(Ordering::Relaxed)
            && let Some(channel) = self.channel.take()
        {
            self.connection
                .idle
                .lock()
                .expect("channel pool poisoned")
                .push(channel);
        }
    }
}

/// Checks the server's host key and remembers why it was refused.
pub(super) struct Client {
    paths: SshPaths,
    known_as: (String, u16),
    refused: Arc<Mutex<Option<CoreError>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, russh::Error> {
        let (host, port) = &self.known_as;
        match host_keys::check(&self.paths, host, *port, &key.public_key()) {
            Ok(()) => Ok(true),
            Err(e) => {
                *self.refused.lock().expect("host key slot poisoned") = Some(e);
                Ok(false)
            }
        }
    }
}

impl SftpSession {
    pub fn new(account: Account, settings: Settings, secret: Secret, paths: SshPaths) -> Self {
        Self {
            account,
            settings,
            secret,
            paths,
            shared: Arc::new(Shared {
                connection: tokio::sync::Mutex::new(State::Closed),
                transfers: Arc::new(Semaphore::new(TRANSFER_CHANNELS)),
                browsing: Arc::new(Semaphore::new(BROWSE_CHANNELS)),
                listing: Mutex::default(),
            }),
        }
    }

    pub(super) fn config(&self) -> Result<&SftpConfig> {
        self.account
            .sftp
            .as_ref()
            .ok_or_else(|| CoreError::ssh("the account has no SFTP settings"))
    }

    /// Lets a refused login be tried again.
    pub(super) async fn reset_refusal(&self) {
        let mut state = self.shared.connection.lock().await;
        if matches!(*state, State::Refused(_)) {
            *state = State::Closed;
        }
    }

    pub(super) async fn lease(&self, purpose: Use) -> Result<Lease> {
        let slots = match purpose {
            Use::Browse => &self.shared.browsing,
            Use::Transfer => &self.shared.transfers,
        };
        let permit = slots.clone().acquire_owned().await.expect("semaphore is never closed");
        let (mut connection, fresh) = self.connection().await?;
        let idle = connection.idle.lock().expect("channel pool poisoned").pop();
        let channel = match idle {
            Some(channel) => channel,
            None => match self.open_channel(&connection).await {
                // The old connection may have died unnoticed.
                Err(e) if e.is_transient() && !fresh => {
                    self.forget(&connection).await;
                    connection = self.connection().await?.0;
                    self.open_channel(&connection).await?
                }
                opened => opened?,
            },
        };
        Ok(Lease {
            channel: Some(channel),
            connection,
            clean: AtomicBool::new(false),
            _permit: permit,
        })
    }

    /// Runs a browsing request, once more on a fresh channel if the old one turned out dead
    /// (e.g. after the computer slept).
    pub(super) async fn run<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(Arc<Lease>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut again = true;
        loop {
            let lease = Arc::new(self.lease(Use::Browse).await?);
            match op(lease.clone()).await {
                Ok(value) => {
                    lease.keep();
                    return Ok(value);
                }
                Err(e) if e.is_transient() && again => {
                    again = false;
                    self.discard(&lease).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Forgets the connection behind `lease` after it failed; other users of it keep theirs
    /// until they fail too.
    pub(super) async fn discard(&self, lease: &Lease) {
        self.forget(&lease.connection).await;
    }

    async fn forget(&self, connection: &Arc<Connection>) {
        let mut state = self.shared.connection.lock().await;
        if matches!(&*state, State::Open(c) if Arc::ptr_eq(c, connection)) {
            *state = State::Closed;
        }
    }

    /// The connection and whether it was just made.
    async fn connection(&self) -> Result<(Arc<Connection>, bool)> {
        // Held while connecting, so parallel requests share one login.
        let mut state = self.shared.connection.lock().await;
        match &*state {
            State::Open(c) if !c.handle.is_closed() => return Ok((c.clone(), false)),
            State::Refused(why) => return Err(CoreError::ssh(why.clone())),
            _ => {}
        }
        *state = State::Closed;
        match self.connect().await {
            Ok(c) => {
                let c = Arc::new(c);
                *state = State::Open(c.clone());
                Ok((c, true))
            }
            Err(e) => {
                if let CoreError::Ssh {
                    message,
                    transient: false,
                } = &e
                {
                    *state = State::Refused(message.clone());
                }
                Err(e)
            }
        }
    }

    async fn connect(&self) -> Result<Connection> {
        let target = Target::resolve(self.config()?, &self.secret, &self.paths)?;
        let (name, port) = &target.known_as;
        let known = host_keys::known_algorithms(&self.paths, name, *port)?;
        let mut config = client::Config::default();
        config.keepalive_interval = Some(KEEPALIVE);
        // Ask for a key of a type we can verify.
        let mut algorithms = config.preferred.key.to_vec();
        algorithms.sort_by_key(|a| !known.iter().any(|k| same_type(k, a)));
        config.preferred.key = algorithms.into();

        let refused = Arc::new(Mutex::new(None));
        let handler = Client {
            paths: self.paths.clone(),
            known_as: target.known_as.clone(),
            refused: refused.clone(),
        };
        let place = format!("{}:{}", target.host, target.port);
        let limit = Duration::from_secs(self.settings.network.connect_timeout_s.into());
        let opened = timeout(limit, async {
            let stream = TcpStream::connect((target.host.as_str(), target.port))
                .await
                .map_err(|e| CoreError::ssh_transient(format!("cannot connect to {place}: {e}")))?;
            let _ = stream.set_nodelay(true);
            client::connect_stream(Arc::new(config), stream, handler)
                .await
                .map_err(|e| CoreError::ssh_transient(format!("no SSH connection to {place}: {e}")))
        })
        .await
        .map_err(|_| CoreError::ssh_transient(format!("{place} did not answer in time")))
        .flatten();
        if let Some(e) = refused.lock().expect("host key slot poisoned").take() {
            return Err(e);
        }
        let mut handle = opened?;
        timeout(LOGIN_TIMEOUT, target.log_in(&mut handle))
            .await
            .map_err(|_| CoreError::ssh("the login took too long"))??;
        Ok(Connection {
            handle,
            idle: Mutex::default(),
        })
    }

    async fn open_channel(&self, connection: &Connection) -> Result<Channel> {
        let read_timeout = self.settings.network.read_timeout_s;
        let open = async {
            let refused = |e: russh::Error| CoreError::ssh_transient(format!("the server opened no SFTP channel: {e}"));
            let channel = connection.handle.channel_open_session().await.map_err(refused)?;
            channel.request_subsystem(true, "sftp").await.map_err(refused)?;
            let config = russh_sftp::client::Config {
                request_timeout_secs: read_timeout.into(),
                ..Default::default()
            };
            let mut raw = RawSftpSession::new_with_config(channel.into_stream(), config);
            let version = raw
                .init()
                .await
                .map_err(|_| CoreError::ssh_transient("the server does not offer SFTP"))?;
            let offers = |name: &str| version.extensions.contains_key(name);
            let limits = match offers("limits@openssh.com") {
                true => raw.limits().await.map(Limits::from).unwrap_or_default(),
                false => Limits::default(),
            };
            raw.set_limits(limits);
            let packet = |limit: Option<u64>| limit.map_or(PACKET, |l| l.clamp(1, MAX_PACKET) as u32);
            Ok(Channel {
                posix_rename: offers("posix-rename@openssh.com"),
                read_len: packet(limits.read_len),
                write_len: packet(limits.write_len),
                raw,
            })
        };
        timeout(Duration::from_secs(read_timeout.into()), open)
            .await
            .map_err(|_| CoreError::ssh_transient("the server did not open an SFTP channel in time"))?
    }
}

fn same_type(a: &Algorithm, b: &Algorithm) -> bool {
    a == b || matches!((a, b), (Algorithm::Rsa { .. }, Algorithm::Rsa { .. }))
}

/// Absolute path of `key`; `""` is the root folder.
pub(super) fn path(key: &str) -> String {
    format!("/{}", key.trim_end_matches('/'))
}

/// `what` names the operation and path for the message.
pub(super) fn sftp_error(what: impl std::fmt::Display, e: SftpError) -> CoreError {
    match &e {
        SftpError::Status(s) => match s.status_code {
            StatusCode::NoConnection | StatusCode::ConnectionLost => {
                CoreError::ssh_transient(format!("{what}: connection lost"))
            }
            StatusCode::NoSuchFile => CoreError::ssh(format!("{what}: no such file or folder")),
            StatusCode::PermissionDenied => CoreError::ssh(format!("{what}: permission denied")),
            code if s.error_message.is_empty() => CoreError::ssh(format!("{what}: {code}")),
            _ => CoreError::ssh(format!("{what}: {}", s.error_message)),
        },
        SftpError::IO(_) | SftpError::Timeout | SftpError::UnexpectedBehavior(_) => {
            CoreError::ssh_transient(format!("{what}: connection problem ({e})"))
        }
        SftpError::Limited(_) | SftpError::UnexpectedPacket => CoreError::ssh(format!("{what}: {e}")),
    }
}

/// `None` when nothing is there.
fn found(what: &str, path: &str, r: Result<russh_sftp::protocol::Attrs, SftpError>) -> Result<Option<FileAttributes>> {
    match r {
        Ok(a) => Ok(Some(a.attrs)),
        Err(SftpError::Status(s)) if s.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(e) => Err(sftp_error(format!("{what} {path}"), e)),
    }
}

impl Channel {
    /// Follows symlinks.
    pub async fn stat_opt(&self, path: &str) -> Result<Option<FileAttributes>> {
        found("stat", path, self.raw.stat(path).await)
    }

    pub async fn lstat_opt(&self, path: &str) -> Result<Option<FileAttributes>> {
        found("stat", path, self.raw.lstat(path).await)
    }

    pub async fn realpath_str(&self, path: &str) -> Result<String> {
        let name = self
            .raw
            .realpath(path)
            .await
            .map_err(|e| sftp_error(format!("open {path}"), e))?;
        let first = name.files.into_iter().next();
        first
            .map(|f| f.filename)
            .ok_or_else(|| CoreError::ssh(format!("open {path}: empty answer")))
    }

    /// Entries of a folder without `.`/`..` and names no path can contain.
    pub async fn read_folder(&self, path: &str) -> Result<Vec<(String, FileAttributes)>> {
        let failed = |e| sftp_error(format!("list {path}"), e);
        let handle = self.raw.opendir(path).await.map_err(failed)?.handle;
        let mut entries = Vec::new();
        loop {
            match self.raw.readdir(handle.clone()).await {
                Ok(batch) => entries.extend(
                    batch
                        .files
                        .into_iter()
                        .filter(|f| !matches!(f.filename.as_str(), "" | "." | "..") && !f.filename.contains('/'))
                        .map(|f| (f.filename, f.attrs)),
                ),
                Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => break,
                Err(e) => return Err(failed(e)),
            }
        }
        let _ = self.raw.close(handle).await;
        Ok(entries)
    }

    /// `mkdir -p`; true when `path` itself was created.
    pub async fn make_folders(&self, path: &str) -> Result<bool> {
        let mut missing = Vec::new();
        let mut level = path;
        while !level.is_empty() {
            match self.stat_opt(level).await? {
                Some(a) if a.is_dir() => break,
                Some(_) => return Err(CoreError::Refused(format!("{level} exists and is not a folder."))),
                None => missing.push(level),
            }
            level = &level[..level.rfind('/').unwrap_or(0)];
        }
        let created = !missing.is_empty();
        for level in missing.into_iter().rev() {
            if let Err(e) = self.raw.mkdir(level, FileAttributes::empty()).await
                // Another upload may have been faster.
                && !self.stat_opt(level).await?.is_some_and(|a| a.is_dir())
            {
                return Err(sftp_error(format!("create folder {level}"), e));
            }
        }
        Ok(created)
    }
}
