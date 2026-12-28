//! SFTP accounts: SSH connection and login, browsing and transfers.
//!
//! The file system is one container named `""`, so `bucket/key` reads as an absolute path and
//! folder keys end in `/` as everywhere else.

mod auth;
mod download;
mod host_keys;
mod session;
mod ssh_config;
mod storage;
mod upload;

use std::path::PathBuf;

pub use host_keys::HostKey;
pub(crate) use host_keys::trust;
pub(crate) use session::SftpSession;
pub use ssh_config::{Host, hosts};

/// Files consulted for SSH connections.
#[derive(Clone, Debug, Default)]
pub struct SshPaths {
    /// The user's `~/.ssh`: `config`, `known_hosts` and keys. Never written.
    pub ssh_dir: PathBuf,
    /// Host keys accepted in s3ops.
    pub known_hosts: PathBuf,
}

impl SshPaths {
    /// Everything below `home` (tests).
    pub fn in_dir(home: &std::path::Path) -> Self {
        Self {
            ssh_dir: home.join(".ssh"),
            known_hosts: home.join("known_hosts"),
        }
    }
}
