//! Accounts and settings persisted in `config.toml` (ACC-1..ACC-4, SET-1).

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::secrets::MasterSealed;
use crate::{CoreError, Result};

pub const DEFAULT_REGION: &str = "us-east-1";
pub const AWS_ENDPOINT: &str = "s3.amazonaws.com";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    AmazonS3,
    S3Compatible,
    /// Files of a server over SSH.
    Sftp,
}

/// What a kind of storage offers beyond browsing, uploads, downloads, moves and deletes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// Copies within the storage (Copy & Paste).
    pub server_copy: bool,
    pub web_urls: bool,
    pub bucket_props: bool,
    /// Folders are renamed and moved as a whole instead of object by object.
    pub native_rename: bool,
    /// Names may hold any character but `/`; otherwise they are kept readable in URLs.
    pub free_names: bool,
}

impl AccountKind {
    pub fn capabilities(self) -> Capabilities {
        let s3 = self != Self::Sftp;
        Capabilities {
            server_copy: s3,
            web_urls: s3,
            bucket_props: s3,
            native_rename: !s3,
            free_names: !s3,
        }
    }
}

/// Where and how to log in to an SFTP server. Passwords and passphrases are in [`SecretRef`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpConfig {
    #[serde(flatten)]
    pub login: SftpLogin,
    /// Folder opened first: absolute or relative to the home folder; empty = home folder.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "auth", rename_all = "snake_case")]
pub enum SftpLogin {
    Password {
        host: String,
        port: u16,
        user: String,
    },
    /// Private key file, `~/` allowed; only its path is stored.
    Key {
        host: String,
        port: u16,
        user: String,
        key_file: String,
    },
    /// Host alias of `~/.ssh/config`, resolved anew for every connection.
    SshConfig { host_alias: String },
}

/// Where an account's keys live (ACC-6). Plaintext keys are never part of the config.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "storage", rename_all = "snake_case")]
pub enum SecretRef {
    /// OS credential store entry: service `s3ops`, user = account id.
    Keyring,
    /// Encrypted with a master password; ciphertext stored in the config.
    Master(MasterSealed),
    /// Nothing to store: the SSH agent or an unencrypted key file logs in.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: Uuid,
    pub name: String,
    pub kind: AccountKind,
    /// S3 only, like `region`, `use_tls`, `path_style` and `accelerate`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub region: String,
    #[serde(default)]
    pub use_tls: bool,
    #[serde(default)]
    pub path_style: bool,
    /// Transfer Acceleration; `None` follows `upload.use_acceleration`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accelerate: Option<bool>,
    pub secret: SecretRef,
    /// Set exactly for [`AccountKind::Sftp`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sftp: Option<SftpConfig>,
    /// Saved folders of this account, in menu order (FIL-8).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bookmarks: Vec<Bookmark>,
}

/// A saved `bucket/prefix` location (FIL-8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub name: String,
    pub bucket: String,
    /// `""` for the bucket root, otherwise ends with `/`.
    pub prefix: String,
}

impl Bookmark {
    /// Named after the folder: the last prefix segment, or the bucket for its root.
    pub fn new(bucket: &str, prefix: &str) -> Self {
        Self {
            name: default_bookmark_name(bucket, prefix),
            bucket: bucket.to_owned(),
            prefix: prefix.to_owned(),
        }
    }

    /// `bucket/prefix`, as typed into the path bar.
    pub fn location(&self) -> String {
        format!("{}/{}", self.bucket, self.prefix)
    }
}

pub fn default_bookmark_name(bucket: &str, prefix: &str) -> String {
    prefix
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(if bucket.is_empty() { "/" } else { bucket })
        .to_owned()
}

