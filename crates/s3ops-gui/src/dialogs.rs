//! Account dialogs: Manage Accounts, Edit Account (ACC-1, ACC-2, ACC-5, ACC-6), Unlock,
//! delete confirmation (ACC-3).

use eframe::egui::{self, ComboBox, Id, Modal, RichText, TextEdit};
use s3ops_core::config::{
    AWS_ENDPOINT, Account, AccountKind, Config, DEFAULT_REGION, SecretRef, SftpConfig, SftpLogin,
};
use s3ops_core::events::ReqId;
use s3ops_core::format::local_time;
use s3ops_core::s3::{MAX_PRESIGN_SECS, PropValue, UrlInfo, UrlStatus};
use s3ops_core::secrets::{Credentials, Secret};
use s3ops_core::sftp::{Host, HostKey};
use s3ops_core::storage::{folder_key, renamed_key};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::theme::{self, icons};

fn kind_label(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::AmazonS3 => "Amazon S3",
        AccountKind::S3Compatible => "S3 Compatible",
        AccountKind::Sftp => "SFTP (SSH)",
    }
}

// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct ManageAccounts {
    selected: Option<Uuid>,
}

pub enum ManageAction {
    Add,
    /// Import hosts of `~/.ssh/config`.
    Import,
    Edit(Uuid),
    Delete(Uuid),
    Close,
}

impl ManageAccounts {
    pub fn ui(&mut self, ctx: &egui::Context, config: &Config) -> Option<ManageAction> {
        let mut action = None;
        Modal::new(Id::unique("manage_accounts")).show(ctx, |ui| {
            ui.heading("Storage Accounts");
            ui.add_space(4.0);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_min_size(egui::vec2(420.0, 200.0));
                egui::Grid::new("accounts_grid")
                    .num_columns(2)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("Account Name");
                        ui.strong("Account Type");
                        ui.end_row();
                        for account in &config.accounts {
                            let selected = self.selected == Some(account.id);
                            let response = ui.selectable_label(selected, &account.name);
                            ui.label(kind_label(account.kind));
                            ui.end_row();
                            if response.clicked() {
                                self.selected = Some(account.id);
                            }
                            if response.double_clicked() {
                                action = Some(ManageAction::Edit(account.id));
                            }
                        }
                    });
            });
            let selected = self.selected.filter(|id| config.account(*id).is_some());
            ui.horizontal(|ui| {
                if ui.button("Add").clicked() {
                    action = Some(ManageAction::Add);
                }
                if ui.button("Import from SSH config…").clicked() {
                    action = Some(ManageAction::Import);
                }
                if ui.add_enabled(selected.is_some(), egui::Button::new("Edit")).clicked() {
                    action = selected.map(ManageAction::Edit);
                }
                if ui
                    .add_enabled(selected.is_some(), egui::Button::new("Delete"))
                    .clicked()
                {
                    action = selected.map(ManageAction::Delete);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        action = Some(ManageAction::Close);
                    }
                });
            });
        });
        action
    }
}

// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoginKind {
    Password,
    Key,
    SshConfig,
}

impl LoginKind {
    const ALL: [Self; 3] = [Self::Password, Self::Key, Self::SshConfig];

    fn label(self) -> &'static str {
        match self {
            Self::Password => "User name and password",
            Self::Key => "Private key file",
            Self::SshConfig => "Host from ~/.ssh/config",
        }
    }
}

/// SFTP part of the account form.
struct SftpForm {
    login: LoginKind,
    host: String,
    port: String,
    user: String,
    key_file: String,
    host_alias: String,
    start_dir: String,
    /// Password or key passphrase.
    secret: Zeroizing<String>,
    /// Hosts of `~/.ssh/config` to choose from.
    hosts: Vec<Host>,
}

impl SftpForm {
    fn new(config: Option<&SftpConfig>, hosts: Vec<Host>) -> Self {
        let mut form = Self {
            login: LoginKind::Password,
            host: String::new(),
            port: "22".to_owned(),
            user: String::new(),
            key_file: String::new(),
            host_alias: String::new(),
            start_dir: config.map(|c| c.start_dir.clone()).unwrap_or_default(),
            secret: Zeroizing::default(),
            hosts,
        };
        match config.map(|c| &c.login) {
            None => {}
            Some(SftpLogin::Password { host, port, user }) => {
                (form.host, form.port, form.user) = (host.clone(), port.to_string(), user.clone());
            }
            Some(SftpLogin::Key {
                host,
                port,
                user,
                key_file,
            }) => {
                form.login = LoginKind::Key;
                (form.host, form.port, form.user) = (host.clone(), port.to_string(), user.clone());
                form.key_file.clone_from(key_file);
            }
            Some(SftpLogin::SshConfig { host_alias }) => {
                form.login = LoginKind::SshConfig;
                form.host_alias.clone_from(host_alias);
            }
        }
        form
    }

