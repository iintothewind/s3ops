//! Where to connect and how to log in: password, private key file, or whatever `~/.ssh/config`
//! says (key files and the SSH agent).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use russh::MethodKind;
use russh::client::{AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::agent::AgentIdentity;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, load_public_key, load_secret_key};

use super::session::Client;
use super::{SshPaths, ssh_config};
use crate::config::{SftpConfig, SftpLogin};
use crate::redact::SecretString;
use crate::secrets::Secret;
use crate::{CoreError, Result, platform};

/// Keys of the agent offered besides the configured ones; servers disconnect after a few
/// (OpenSSH: 6) failed attempts.
const MAX_OTHER_AGENT_KEYS: usize = 5;

pub(super) struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Name and port under which known_hosts files list the server.
    pub known_as: (String, u16),
    login: Login,
}

enum Login {
    Password(SecretString),
    Keys {
        files: Vec<PathBuf>,
        passphrase: Option<SecretString>,
        /// `IdentityAgent` of the ssh config.
        agent: Option<String>,
        /// Do not offer agent keys that belong to none of `files`.
        files_only: bool,
        /// A missing file is an error, not something to skip.
        required: bool,
    },
}

impl Target {
    /// Reads `~/.ssh/config` for accounts based on it, so edits there apply to the next
    /// connection.
    pub fn resolve(config: &SftpConfig, secret: &Secret, paths: &SshPaths) -> Result<Self> {
        let passphrase = match secret {
            Secret::Passphrase(p) => Some(p.clone()),
            _ => None,
        };
        let plain = |host: &str, port: u16, user: &str, login| Self {
            host: host.to_owned(),
            port,
            user: user.to_owned(),
            known_as: (host.to_lowercase(), port),
            login,
        };
        match (&config.login, secret) {
            (SftpLogin::Password { host, port, user }, Secret::Password(password)) => {
                Ok(plain(host, *port, user, Login::Password(password.clone())))
            }
            (
                SftpLogin::Key {
                    host,
                    port,
                    user,
                    key_file,
                },
                Secret::None | Secret::Passphrase(_),
            ) => {
                let home = paths.ssh_dir.parent().unwrap_or(&paths.ssh_dir);
                let login = Login::Keys {
                    files: vec![ssh_config::expand_home(key_file, home)],
                    passphrase,
                    agent: None,
                    files_only: true,
                    required: true,
                };
                Ok(plain(host, *port, user, login))
            }
            (SftpLogin::SshConfig { host_alias }, Secret::None | Secret::Passphrase(_)) => {
                let h = ssh_config::resolve(&paths.ssh_dir, host_alias);
                if let Some(proxy) = h.proxy {
                    return Err(CoreError::ssh(format!(
                        "{host_alias} is reached through a proxy ({proxy}), which is not supported"
                    )));
                }
                let known_as = match h.host_key_alias {
                    Some(alias) => (alias.to_lowercase(), 22),
                    None => (h.hostname.to_lowercase(), h.port),
                };
                Ok(Self {
                    known_as,
                    login: Login::Keys {
                        files: h.identity_files,
                        passphrase,
                        agent: h.identity_agent,
                        files_only: h.identities_only,
                        required: false,
                    },
                    host: h.hostname,
                    port: h.port,
                    user: h.user,
                })
            }
            _ => Err(CoreError::SecretMismatch),
        }
    }

    pub async fn log_in(&self, handle: &mut Handle<Client>) -> Result<()> {
        match &self.login {
            Login::Password(password) => self.password(handle, password).await,
            Login::Keys { .. } => self.keys(handle).await,
        }
    }

    fn denied(&self, detail: &str) -> CoreError {
        CoreError::ssh(format!("{} refused the login of {}{detail}", self.host, self.user))
    }

    async fn password(&self, handle: &mut Handle<Client>, password: &SecretString) -> Result<()> {
        let methods = match handle
            .authenticate_password(&self.user, password.expose())
            .await
            .map_err(lost)?
        {
            AuthResult::Success => return Ok(()),
            AuthResult::Failure {
                partial_success: true, ..
            } => return Err(self.second_factor()),
            AuthResult::Failure { remaining_methods, .. } => remaining_methods,
        };
        if !methods.contains(&MethodKind::KeyboardInteractive) || methods.contains(&MethodKind::Password) {
            return Err(self.denied(": wrong user name or password"));
        }
        // Many servers only take passwords through a keyboard-interactive prompt.
        let mut step = handle
            .authenticate_keyboard_interactive_start(&self.user, None)
            .await
            .map_err(lost)?;
        let mut answered = false;
        loop {
            let answers = match step {
                KeyboardInteractiveAuthResponse::Success => return Ok(()),
                KeyboardInteractiveAuthResponse::Failure { partial_success, .. } => {
                    return Err(if partial_success {
                        self.second_factor()
                    } else {
                        self.denied(": wrong user name or password")
                    });
                }
                KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => match prompts.as_slice() {
                    [] => Vec::new(),
                    [p] if !p.echo && !answered => {
                        answered = true;
                        vec![password.expose().to_owned()]
                    }
                    _ => return Err(self.second_factor()),
                },
            };
            step = handle
                .authenticate_keyboard_interactive_respond(answers)
                .await
                .map_err(lost)?;
        }
    }

    fn second_factor(&self) -> CoreError {
        CoreError::ssh(format!(
            "{} asks for more than one login step (e.g. a one-time code), which is not supported",
            self.host
        ))
    }