impl Account {
    /// A new account with ACC-1 defaults.
    pub fn new(name: impl Into<String>, kind: AccountKind) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            kind,
            endpoint: AWS_ENDPOINT.to_owned(),
            region: DEFAULT_REGION.to_owned(),
            use_tls: true,
            path_style: kind == AccountKind::S3Compatible,
            accelerate: None,
            secret: SecretRef::Keyring,
            sftp: None,
            bookmarks: Vec::new(),
        }
    }

    pub fn new_sftp(name: impl Into<String>, sftp: SftpConfig) -> Self {
        Self {
            endpoint: String::new(),
            region: String::new(),
            use_tls: false,
            secret: SecretRef::None,
            sftp: Some(sftp),
            ..Self::new(name, AccountKind::Sftp)
        }
    }

    pub fn is_bookmarked(&self, bucket: &str, prefix: &str) -> bool {
        self.bookmarks.iter().any(|b| b.bucket == bucket && b.prefix == prefix)
    }

    /// Adds a bookmark for the location, or removes it when one exists. Returns whether the
    /// location is bookmarked afterwards.
    pub fn toggle_bookmark(&mut self, bucket: &str, prefix: &str) -> bool {
        let before = self.bookmarks.len();
        self.bookmarks.retain(|b| !(b.bucket == bucket && b.prefix == prefix));
        if self.bookmarks.len() < before {
            return false;
        }
        self.bookmarks.push(Bookmark::new(bucket, prefix));
        true
    }

    pub fn uses_acceleration(&self, settings: &Settings) -> bool {
        self.accelerate.unwrap_or(settings.upload.use_acceleration)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UploadSettings {
    pub concurrent_files: u32,
    pub parts_per_file: u32,
    pub multipart_threshold_mib: u32,
    pub part_size_mib: u32,
    pub use_acceleration: bool,
}

impl Default for UploadSettings {
    fn default() -> Self {
        Self {
            concurrent_files: 4,
            parts_per_file: 4,
            multipart_threshold_mib: 16,
            part_size_mib: 5,
            use_acceleration: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadSettings {
    pub concurrent_files: u32,
    pub ranges_per_file: u32,
    pub multithread_threshold_mib: u32,
    pub chunk_size_mib: u32,
    /// `None` = the home directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_dir: Option<PathBuf>,
}

impl Default for DownloadSettings {
    fn default() -> Self {
        Self {
            concurrent_files: 3,
            ranges_per_file: 4,
            multithread_threshold_mib: 16,
            chunk_size_mib: 8,
            default_dir: None,
        }
    }
}

impl DownloadSettings {
    /// Folder the download dialog opens in: the configured one, else the home directory.
    pub fn effective_dir(&self) -> Option<PathBuf> {
        self.default_dir
            .clone()
            .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkSettings {
    pub max_retries: u32,
    pub retry_base_ms: u32,
    pub retry_max_ms: u32,
    pub connect_timeout_s: u32,
    pub read_timeout_s: u32,
    /// 0 = unlimited.
    pub upload_limit_kibps: u32,
    /// 0 = unlimited.
    pub download_limit_kibps: u32,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            max_retries: 5,
            retry_base_ms: 1000,
            retry_max_ms: 30_000,
            connect_timeout_s: 10,
            read_timeout_s: 60,
            upload_limit_kibps: 0,
            download_limit_kibps: 0,
        }
    }
}

/// UI colour scheme (`general.theme`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralSettings {
    pub list_page_size: u32,
    pub search_max_results: u32,
    pub presign_expiry_s: u32,
    pub theme: ThemeChoice,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        Self {
            list_page_size: 1000,
            search_max_results: 10_000,
            presign_expiry_s: 3600,
            theme: ThemeChoice::System,
        }
    }
}

/// All SET-1 settings; serialized as the `[upload]`, `[download]`, `[network]` and `[general]`
/// sections of `config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub upload: UploadSettings,
    pub download: DownloadSettings,
    pub network: NetworkSettings,
    pub general: GeneralSettings,
}

/// One invalid field: `field` is the SET-1 key (e.g. `upload.concurrent_files`) or
/// `accounts[i].<field>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigIssue {
    pub field: String,
    pub message: String,
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

fn check_range(issues: &mut Vec<ConfigIssue>, field: &str, value: u32, min: u32, max: u32) {
    if !(min..=max).contains(&value) {
        issues.push(ConfigIssue {
            field: field.to_owned(),
            message: format!("must be between {min} and {max}, got {value}"),
        });
    }
}

impl Settings {
    /// SET-1 range checks; an empty result means the settings may be saved.
    pub fn validate(&self) -> Vec<ConfigIssue> {
        let mut v = Vec::new();
        let (u, d, n, g) = (&self.upload, &self.download, &self.network, &self.general);
        check_range(&mut v, "upload.concurrent_files", u.concurrent_files, 1, 32);
        check_range(&mut v, "upload.parts_per_file", u.parts_per_file, 1, 32);
        check_range(
            &mut v,
            "upload.multipart_threshold_mib",
            u.multipart_threshold_mib,
            5,
            5120,
        );
        check_range(&mut v, "upload.part_size_mib", u.part_size_mib, 5, 5120);
        check_range(&mut v, "download.concurrent_files", d.concurrent_files, 1, 32);
        check_range(&mut v, "download.ranges_per_file", d.ranges_per_file, 1, 32);
        check_range(
            &mut v,
            "download.multithread_threshold_mib",
            d.multithread_threshold_mib,
            1,
            5120,
        );
        check_range(&mut v, "download.chunk_size_mib", d.chunk_size_mib, 1, 1024);
        if let Some(dir) = &d.default_dir
            && !dir.is_absolute()
        {
            v.push(ConfigIssue {
                field: "download.default_dir".to_owned(),
                message: "must be an absolute path".to_owned(),
            });
        }
        check_range(&mut v, "network.max_retries", n.max_retries, 0, 20);
        check_range(&mut v, "network.retry_base_ms", n.retry_base_ms, 100, 60_000);
        check_range(&mut v, "network.retry_max_ms", n.retry_max_ms, 1000, 300_000);
        check_range(&mut v, "network.connect_timeout_s", n.connect_timeout_s, 1, 120);
        check_range(&mut v, "network.read_timeout_s", n.read_timeout_s, 5, 600);
        check_range(
            &mut v,
            "network.upload_limit_kibps",
            n.upload_limit_kibps,
            0,
            10_000_000,
        );
        check_range(
            &mut v,
            "network.download_limit_kibps",
            n.download_limit_kibps,
            0,
            10_000_000,
        );
        check_range(&mut v, "general.list_page_size", g.list_page_size, 100, 10_000);
        check_range(
            &mut v,
            "general.search_max_results",
            g.search_max_results,
            100,
            1_000_000,
        );
        check_range(&mut v, "general.presign_expiry_s", g.presign_expiry_s, 1, 604_800);
        v
    }
}

/// Contents of `config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Last active account, restored at startup (ACC-4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_account: Option<Uuid>,
    #[serde(flatten)]
    pub settings: Settings,
    pub accounts: Vec<Account>,
}