    fn config(&self) -> SftpConfig {
        let text = |s: &str| s.trim().to_owned();
        // An invalid port becomes 0, which validation reports.
        let (host, port, user) = (text(&self.host), self.port.trim().parse().unwrap_or(0), text(&self.user));
        SftpConfig {
            login: match self.login {
                LoginKind::Password => SftpLogin::Password { host, port, user },
                LoginKind::Key => SftpLogin::Key {
                    host,
                    port,
                    user,
                    key_file: text(&self.key_file),
                },
                LoginKind::SshConfig => SftpLogin::SshConfig {
                    host_alias: text(&self.host_alias),
                },
            },
            start_dir: text(&self.start_dir),
        }
    }

    fn rows(&mut self, ui: &mut egui::Ui, show_secret: &mut bool, unchanged: &str) {
        ui.label("Log in with:");
        ComboBox::from_id_salt("sftp_login")
            .selected_text(self.login.label())
            .width(320.0)
            .show_ui(ui, |ui| {
                for login in LoginKind::ALL {
                    ui.selectable_value(&mut self.login, login, login.label());
                }
            });
        ui.end_row();
        let line = |ui: &mut egui::Ui, label: &str, text: &mut String, hint: &str| {
            ui.label(label);
            ui.add(TextEdit::singleline(text).hint_text(hint).desired_width(320.0));
            ui.end_row();
        };
        if self.login == LoginKind::SshConfig {
            ui.label("Host:");
            ui.horizontal(|ui| {
                ui.add(
                    TextEdit::singleline(&mut self.host_alias)
                        .hint_text("alias in ~/.ssh/config")
                        .desired_width(240.0),
                );
                ui.menu_button("Choose", |ui| {
                    if self.hosts.is_empty() {
                        ui.weak("~/.ssh/config lists no hosts");
                    }
                    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        for host in &self.hosts {
                            let button = egui::Button::new(&host.alias).shortcut_text(host_address(host));
                            if ui
                                .add_enabled(host.proxy.is_none(), button)
                                .on_disabled_hover_text(PROXY_HINT)
                                .clicked()
                            {
                                self.host_alias.clone_from(&host.alias);
                                ui.close();
                            }
                        }
                    });
                });
            });
            ui.end_row();
        } else {
            line(ui, "Host:", &mut self.host, "server.example.com");
            line(ui, "Port:", &mut self.port, "22");
            line(ui, "User name:", &mut self.user, "");
        }
        if self.login == LoginKind::Key {
            ui.label("Private key:");
            ui.horizontal(|ui| {
                ui.add(
                    TextEdit::singleline(&mut self.key_file)
                        .hint_text("~/.ssh/id_ed25519")
                        .desired_width(240.0),
                );
                if ui.button("Browse…").clicked()
                    && let Some(file) = rfd::FileDialog::new().set_title("Private key").pick_file()
                {
                    self.key_file = file.display().to_string();
                }
            });
            ui.end_row();
        }
        let (label, hint) = match self.login {
            LoginKind::Password => ("Password:", unchanged),
            _ if unchanged.is_empty() => ("Key passphrase:", "only if the key is encrypted"),
            _ => ("Key passphrase:", unchanged),
        };
        ui.label(label);
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut *self.secret)
                    .password(!*show_secret)
                    .hint_text(hint)
                    .desired_width(280.0),
            );
            ui.toggle_value(show_secret, icons::EYE).on_hover_text("Show / hide");
        });
        ui.end_row();
        line(ui, "Start folder:", &mut self.start_dir, "home folder");
    }
}

const PROXY_HINT: &str = "Uses ProxyJump or ProxyCommand, which s3ops does not support";

/// `user@host:port`, the port only when unusual.
fn host_address(h: &Host) -> String {
    match h.port {
        22 => format!("{}@{}", h.user, h.hostname),
        port => format!("{}@{}:{port}", h.user, h.hostname),
    }
}

pub struct EditAccount {
    pub original: Option<Account>,
    name: String,
    kind: AccountKind,
    access_key: String,
    secret_key: Zeroizing<String>,
    show_secret: bool,
    region: String,
    endpoint: String,
    use_tls: bool,
    path_style: bool,
    accelerate: bool,
    sftp: SftpForm,
    use_master: bool,
    master_password: Zeroizing<String>,
    master_confirm: Zeroizing<String>,
    pub test_req: Option<ReqId>,
    pub test_result: Option<Result<String, String>>,
    pub error: Option<String>,
}

pub enum EditAction {
    Save,
    Test,
    Cancel,
}

/// What Save stores: the account metadata and, when keys were entered, the keys and the
/// master password (if master mode).
pub struct EditOutcome {
    pub account: Account,
    pub secret: Option<Secret>,
    pub master_password: Option<Zeroizing<String>>,
}