    /// Like ssh: agent keys that belong to a configured file, the agent's other keys, then the
    /// files themselves.
    async fn keys(&self, handle: &mut Handle<Client>) -> Result<()> {
        let Login::Keys {
            files,
            passphrase,
            agent,
            files_only,
            required,
        } = &self.login
        else {
            return Err(CoreError::SecretMismatch);
        };
        // Without the server's list, modern signatures are the better guess.
        let rsa = handle
            .best_supported_rsa_hash()
            .await
            .map_err(lost)?
            .unwrap_or(Some(HashAlg::Sha256));
        let mut notes: Vec<String> = Vec::new();
        let mut offered = 0usize;

        let mut keys = Vec::new();
        for file in files {
            let file = file.clone();
            keys.push(blocking(move || KeyFile::read(file)).await?);
        }
        if *required && let Some(e) = keys.iter().find_map(|k| k.missing.as_deref()) {
            return Err(CoreError::ssh(e.to_owned()));
        }

        let mut tried: Vec<PublicKey> = Vec::new();
        if let Some(mut agent) = platform::ssh_agent(agent.as_deref()).await {
            let held: Vec<PublicKey> = agent
                .request_identities()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|i| match i {
                    AgentIdentity::PublicKey { key, .. } => Some(key),
                    AgentIdentity::Certificate { .. } => None,
                })
                .collect();
            let configured = |k: &PublicKey| {
                keys.iter()
                    .any(|f| f.public.as_ref().is_some_and(|p| p.key_data() == k.key_data()))
            };
            let (first, others): (Vec<_>, Vec<_>) = held.into_iter().partition(|k| configured(k));
            let others = others
                .into_iter()
                .take(if *files_only { 0 } else { MAX_OTHER_AGENT_KEYS });
            for key in first.into_iter().chain(others) {
                let hash = key.algorithm().is_rsa().then_some(rsa).flatten();
                offered += 1;
                match handle
                    .authenticate_publickey_with(&self.user, key.clone(), hash, &mut agent)
                    .await
                {
                    Ok(result) => {
                        if self.accepted(result)? {
                            return Ok(());
                        }
                        tried.push(key);
                    }
                    Err(e) if handle.is_closed() => {
                        return Err(CoreError::ssh(format!("{} closed the connection: {e}", self.host)));
                    }
                    Err(e) => notes.push(format!("the SSH agent could not sign: {e}")),
                }
            }
        }

        for file in keys {
            if file
                .public
                .as_ref()
                .is_some_and(|p| tried.iter().any(|t| t.key_data() == p.key_data()))
            {
                continue;
            }
            if file.missing.is_some() {
                continue;
            }
            let (path, secret) = (file.path.clone(), passphrase.clone());
            let key = match blocking(move || load_private(&path, secret.as_ref())).await? {
                Ok(key) => key,
                Err(why) => {
                    notes.push(why);
                    continue;
                }
            };
            offered += 1;
            let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa);
            let result = handle.authenticate_publickey(&self.user, key).await.map_err(lost)?;
            if self.accepted(result)? {
                return Ok(());
            }
        }
        if offered == 0 && notes.is_empty() {
            notes.push("no usable key file and no key in the SSH agent".to_owned());
        }
        let detail = match notes.is_empty() {
            true => ": the key was not accepted".to_owned(),
            false => format!(": {}", notes.join("; ")),
        };
        Err(if offered == 0 {
            CoreError::ssh(format!("cannot log in to {} as {}{detail}", self.host, self.user))
        } else {
            self.denied(&detail)
        })
    }

    fn accepted(&self, result: AuthResult) -> Result<bool> {
        match result {
            AuthResult::Success => Ok(true),
            AuthResult::Failure {
                partial_success: true, ..
            } => Err(self.second_factor()),
            AuthResult::Failure { .. } => Ok(false),
        }
    }
}

struct KeyFile {
    path: PathBuf,
    /// Known without the passphrase: from `<file>.pub` or the unencrypted part of the key.
    public: Option<PublicKey>,
    /// Why there is no such file.
    missing: Option<String>,
}

impl KeyFile {
    fn read(path: PathBuf) -> Self {
        let mut pub_path = path.clone().into_os_string();
        pub_path.push(".pub");
        let text = std::fs::read_to_string(&path);
        // `IdentityFile` may also name a public key whose private half is in the agent.
        let public = text
            .as_ref()
            .ok()
            .and_then(|t| {
                PublicKey::from_openssh(t.trim())
                    .ok()
                    .or_else(|| PrivateKey::from_openssh(t).ok().map(|k| k.public_key().clone()))
            })
            .or_else(|| load_public_key(PathBuf::from(pub_path)).ok());
        Self {
            missing: text
                .err()
                .map(|e| format!("cannot read the private key {}: {e}", path.display())),
            public,
            path,
        }
    }
}

/// The inner error is a note for the user; the key is then skipped.
fn load_private(path: &Path, passphrase: Option<&SecretString>) -> Result<PrivateKey, String> {
    let name = path.display();
    match load_secret_key(path, None) {
        Ok(key) => Ok(key),
        Err(russh::keys::Error::KeyIsEncrypted) => match passphrase {
            Some(p) => load_secret_key(path, Some(p.expose())).map_err(|_| format!("wrong passphrase for {name}")),
            None => Err(format!(
                "{name} is encrypted: enter its passphrase in the account, or add the key to the SSH agent (ssh-add)"
            )),
        },
        Err(e) => Err(format!("cannot use the private key {name}: {e}")),
    }
}

fn lost(e: russh::Error) -> CoreError {
    CoreError::ssh_transient(format!("the SSH connection failed during login: {e}"))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| CoreError::Io(std::io::Error::other(e)))
}
