//! OS-specific glue (docs/design.md §10a, NFR-7). Everything platform-dependent lives here.

use std::fs::File;
use std::io;
use std::path::PathBuf;

use directories::ProjectDirs;
use russh::keys::agent::client::{AgentClient, AgentStream};

use crate::sftp::SshPaths;
use crate::{CoreError, Result};

/// Writes all of `buf` at `offset` without relying on a shared file cursor, so concurrent
/// range downloads can write into one pre-allocated file.
pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let (mut buf, mut offset) = (buf, offset);
        while !buf.is_empty() {
            match file.seek_write(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Whether the OS credential store can be used. On Linux this is false when no Secret
/// Service is reachable over D-Bus; the UI then forces master-password mode (ACC-6).
pub fn secret_backend_available() -> bool {
    keyring::v1::Entry::store_status().is_ok()
}

/// Per-user locations of s3ops files.
#[derive(Clone, Debug)]
pub struct AppPaths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
}

/// Environment variable that relocates all s3ops files (portable use, tests).
pub const HOME_ENV: &str = "S3OPS_HOME";

impl AppPaths {
    /// `$S3OPS_HOME/config/config.toml` and `$S3OPS_HOME/data` when set, else the OS locations.
    pub fn resolve() -> Result<Self> {
        match std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            Some(home) => Ok(Self::in_dir(PathBuf::from(home))),
            None => Self::from_os(),
        }
    }

    pub fn in_dir(home: PathBuf) -> Self {
        Self {
            config_file: home.join("config").join("config.toml"),
            data_dir: home.join("data"),
        }
    }

    /// Windows `%APPDATA%\s3ops\s3ops\config`, Linux `~/.config/s3ops`,
    /// macOS `~/Library/Application Support/dev.s3ops.s3ops`.
    pub fn from_os() -> Result<Self> {
        let dirs = ProjectDirs::from("dev", "s3ops", "s3ops").ok_or(CoreError::NoHomeDir)?;
        Ok(Self {
            config_file: dirs.config_dir().join("config.toml"),
            data_dir: dirs.data_dir().to_path_buf(),
        })
    }

    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn journal_file(&self) -> PathBuf {
        self.data_dir.join("transfers.db")
    }

    /// The user's `~/.ssh` and the file for host keys accepted in s3ops.
    pub fn ssh(&self) -> Result<SshPaths> {
        let dirs = directories::BaseDirs::new().ok_or(CoreError::NoHomeDir)?;
        Ok(SshPaths {
            ssh_dir: dirs.home_dir().join(".ssh"),
            known_hosts: self.data_dir.join("known_hosts"),
        })
    }
}

/// Connection to an SSH agent of whatever kind the OS offers.
pub(crate) type SshAgent = AgentClient<Box<dyn AgentStream + Send + Unpin>>;

/// The agent at `socket`, or the default one: `SSH_AUTH_SOCK`; on Windows the OpenSSH agent
/// service, then Pageant. `None` when no agent answers.
pub(crate) async fn ssh_agent(socket: Option<&str>) -> Option<SshAgent> {
    let socket = match socket {
        Some("none") => return None,
        Some("SSH_AUTH_SOCK") | None => std::env::var("SSH_AUTH_SOCK").ok().filter(|s| !s.is_empty()),
        Some(path) => Some(path.to_owned()),
    };
    #[cfg(unix)]
    {
        Some(AgentClient::connect_uds(socket?).await.ok()?.dynamic())
    }
    #[cfg(windows)]
    {
        let explicit = socket.is_some();
        let pipe = socket.unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".to_owned());
        match AgentClient::connect_named_pipe(&pipe).await {
            Ok(agent) => Some(agent.dynamic()),
            Err(_) if explicit => None,
            Err(_) => Some(AgentClient::connect_pageant().await.ok()?.dynamic()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    #[test]
    fn write_at_fills_out_of_order_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.set_len(12).unwrap();

        write_at(&file, b"world!", 6).unwrap();
        write_at(&file, b"hello ", 0).unwrap();
        drop(file);

        assert_eq!(std::fs::read(&path).unwrap(), b"hello world!");
    }
}