impl EditAccount {
    /// `hosts`: what `~/.ssh/config` offers.
    pub fn new(original: Option<Account>, backend_available: bool, hosts: Vec<Host>) -> Self {
        let template = original
            .clone()
            .unwrap_or_else(|| Account::new(String::new(), AccountKind::AmazonS3));
        Self {
            name: template.name.clone(),
            kind: template.kind,
            access_key: String::new(),
            secret_key: Zeroizing::default(),
            show_secret: false,
            region: template.region.clone(),
            endpoint: template.endpoint.clone(),
            use_tls: template.use_tls,
            path_style: template.path_style,
            accelerate: template.accelerate == Some(true),
            sftp: SftpForm::new(template.sftp.as_ref(), hosts),
            use_master: matches!(template.secret, SecretRef::Master(_)) || !backend_available,
            master_password: Zeroizing::default(),
            master_confirm: Zeroizing::default(),
            test_req: None,
            test_result: None,
            error: None,
            original,
        }
    }

    fn keys_entered(&self) -> bool {
        if self.kind == AccountKind::Sftp {
            return !self.sftp.secret.is_empty();
        }
        !self.access_key.trim().is_empty() || !self.secret_key.is_empty()
    }

    /// Metadata from the form; keeps the original id and secret reference.
    pub fn account(&self) -> Account {
        let mut account = self
            .original
            .clone()
            .unwrap_or_else(|| Account::new(String::new(), self.kind));
        account.name = self.name.trim().to_owned();
        if self.kind == AccountKind::Sftp {
            return Account {
                id: account.id,
                secret: account.secret,
                bookmarks: account.bookmarks,
                ..Account::new_sftp(account.name, self.sftp.config())
            };
        }
        account.kind = self.kind;
        account.sftp = None;
        account.endpoint = match self.kind {
            AccountKind::AmazonS3 => AWS_ENDPOINT.to_owned(),
            AccountKind::S3Compatible | AccountKind::Sftp => self.endpoint.trim().to_owned(),
        };
        account.region = self.region.trim().to_owned();
        account.use_tls = self.use_tls;
        account.path_style = self.path_style;
        account.accelerate = self.accelerate.then_some(true);
        account
    }

    /// Whether the secret stored for the original account is of the kind the form needs.
    fn stored_secret_fits(&self) -> bool {
        let Some(original) = &self.original else { return false };
        match (&original.sftp, self.kind) {
            (Some(old), AccountKind::Sftp) => {
                let password = |l: &SftpLogin| matches!(l, SftpLogin::Password { .. });
                password(&old.login) == (self.sftp.login == LoginKind::Password)
            }
            (None, AccountKind::AmazonS3 | AccountKind::S3Compatible) => true,
            _ => false,
        }
    }

    /// The secret typed into the form, if complete; `None` = keep the stored one.
    pub fn secret(&self) -> Result<Option<Secret>, String> {
        if self.kind == AccountKind::Sftp {
            let typed = self.sftp.secret.as_str();
            return match self.sftp.login {
                LoginKind::Password if !typed.is_empty() => Ok(Some(Secret::Password(typed.into()))),
                _ if self.stored_secret_fits() && typed.is_empty() => Ok(None),
                LoginKind::Password => Err("Enter the password.".into()),
                _ if typed.is_empty() => Ok(Some(Secret::None)),
                _ => Ok(Some(Secret::Passphrase(typed.into()))),
            };
        }
        if !self.keys_entered() && !self.stored_secret_fits() {
            return Err("Enter the Access Key ID and the Secret Access Key.".into());
        }
        if !self.keys_entered() {
            return Ok(None);
        }
        if self.access_key.trim().is_empty() || self.secret_key.is_empty() {
            return Err("Enter both the Access Key ID and the Secret Access Key.".into());
        }
        Ok(Some(Credentials::new(self.access_key.trim(), self.secret_key.as_str()).into()))
    }

    /// Validates the storage-related inputs and returns what to store.
    pub fn outcome(&self) -> Result<EditOutcome, String> {
        let secret = self.secret()?;
        let was_master = match self.original.as_ref().map(|a| &a.secret) {
            Some(SecretRef::Master(_)) => Some(true),
            Some(SecretRef::Keyring) => Some(false),
            Some(SecretRef::None) | None => None,
        };
        if secret.is_none() && was_master.is_some_and(|m| m != self.use_master) {
            return Err("Re-enter the secret to change how it is stored.".into());
        }
        let master_password = match (&secret, self.use_master) {
            (Some(Secret::None), _) => None,
            (Some(_), true) => {
                if self.master_password.is_empty() {
                    return Err("Enter a master password.".into());
                }
                if *self.master_password != *self.master_confirm {
                    return Err("The master passwords do not match.".into());
                }
                Some(self.master_password.clone())
            }
            _ => None,
        };
        Ok(EditOutcome {
            account: self.account(),
            secret,
            master_password,
        })
    }