impl Config {
    pub fn account(&self, id: Uuid) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn last_account(&self) -> Option<&Account> {
        self.last_account.and_then(|id| self.account(id))
    }

    /// SET-1 ranges plus ACC-1 account rules (unique non-empty names, endpoint and region set).
    pub fn validate(&self) -> Vec<ConfigIssue> {
        let mut issues = self.settings.validate();
        let mut seen: Vec<String> = Vec::with_capacity(self.accounts.len());
        for (i, a) in self.accounts.iter().enumerate() {
            let mut issue = |field: &str, message: &str| {
                issues.push(ConfigIssue {
                    field: format!("accounts[{i}].{field}"),
                    message: message.to_owned(),
                })
            };
            let name = a.name.trim().to_lowercase();
            if name.is_empty() {
                issue("name", "must not be empty");
            } else if seen.contains(&name) {
                issue("name", "must be unique");
            }
            let mut required = |field: &str, value: &str| {
                if value.trim().is_empty() {
                    issue(field, "must not be empty");
                }
            };
            match (a.kind, &a.sftp) {
                (AccountKind::AmazonS3 | AccountKind::S3Compatible, _) => {
                    required("endpoint", &a.endpoint);
                    required("region", &a.region);
                }
                (AccountKind::Sftp, None) => issue("sftp", "is missing"),
                (AccountKind::Sftp, Some(sftp)) => match &sftp.login {
                    SftpLogin::Password { host, port, user } => {
                        required("host", host);
                        required("user", user);
                        if *port == 0 {
                            issue("port", "must be 1–65535");
                        }
                    }
                    SftpLogin::Key {
                        host,
                        port,
                        user,
                        key_file,
                    } => {
                        required("host", host);
                        required("user", user);
                        required("key_file", key_file);
                        if *port == 0 {
                            issue("port", "must be 1–65535");
                        }
                    }
                    SftpLogin::SshConfig { host_alias } => required("host_alias", host_alias),
                },
            }
            seen.push(name);
        }
        issues
    }
}

