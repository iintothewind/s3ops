use crate::config::ConfigIssue;
use crate::sftp::HostKey;

/// Errors surfaced by s3ops-core. Variants for S3 calls are added with the S3 layer.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config file error: {0}")]
    Config(String),
    #[error("invalid configuration: {}", join_issues(.0))]
    InvalidConfig(Vec<ConfigIssue>),
    #[error("no home directory found; cannot locate config and data directories")]
    NoHomeDir,
    #[error("OS credential store error: {0}")]
    Keyring(String),
    #[error("credentials not found in the OS credential store")]
    SecretMissing,
    #[error("master password required")]
    NeedPassword,
    #[error("wrong password")]
    WrongPassword,
    #[error("the stored secret does not fit this account type; enter it again")]
    SecretMismatch,
    #[error("encryption error: {0}")]
    Crypto(String),
    /// The request was not carried out, e.g. because the target name is taken.
    #[error("{0}")]
    Refused(String),
    /// SSH or SFTP failure; `transient` ones (lost connection, timeout) are worth a retry.
    #[error("{message}")]
    Ssh { message: String, transient: bool },
    /// The server's host key needs the user's confirmation before anything is sent.
    #[error("the host key of {} is not trusted yet ({})", .0.host, .0.fingerprint)]
    UnknownHostKey(Box<HostKey>),
    /// S3 failure; `code` is the S3 error code when the service returned one.
    #[error("{}", s3_text(.code.as_deref(), .message))]
    S3 { code: Option<String>, message: String },
}

impl CoreError {
    pub(crate) fn ssh(message: impl Into<String>) -> Self {
        Self::Ssh {
            message: message.into(),
            transient: false,
        }
    }

    pub(crate) fn ssh_transient(message: impl Into<String>) -> Self {
        Self::Ssh {
            message: message.into(),
            transient: true,
        }
    }

    pub(crate) fn is_transient(&self) -> bool {
        matches!(self, Self::Ssh { transient: true, .. })
    }
}

fn s3_text(code: Option<&str>, message: &str) -> String {
    match code {
        Some(code) if code != message => format!("{message} ({code})"),
        _ => message.to_owned(),
    }
}

pub type Result<T, E = CoreError> = std::result::Result<T, E>;

fn join_issues(issues: &[ConfigIssue]) -> String {
    issues.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
}