    pub fn ui(&mut self, ctx: &egui::Context, backend_available: bool) -> Option<EditAction> {
        let mut action = None;
        let editing = self.original.is_some();
        Modal::new(Id::unique("edit_account")).show(ctx, |ui| {
            ui.heading(if editing { "Edit Account" } else { "Add New Account" });
            ui.add_space(4.0);
            egui::Grid::new("edit_account_grid")
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Display name:");
                    ui.add(TextEdit::singleline(&mut self.name).desired_width(320.0));
                    ui.end_row();

                    ui.label("Account type:");
                    let before = self.kind;
                    ComboBox::from_id_salt("account_kind")
                        .selected_text(kind_label(self.kind))
                        .width(320.0)
                        .show_ui(ui, |ui| {
                            for kind in [AccountKind::AmazonS3, AccountKind::S3Compatible, AccountKind::Sftp] {
                                ui.selectable_value(&mut self.kind, kind, kind_label(kind));
                            }
                        });
                    if self.kind != before {
                        self.path_style = self.kind == AccountKind::S3Compatible;
                        if self.kind == AccountKind::AmazonS3 {
                            self.endpoint = AWS_ENDPOINT.to_owned();
                        }
                        if before == AccountKind::Sftp && self.region.is_empty() {
                            self.region = DEFAULT_REGION.to_owned();
                            self.use_tls = true;
                        }
                    }
                    ui.end_row();

                    let unchanged = if self.stored_secret_fits() { "(unchanged)" } else { "" };
                    if self.kind == AccountKind::Sftp {
                        self.sftp.rows(ui, &mut self.show_secret, unchanged);
                        return;
                    }
                    ui.label("Access Key ID:");
                    ui.add(
                        TextEdit::singleline(&mut self.access_key)
                            .hint_text(unchanged)
                            .desired_width(320.0),
                    );
                    ui.end_row();

                    ui.label("Secret Access Key:");
                    ui.horizontal(|ui| {
                        ui.add(
                            TextEdit::singleline(&mut *self.secret_key)
                                .password(!self.show_secret)
                                .hint_text(unchanged)
                                .desired_width(280.0),
                        );
                        ui.toggle_value(&mut self.show_secret, icons::EYE).on_hover_text("Show / hide");
                    });
                    ui.end_row();

                    ui.label("Default region:");
                    ui.add(
                        TextEdit::singleline(&mut self.region)
                            .hint_text(DEFAULT_REGION)
                            .desired_width(320.0),
                    );
                    ui.end_row();

                    ui.label("Endpoint:");
                    ui.add_enabled(
                        self.kind == AccountKind::S3Compatible,
                        TextEdit::singleline(&mut self.endpoint)
                            .hint_text("host:port")
                            .desired_width(320.0),
                    );
                    ui.end_row();
                });

            ui.add_space(4.0);
            if self.kind != AccountKind::Sftp {
                ui.checkbox(&mut self.use_tls, "Use secure transfer (SSL/TLS)");
                ui.checkbox(&mut self.path_style, "Use path-style addressing");
                ui.checkbox(&mut self.accelerate, "Use Transfer Acceleration");
            }
            ui.add_enabled(
                backend_available,
                egui::Checkbox::new(&mut self.use_master, "Encrypt the stored secret with a master password"),
            );
            if !backend_available {
                ui.label(
                    RichText::new("No OS credential store is available; secrets are encrypted with a master password.")
                        .small(),
                );
            }
            if self.use_master && (self.keys_entered() || (!editing && self.kind != AccountKind::Sftp)) {
                egui::Grid::new("master_grid")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Master password:");
                        ui.add(
                            TextEdit::singleline(&mut *self.master_password)
                                .password(true)
                                .desired_width(240.0),
                        );
                        ui.end_row();
                        ui.label("Confirm:");
                        ui.add(
                            TextEdit::singleline(&mut *self.master_confirm)
                                .password(true)
                                .desired_width(240.0),
                        );
                        ui.end_row();
                    });
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let testing = self.test_req.is_some();
                if ui.add_enabled(!testing, egui::Button::new("Test connection")).clicked() {
                    action = Some(EditAction::Test);
                }
                if testing {
                    ui.spinner();
                }
                match &self.test_result {
                    Some(Ok(text)) => {
                        ui.label(RichText::new(text).color(theme::success(ui)));
                    }
                    Some(Err(text)) => {
                        ui.label(RichText::new(text).color(theme::error(ui)));
                    }
                    None => {}
                }
            });
            if let Some(error) = &self.error {
                ui.label(RichText::new(error).color(theme::error(ui)));
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    action = Some(EditAction::Save);
                }
                if ui.button("Cancel").clicked() {
                    action = Some(EditAction::Cancel);
                }
            });
        });
        action
    }
}

// ---------------------------------------------------------------------------------------------

/// Turns hosts of `~/.ssh/config` into accounts.
pub struct ImportSsh {
    hosts: Vec<(Host, bool)>,
    pub error: Option<String>,
}

pub enum ImportAction {
    Import(Vec<Account>),
    Cancel,
}

