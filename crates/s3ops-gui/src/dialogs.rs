//! Account dialogs: Manage Accounts, Edit Account (ACC-1, ACC-2, ACC-5, ACC-6), Unlock,
//! delete confirmation (ACC-3).

use eframe::egui::{self, ComboBox, Id, Modal, RichText, TextEdit};
use s3ops_core::config::{AWS_ENDPOINT, Account, AccountKind, Config, DEFAULT_REGION, SecretRef};
use s3ops_core::events::ReqId;
use s3ops_core::format::local_time;
use s3ops_core::s3::{MAX_PRESIGN_SECS, PropValue, UrlInfo, UrlStatus, folder_key, renamed_key};
use s3ops_core::secrets::Credentials;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::theme::{self, icons};

fn kind_label(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::AmazonS3 => "Amazon S3",
        AccountKind::S3Compatible => "S3 Compatible",
    }
}

// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct ManageAccounts {
    selected: Option<Uuid>,
}

pub enum ManageAction {
    Add,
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
    pub credentials: Option<Credentials>,
    pub master_password: Option<Zeroizing<String>>,
}

impl EditAccount {
    pub fn new(original: Option<Account>, backend_available: bool) -> Self {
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
        !self.access_key.trim().is_empty() || !self.secret_key.is_empty()
    }

    /// Metadata from the form; keeps the original id and secret reference.
    pub fn account(&self) -> Account {
        let mut account = self
            .original
            .clone()
            .unwrap_or_else(|| Account::new(String::new(), self.kind));
        account.name = self.name.trim().to_owned();
        account.kind = self.kind;
        account.endpoint = match self.kind {
            AccountKind::AmazonS3 => AWS_ENDPOINT.to_owned(),
            AccountKind::S3Compatible => self.endpoint.trim().to_owned(),
        };
        account.region = self.region.trim().to_owned();
        account.use_tls = self.use_tls;
        account.path_style = self.path_style;
        account.accelerate = self.accelerate.then_some(true);
        account
    }

    /// Keys typed into the form, if complete.
    pub fn credentials(&self) -> Result<Option<Credentials>, String> {
        if !self.keys_entered() {
            return Ok(None);
        }
        if self.access_key.trim().is_empty() || self.secret_key.is_empty() {
            return Err("Enter both the Access Key ID and the Secret Access Key.".into());
        }
        Ok(Some(Credentials::new(self.access_key.trim(), self.secret_key.as_str())))
    }

    /// Validates the storage-related inputs and returns what to store.
    pub fn outcome(&self) -> Result<EditOutcome, String> {
        let credentials = self.credentials()?;
        let was_master = matches!(self.original.as_ref().map(|a| &a.secret), Some(SecretRef::Master(_)));
        match (&self.original, &credentials) {
            (None, None) => return Err("Enter the Access Key ID and the Secret Access Key.".into()),
            (Some(_), None) if was_master != self.use_master => {
                return Err("Re-enter the keys to change how they are stored.".into());
            }
            _ => {}
        }
        let master_password = match (&credentials, self.use_master) {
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
            credentials,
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
                            for kind in [AccountKind::AmazonS3, AccountKind::S3Compatible] {
                                ui.selectable_value(&mut self.kind, kind, kind_label(kind));
                            }
                        });
                    if self.kind != before {
                        self.path_style = self.kind == AccountKind::S3Compatible;
                        if self.kind == AccountKind::AmazonS3 {
                            self.endpoint = AWS_ENDPOINT.to_owned();
                        }
                    }
                    ui.end_row();

                    let unchanged = if editing { "(unchanged)" } else { "" };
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
            ui.checkbox(&mut self.use_tls, "Use secure transfer (SSL/TLS)");
            ui.checkbox(&mut self.path_style, "Use path-style addressing");
            ui.checkbox(&mut self.accelerate, "Use Transfer Acceleration");
            ui.add_enabled(
                backend_available,
                egui::Checkbox::new(&mut self.use_master, "Encrypt access keys with a master password"),
            );
            if !backend_available {
                ui.label(
                    RichText::new("No OS credential store is available; keys are encrypted with a master password.")
                        .small(),
                );
            }
            if self.use_master && (self.keys_entered() || !editing) {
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
                self.bucket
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
    name: String,
    error: Option<String>,
    focused: bool,
}

pub enum NewFolderAction {
    Create(String),
    Cancel,
}

impl NewFolderDialog {
    pub fn new(bucket: String, prefix: String) -> Self {
        Self { bucket, prefix, name: String::new(), error: None, focused: false }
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
            ui.weak("Letters, digits, - _ . — use / for nested folders.");
            if let Some(error) = &self.error {
                ui.label(RichText::new(error).color(theme::error(ui)));
            }
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if ui.button("Create").clicked() || enter {
                    // On a validation error the dialog stays open (App only closes on an action).
                    match folder_key(&self.prefix, &self.name) {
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
    name: String,
    error: Option<String>,
    focused: bool,
}

pub enum RenameAction {
    Rename(String),
    Cancel,
}

impl RenameDialog {
    pub fn new(bucket: String, source: String, name: String) -> Self {
        Self { bucket, source, name, error: None, focused: false }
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
                    match renamed_key(&self.source, &self.name) {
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