/// Loads and atomically saves `config.toml`.
#[derive(Clone, Debug)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A missing file yields the default config.
    pub fn load(&self) -> Result<Config> {
        match fs::read_to_string(&self.path) {
            Ok(text) => toml::from_str(&text).map_err(|e| CoreError::Config(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Rejects invalid configs; writes `config.toml.tmp`, syncs, then renames over the target.
    pub fn save(&self, config: &Config) -> Result<()> {
        let issues = config.validate();
        if !issues.is_empty() {
            return Err(CoreError::InvalidConfig(issues));
        }
        let text = toml::to_string_pretty(config).map_err(|e| CoreError::Config(e.to_string()))?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("toml.tmp");
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Setter = fn(&mut Settings, u32);

    /// (key, min, max, setter) for every numeric SET-1 key.
    const RANGES: &[(&str, u32, u32, Setter)] = &[
        ("upload.concurrent_files", 1, 32, |s, v| s.upload.concurrent_files = v),
        ("upload.parts_per_file", 1, 32, |s, v| s.upload.parts_per_file = v),
        ("upload.multipart_threshold_mib", 5, 5120, |s, v| {
            s.upload.multipart_threshold_mib = v
        }),
        ("upload.part_size_mib", 5, 5120, |s, v| s.upload.part_size_mib = v),
        ("download.concurrent_files", 1, 32, |s, v| {
            s.download.concurrent_files = v
        }),
        ("download.ranges_per_file", 1, 32, |s, v| s.download.ranges_per_file = v),
        ("download.multithread_threshold_mib", 1, 5120, |s, v| {
            s.download.multithread_threshold_mib = v
        }),
        ("download.chunk_size_mib", 1, 1024, |s, v| s.download.chunk_size_mib = v),
        ("network.max_retries", 0, 20, |s, v| s.network.max_retries = v),
        ("network.retry_base_ms", 100, 60_000, |s, v| s.network.retry_base_ms = v),
        ("network.retry_max_ms", 1000, 300_000, |s, v| s.network.retry_max_ms = v),
        ("network.connect_timeout_s", 1, 120, |s, v| {
            s.network.connect_timeout_s = v
        }),
        ("network.read_timeout_s", 5, 600, |s, v| s.network.read_timeout_s = v),
        ("network.upload_limit_kibps", 0, 10_000_000, |s, v| {
            s.network.upload_limit_kibps = v
        }),
        ("network.download_limit_kibps", 0, 10_000_000, |s, v| {
            s.network.download_limit_kibps = v
        }),
        ("general.list_page_size", 100, 10_000, |s, v| {
            s.general.list_page_size = v
        }),
        ("general.search_max_results", 100, 1_000_000, |s, v| {
            s.general.search_max_results = v
        }),
        ("general.presign_expiry_s", 1, 604_800, |s, v| {
            s.general.presign_expiry_s = v
        }),
    ];

    fn issue_fields(s: &Settings) -> Vec<String> {
        s.validate().into_iter().map(|i| i.field).collect()
    }

    #[test]
    fn defaults_are_valid() {
        assert!(Settings::default().validate().is_empty());
    }

    #[test]
    fn every_key_accepts_bounds_and_rejects_outside() {
        for &(key, min, max, set) in RANGES {
            for ok in [min, max] {
                let mut s = Settings::default();
                set(&mut s, ok);
                assert!(issue_fields(&s).is_empty(), "{key}={ok} should be valid");
            }
            let mut outside = vec![max + 1];
            if min > 0 {
                outside.push(min - 1);
            }
            for bad in outside {
                let mut s = Settings::default();
                set(&mut s, bad);
                assert_eq!(issue_fields(&s), vec![key.to_owned()], "{key}={bad} should be rejected");
            }
        }
    }

    #[test]
    fn downloads_go_to_the_home_directory_by_default() {
        let mut d = DownloadSettings::default();
        let home = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf());
        assert_eq!(d.effective_dir(), home);
        let chosen = std::env::temp_dir();
        d.default_dir = Some(chosen.clone());
        assert_eq!(d.effective_dir(), Some(chosen));
    }

    #[test]
    fn relative_download_dir_is_rejected() {
        let mut s = Settings::default();
        s.download.default_dir = Some(PathBuf::from("relative/dir"));
        assert_eq!(issue_fields(&s), vec!["download.default_dir".to_owned()]);
    }

    fn sample_config() -> Config {
        let mut settings = Settings::default();
        for (i, &(_, min, max, set)) in RANGES.iter().enumerate() {
            // A distinct non-default in-range value per key.
            set(&mut settings, min + (max - min) / (i as u32 + 3));
        }
        settings.upload.use_acceleration = true;
        settings.download.default_dir = Some(std::env::temp_dir().join("s3ops downloads 下载"));
        settings.general.theme = ThemeChoice::Dark;

        let mut aws = Account::new("AWS prod", AccountKind::AmazonS3);
        aws.bookmarks = vec![
            Bookmark::new("acrotech-images", ""),
            Bookmark {
                name: "视频 2026".into(),
                bucket: "acrotech-images".into(),
                prefix: "a/content/video/".into(),
            },
        ];
        let mut minio = Account::new("MinIO 本地", AccountKind::S3Compatible);
        minio.endpoint = "127.0.0.1:9000".into();
        minio.region = "local".into();
        minio.use_tls = false;
        minio.accelerate = Some(false);
        minio.secret = SecretRef::Master(MasterSealed {
            salt: "c2FsdA==".into(),
            nonce: "bm9uY2U=".into(),
            ciphertext: "Y2lwaGVy".into(),
        });
        Config {
            last_account: Some(minio.id),
            settings,
            accounts: vec![aws, minio],
        }
    }

    #[test]
    fn save_then_load_keeps_every_field() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("nested").join("config.toml"));
        let config = sample_config();
        assert!(config.validate().is_empty());

        store.save(&config).unwrap();

        assert_eq!(store.load().unwrap(), config);
        assert!(!store.path().with_extension("toml.tmp").exists());
    }

    #[test]
    fn missing_file_and_missing_sections_use_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.toml"));
        assert_eq!(store.load().unwrap(), Config::default());

        fs::write(store.path(), "[upload]\nconcurrent_files = 7\n").unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.settings.upload.concurrent_files, 7);
        assert_eq!(
            loaded.settings.upload.parts_per_file,
            UploadSettings::default().parts_per_file
        );
        assert_eq!(loaded.settings.network, NetworkSettings::default());
        assert!(loaded.accounts.is_empty());
    }

    #[test]
    fn malformed_file_is_a_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.toml"));
        fs::write(store.path(), "[upload\n").unwrap();
        assert!(matches!(store.load(), Err(CoreError::Config(_))));
    }

    #[test]
    fn account_rules() {
        let mut config = Config::default();
        config.accounts.push(Account::new("Prod", AccountKind::AmazonS3));
        config.accounts.push(Account::new(" prod ", AccountKind::AmazonS3));
        let mut blank = Account::new("  ", AccountKind::S3Compatible);
        blank.endpoint = String::new();
        config.accounts.push(blank);

        let fields: Vec<String> = config.validate().into_iter().map(|i| i.field).collect();
        assert_eq!(fields, ["accounts[1].name", "accounts[2].name", "accounts[2].endpoint"]);
    }

    #[test]
    fn invalid_config_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.toml"));
        let good = sample_config();
        store.save(&good).unwrap();

        let mut bad = good.clone();
        bad.settings.upload.concurrent_files = 0;
        assert!(matches!(store.save(&bad), Err(CoreError::InvalidConfig(_))));
        assert_eq!(store.load().unwrap(), good);
    }

    #[test]
    fn account_acceleration_overrides_global_setting() {
        let mut settings = Settings::default();
        let mut account = Account::new("a", AccountKind::AmazonS3);
        settings.upload.use_acceleration = true;
        assert!(account.uses_acceleration(&settings));
        account.accelerate = Some(false);
        assert!(!account.uses_acceleration(&settings));
    }

    #[test]
    fn bookmarks_toggle_and_are_named_after_the_folder() {
        let mut a = Account::new("a", AccountKind::AmazonS3);
        assert!(a.toggle_bookmark("b", "x/video/"));
        assert!(a.toggle_bookmark("b", ""));
        assert!(a.is_bookmarked("b", "x/video/"));
        assert!(!a.is_bookmarked("b", "x/"));
        let names: Vec<&str> = a.bookmarks.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["video", "b"]);
        assert_eq!(a.bookmarks[0].location(), "b/x/video/");
        // Toggling again removes it and keeps the others in order.
        assert!(!a.toggle_bookmark("b", "x/video/"));
        assert_eq!(a.bookmarks, [Bookmark::new("b", "")]);
    }

    #[test]
    fn configs_without_bookmarks_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path().join("config.toml"));
        let mut config = sample_config();
        for a in &mut config.accounts {
            a.bookmarks.clear();
        }
        store.save(&config).unwrap();
        assert!(!fs::read_to_string(store.path()).unwrap().contains("bookmarks"));
        assert_eq!(store.load().unwrap(), config);
    }
}