/// Whether an account already uses this host alias.
fn imported(config: &Config, alias: &str) -> bool {
    config.accounts.iter().filter_map(|a| a.sftp.as_ref()).any(|s| {
        matches!(&s.login, SftpLogin::SshConfig { host_alias } if host_alias == alias)
    })
}

/// An account that follows the ssh config; the name is made unique.
fn import_account(config: &Config, alias: &str) -> Account {
    let taken = |name: &str| config.accounts.iter().any(|a| a.name.trim().eq_ignore_ascii_case(name));
    let name = std::iter::once(alias.to_owned())
        .chain((2..).map(|n| format!("{alias} ({n})")))
        .find(|n| !taken(n))
        .unwrap_or_else(|| alias.to_owned());
    let login = SftpLogin::SshConfig {
        host_alias: alias.to_owned(),
    };
    Account::new_sftp(
        name,
        SftpConfig {
            login,
            start_dir: String::new(),
        },
    )
}

impl ImportSsh {
    pub fn new(hosts: Vec<Host>) -> Self {
        Self {
            hosts: hosts.into_iter().map(|h| (h, false)).collect(),
            error: None,
        }
    }

    pub fn ui(&mut self, ctx: &egui::Context, config: &Config) -> Option<ImportAction> {
        let mut action = None;
        Modal::new(Id::unique("import_ssh")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading("Import from SSH config");
            ui.label("Hosts in ~/.ssh/config. Imported accounts log in with the keys and the SSH agent set there.");
            ui.add_space(4.0);
            if self.hosts.is_empty() {
                ui.weak("No hosts found.");
            }
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                egui::Grid::new("import_ssh_grid")
                    .num_columns(3)
                    .striped(true)
                    .spacing([16.0, 4.0])
                    .show(ui, |ui| {
                        for (host, chosen) in &mut self.hosts {
                            let known = imported(config, &host.alias);
                            let possible = !known && host.proxy.is_none();
                            ui.add_enabled(possible, egui::Checkbox::new(chosen, &host.alias));
                            ui.label(host_address(host));
                            if known {
                                ui.weak("already added");
                            } else if host.proxy.is_some() {
                                ui.weak("needs a proxy: not supported").on_hover_text(PROXY_HINT);
                            }
                            ui.end_row();
                        }
                    });
            });
            if let Some(error) = &self.error {
                ui.label(RichText::new(error).color(theme::error(ui)));
            }
            ui.separator();
            let count = self.hosts.iter().filter(|(_, chosen)| *chosen).count();
            ui.horizontal(|ui| {
                let import = egui::Button::new(format!("Import ({count})"));
                if ui.add_enabled(count > 0, import).clicked() {
                    let chosen = self.hosts.iter().filter(|(_, chosen)| *chosen);
                    action = Some(ImportAction::Import(
                        chosen.map(|(h, _)| import_account(config, &h.alias)).collect(),
                    ));
                }
                if ui.button("Cancel").clicked() {
                    action = Some(ImportAction::Cancel);
                }
            });
        });
        action
    }
}

// ---------------------------------------------------------------------------------------------

/// First contact with an SSH server: the user decides whether its key is genuine.
pub struct HostKeyDialog {
    pub key: HostKey,
    /// The key came up in Test connection.
    pub test: bool,
}

impl HostKeyDialog {
    /// `Some(true)` = trust.
    pub fn ui(&self, ctx: &egui::Context) -> Option<bool> {
        let mut answer = None;
        Modal::new(Id::unique("host_key")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.heading("Unknown server");
            ui.label(format!(
                "s3ops has not connected to {} (port {}) before and cannot tell whether it is the right server. \
                 Compare its {} key fingerprint with one from a source you trust:",
                self.key.host, self.key.port, self.key.algorithm
            ));
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(&self.key.fingerprint).monospace()).selectable(true));
            ui.add_space(4.0);
            if self.key.known_otherwise {
                ui.label(
                    RichText::new("known_hosts lists this server with keys of another type. Be careful.")
                        .color(theme::warn(ui)),
                );
            }
            ui.horizontal(|ui| {
                if ui.button("Trust and connect").clicked() {
                    answer = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(false);
                }
            });
        });
        answer
    }
}

// ---------------------------------------------------------------------------------------------

pub struct Unlock {
    pub account_id: Uuid,
    pub account_name: String,
    pub wrong_password: bool,
    password: Zeroizing<String>,
    focused: bool,
}

pub enum UnlockAction {
    Submit(Zeroizing<String>),
    Cancel,
}

impl Unlock {
    pub fn new(account_id: Uuid, account_name: String, wrong_password: bool) -> Self {
        Self {
            account_id,
            account_name,
            wrong_password,
            password: Zeroizing::default(),
            focused: false,
        }
    }

    pub fn ui(&mut self, ctx: &egui::Context) -> Option<UnlockAction> {
        let mut action = None;
        Modal::new(Id::unique("unlock")).show(ctx, |ui| {
            ui.heading("Master password");
            ui.label(format!(
                "Account “{}” is protected with a master password.",
                self.account_name
            ));
            let response = ui.add(
                TextEdit::singleline(&mut *self.password)
                    .password(true)
                    .desired_width(280.0),
            );
            if !self.focused {
                response.request_focus();
                self.focused = true;
            }
            if self.wrong_password {
                ui.label(RichText::new("Wrong password").color(theme::error(ui)));
            }
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if (ui.button("Unlock").clicked() || enter) && !self.password.is_empty() {
                    action = Some(UnlockAction::Submit(std::mem::take(&mut self.password)));
                }
                if ui.button("Cancel").clicked() {
                    action = Some(UnlockAction::Cancel);
                }
            });
        });
        action
    }
}

// ---------------------------------------------------------------------------------------------

pub struct ConfirmDelete {
    pub account_id: Uuid,
    pub account_name: String,
}

impl ConfirmDelete {
    /// `Some(true)` = delete, `Some(false)` = keep.
    pub fn ui(&self, ctx: &egui::Context) -> Option<bool> {
        let mut answer = None;
        Modal::new(Id::unique("confirm_delete")).show(ctx, |ui| {
            ui.heading("Delete account");
            ui.label(format!(
                "Delete account “{}”? Its stored keys are deleted too.",
                self.account_name
            ));
            ui.horizontal(|ui| {
                if ui.button("Delete").clicked() {
                    answer = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(false);
                }
            });
        });
        answer
    }
}

// ---------------------------------------------------------------------------------------------

/// Confirm deleting the selected files/folders (DEL-1): folders delete their whole content.
#[derive(Clone)]
pub struct DeletePrompt {
    pub bucket: String,
    /// Keys to delete; a folder key ending in `/` deletes everything below it.
    pub keys: Vec<String>,
    /// Display names aligned with `keys`, for the preview list.
    pub names: Vec<String>,
}

impl DeletePrompt {
    /// `Some(true)` = delete, `Some(false)` = keep.
    pub fn ui(&self, ctx: &egui::Context) -> Option<bool> {
        let mut answer = None;
        Modal::new(Id::unique("delete_items")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Delete");
            ui.label(format!(
                "Permanently delete {} item(s) from {}?",
                self.keys.len(),
                if self.bucket.is_empty() { "the server" } else { &self.bucket }
            ));
            egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                for (name, key) in self.names.iter().zip(&self.keys) {
                    ui.label(format!("{name}  ({key})"));
                }
            });
            ui.add_space(4.0);
            ui.strong("This cannot be undone.");
            ui.horizontal(|ui| {
                if ui.button("Delete").clicked() {
                    answer = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(false);
                }
            });
        });
        answer
    }
}

// ---------------------------------------------------------------------------------------------

/// New folder: a name, or a nested path `a/b/c`, below the listed folder.
pub struct NewFolderDialog {
    pub bucket: String,
    pub prefix: String,
    /// See `Capabilities::free_names`.
    free_names: bool,
    name: String,
    error: Option<String>,
    focused: bool,
}

pub enum NewFolderAction {
    Create(String),
    Cancel,
}

impl NewFolderDialog {
    pub fn new(bucket: String, prefix: String, free_names: bool) -> Self {
        Self { bucket, prefix, free_names, name: String::new(), error: None, focused: false }
    }

    pub fn ui(&mut self, ctx: &egui::Context) -> Option<NewFolderAction> {
        let mut action = None;
        Modal::new(Id::unique("new_folder")).show(ctx, |ui| {
            ui.heading("New folder");
            ui.label(format!("Create in {}/{}", self.bucket, self.prefix));
            let response = ui.add(
                TextEdit::singleline(&mut self.name).hint_text("name or a/b/c").desired_width(320.0),
            );
            if !self.focused {
                response.request_focus();
                self.focused = true;
            }
            ui.weak(if self.free_names {
                "Use / for nested folders."
            } else {
                "Letters, digits, - _ . — use / for nested folders."
            });
            if let Some(error) = &self.error {
                ui.label(RichText::new(error).color(theme::error(ui)));
            }
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if ui.button("Create").clicked() || enter {
                    // On a validation error the dialog stays open (App only closes on an action).
                    match folder_key(&self.prefix, &self.name, self.free_names) {
                        Ok(key) => action = Some(NewFolderAction::Create(key)),
                        Err(e) => self.error = Some(e),
                    }
                }
                if ui.button("Cancel").clicked() {
                    action = Some(NewFolderAction::Cancel);
                }
            });
        });
        action
    }
}

// ---------------------------------------------------------------------------------------------

/// Rename one file or folder: `source` is its full key (folder prefixes end in `/`).
pub struct RenameDialog {
    pub bucket: String,
    pub source: String,
    free_names: bool,
    name: String,
    error: Option<String>,
    focused: bool,
}

pub enum RenameAction {
    Rename(String),
    Cancel,
}

impl RenameDialog {
    pub fn new(bucket: String, source: String, name: String, free_names: bool) -> Self {
        Self { bucket, source, free_names, name, error: None, focused: false }
    }

    pub fn ui(&mut self, ctx: &egui::Context) -> Option<RenameAction> {
        let mut action = None;
        Modal::new(Id::unique("rename_item")).show(ctx, |ui| {
            ui.heading("Rename");
            ui.weak(format!("{}/{}", self.bucket, self.source));
            let response = ui.add(TextEdit::singleline(&mut self.name).hint_text("New name").desired_width(320.0));
            if !self.focused {
                response.request_focus();
                self.focused = true;
            }
            if let Some(error) = &self.error {
                ui.label(RichText::new(error).color(theme::error(ui)));
            }
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if ui.button("Rename").clicked() || enter {
                    // On a validation error the dialog stays open (App only closes on an action).
                    match renamed_key(&self.source, &self.name, self.free_names) {
                        Ok(key) if key == self.source => self.error = Some("Enter a different name.".into()),
                        Ok(_) => action = Some(RenameAction::Rename(self.name.trim().to_owned())),
                        Err(e) => self.error = Some(e),
                    }
                }
                if ui.button("Cancel").clicked() {
                    action = Some(RenameAction::Cancel);
                }
            });
        });
        action
    }
}

// ---------------------------------------------------------------------------------------------

/// Bucket Properties (BKT-2).
pub struct BucketPropsDialog {
    pub req_id: ReqId,
    pub bucket: String,
    pub created: Option<i64>,
    pub result: Option<Result<Vec<(String, PropValue)>, String>>,
}

impl BucketPropsDialog {
    /// Returns true when closed.
    pub fn ui(&self, ctx: &egui::Context) -> bool {
        let mut close = false;
        Modal::new(Id::unique("bucket_props")).show(ctx, |ui| {
            ui.set_width(760.0);
            ui.heading(format!("Bucket Properties — {}", self.bucket));
            ui.add_space(4.0);
            egui::ScrollArea::vertical().max_height(480.0).show(ui, |ui| {
                egui::Grid::new("bucket_props_grid")
                    .num_columns(2)
                    .striped(true)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        ui.strong("Name");
                        ui.label(&self.bucket);
                        ui.end_row();
                        ui.strong("Creation date");
                        ui.label(self.created.map(local_time).unwrap_or_default());
                        ui.end_row();
                        match &self.result {
                            None => {
                                ui.spinner();
                                ui.label("Loading…");
                                ui.end_row();
                            }
                            Some(Err(e)) => {
                                ui.strong("Error");
                                ui.label(RichText::new(e).color(theme::error(ui)));
                                ui.end_row();
                            }
                            Some(Ok(rows)) => {
                                for (label, value) in rows {
                                    ui.strong(label);
                                    match value {
                                        PropValue::Value(v) => {
                                            ui.add(egui::Label::new(RichText::new(v).monospace()).wrap())
                                        }
                                        PropValue::NotConfigured => ui.weak("Not configured"),
                                        PropValue::Denied => ui.label(RichText::new("Access denied").color(theme::error(ui))),
                                        PropValue::Error(e) => {
                                            ui.add(egui::Label::new(RichText::new(e).color(theme::error(ui))).wrap())
                                        }
                                    };
                                    ui.end_row();
                                }
                            }
                        }
                    });
            });
            ui.separator();
            if ui.button("Close").clicked() {
                close = true;
            }
        });
        close
    }
}

// ---------------------------------------------------------------------------------------------

/// FIL-5 anonymous access: "Public" when the plain URL opens without credentials, otherwise
/// "Blocked" with the reason (HTTP status or error) on hover.
pub fn url_access_label(ui: &mut egui::Ui, status: &UrlStatus) {
    match status {
        UrlStatus::Public => {
            ui.label(RichText::new("Public").color(theme::success(ui)))
                .on_hover_text("Opens without credentials");
        }
        // Private objects are normal, so "Blocked" is a caution colour, not the error red.
        UrlStatus::NotPublic => {
            ui.label(RichText::new("Blocked").color(theme::warn(ui)))
                .on_hover_text("HTTP 403 Forbidden: anonymous access is not allowed");
        }
        UrlStatus::Error(e) => {
            ui.label(RichText::new("Blocked").color(theme::warn(ui)))
                .on_hover_text(e.as_str());
        }
    }
}

pub struct WebUrlRow {
    pub info: UrlInfo,
    pub presign_req: Option<ReqId>,
    pub presigned: Option<Result<String, String>>,
}

/// Web URLs (FIL-5).
pub struct WebUrlsDialog {
    pub req_id: ReqId,
    pub bucket: String,
    pub count: usize,
    pub rows: Option<Result<Vec<WebUrlRow>, String>>,
    pub expires_s: u32,
}

pub enum WebUrlsAction {
    Presign { index: usize, key: String, expires_s: u32 },
    Close,
}

impl WebUrlsDialog {
    pub fn ui(&mut self, ctx: &egui::Context) -> Option<WebUrlsAction> {
        let mut action = None;
        Modal::new(Id::unique("web_urls")).show(ctx, |ui| {
            ui.set_width(820.0);
            ui.heading(format!("Web URLs — {} object(s)", self.count));
            ui.add_space(4.0);
            match &self.rows {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Checking public access…");
                    });
                }
                Some(Err(e)) => {
                    ui.label(RichText::new(e).color(theme::error(ui)));
                }
                Some(Ok(rows)) => {
                    ui.horizontal(|ui| {
                        ui.label("Presigned URL expiry (seconds):");
                        ui.add(egui::DragValue::new(&mut self.expires_s).range(1..=MAX_PRESIGN_SECS));
                        ui.weak("max 604800 (7 days)");
                    });
                    egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                        for (index, row) in rows.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.strong(&row.info.key);
                                url_access_label(ui, &row.info.status);
                                if row.info.status != UrlStatus::Public {
                                    if row.presign_req.is_some() {
                                        ui.spinner();
                                    } else if let Some(Err(e)) = &row.presigned {
                                        ui.label(RichText::new(e).color(theme::error(ui)));
                                    } else if row.presigned.is_none() && ui.button("Presign").clicked() {
                                        action = Some(WebUrlsAction::Presign {
                                            index,
                                            key: row.info.key.clone(),
                                            expires_s: self.expires_s,
                                        });
                                    }
                                }
                            });
                            let url = match &row.presigned {
                                Some(Ok(url)) => url.as_str(),
                                _ => row.info.url.as_str(),
                            };
                            ui.add(egui::Label::new(RichText::new(url).monospace()).wrap());
                            ui.separator();
                        }
                    });
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                if let Some(Ok(rows)) = &self.rows
                    && ui.button("Copy all").clicked()
                {
                    let text = rows
                        .iter()
                        .map(|r| match &r.presigned {
                            Some(Ok(url)) => url.clone(),
                            _ => r.info.url.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    ui.ctx().copy_text(text);
                }
                if ui.button("Close").clicked() {
                    action = Some(WebUrlsAction::Close);
                }
            });
        });
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sftp_form(login: LoginKind, original: Option<Account>) -> EditAccount {
        let mut edit = EditAccount::new(original, true, Vec::new());
        edit.kind = AccountKind::Sftp;
        edit.name = "srv".into();
        edit.sftp.login = login;
        edit.sftp.host = " host ".into();
        edit.sftp.user = "me".into();
        edit.sftp.key_file = "~/.ssh/id".into();
        edit
    }

    #[test]
    fn sftp_accounts_from_the_form() {
        let mut edit = sftp_form(LoginKind::Password, None);
        assert!(edit.outcome().is_err(), "a password is required");
        edit.sftp.secret = Zeroizing::new("pw".into());
        let saved = edit.outcome().unwrap();
        assert!(matches!(saved.secret, Some(Secret::Password(_))));
        assert_eq!(saved.account.kind, AccountKind::Sftp);
        let SftpLogin::Password { host, port, .. } = &saved.account.sftp.as_ref().unwrap().login else {
            panic!("password login expected");
        };
        assert_eq!((host.as_str(), *port), ("host", 22));

        // A key without passphrase stores nothing and needs no master password.
        let mut edit = sftp_form(LoginKind::Key, None);
        edit.use_master = true;
        let saved = edit.outcome().unwrap();
        assert!(matches!(saved.secret, Some(Secret::None)) && saved.master_password.is_none());
    }

    #[test]
    fn a_stored_secret_is_kept_only_for_the_same_kind_of_login() {
        let mut stored = sftp_form(LoginKind::Password, None).account();
        stored.secret = SecretRef::Keyring;
        let same = sftp_form(LoginKind::Password, Some(stored.clone()));
        let kept = same.outcome().unwrap();
        assert!(kept.secret.is_none() && kept.account.secret == SecretRef::Keyring && kept.account.id == stored.id);
        let key = sftp_form(LoginKind::Key, Some(stored.clone()));
        assert!(matches!(key.outcome().unwrap().secret, Some(Secret::None)));
        let mut s3 = EditAccount::new(Some(stored), true, Vec::new());
        s3.kind = AccountKind::AmazonS3;
        assert!(s3.outcome().is_err(), "S3 keys are required");
    }

    #[test]
    fn imported_accounts_get_free_names() {
        let mut config = Config::default();
        config.accounts.push(Account::new("web", AccountKind::AmazonS3));
        assert!(!imported(&config, "web"));
        let account = import_account(&config, "web");
        assert_eq!((account.name.as_str(), &account.secret), ("web (2)", &SecretRef::None));
        config.accounts.push(account);
        assert!(imported(&config, "web") && config.validate().is_empty());
    }
}
