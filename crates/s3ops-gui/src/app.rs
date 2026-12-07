//! Main window (docs/requirements.md §5): menu bar, bucket tree, path bar, file table, pager.

use eframe::egui::{self, Align, Color32, Key, KeyboardShortcut, Layout, Modifiers, RichText, TextEdit};
use s3ops_core::config::{Account, Config, ConfigStore};
use s3ops_core::events::{Command, Event, ReqId};
use s3ops_core::platform::secret_backend_available;
use s3ops_core::redact::SecretString;
use s3ops_core::s3::{BucketInfo, parent_prefix, parse_location};
use s3ops_core::secrets::{StorageMode, delete_credentials, store_credentials};
use s3ops_core::service::CoreHandle;
use uuid::Uuid;

use crate::dialogs::{ConfirmDelete, EditAccount, EditAction, ManageAccounts, ManageAction, Unlock, UnlockAction};
use crate::file_table::{FileTable, RowKind};
use crate::listing::PagedListing;

const ERROR: Color32 = Color32::from_rgb(220, 70, 60);
const ACCOUNT_KEYS: [Key; 9] = [
    Key::Num1,
    Key::Num2,
    Key::Num3,
    Key::Num4,
    Key::Num5,
    Key::Num6,
    Key::Num7,
    Key::Num8,
    Key::Num9,
];

fn shortcut(modifiers: Modifiers, key: Key) -> KeyboardShortcut {
    KeyboardShortcut::new(modifiers, key)
}

const CMD_ALT: Modifiers = Modifiers::COMMAND.plus(Modifiers::ALT);

enum AccountStatus {
    None,
    Connecting,
    Locked,
    Ready,
    Failed(String),
}

#[derive(Default)]
struct Dialogs {
    manage: Option<ManageAccounts>,
    edit: Option<EditAccount>,
    unlock: Option<Unlock>,
    delete: Option<ConfirmDelete>,
}

impl Dialogs {
    fn any_open(&self) -> bool {
        self.manage.is_some() || self.edit.is_some() || self.unlock.is_some() || self.delete.is_some()
    }
}

pub struct App {
    core: CoreHandle,
    /// `None` when config.toml could not be read; the file is then never overwritten.
    store: Option<ConfigStore>,
    config: Config,
    backend_available: bool,
    active: Option<Uuid>,
    status: AccountStatus,
    buckets: Vec<BucketInfo>,
    buckets_loading: bool,
    buckets_error: Option<String>,
    listing: Option<PagedListing>,
    table: FileTable,
    path_text: String,
    next_req: ReqId,
    dialogs: Dialogs,
    message: Option<String>,
}

impl App {
    pub fn new(core: CoreHandle, store: ConfigStore, loaded: Result<Config, String>) -> Self {
        let (store, config, message) = match loaded {
            Ok(config) => (Some(store), config, None),
            Err(e) => (
                None,
                Config::default(),
                Some(format!("{e} — changes will not be saved until the file is fixed")),
            ),
        };
        let mut app = Self {
            core,
            store,
            config,
            backend_available: secret_backend_available(),
            active: None,
            status: AccountStatus::None,
            buckets: Vec::new(),
            buckets_loading: false,
            buckets_error: None,
            listing: None,
            table: FileTable::default(),
            path_text: String::new(),
            next_req: 1,
            dialogs: Dialogs::default(),
            message,
        };
        if let Some(id) = app.config.last_account().map(|a| a.id) {
            app.activate(id);
        }
        app
    }

    fn req_id(&mut self) -> ReqId {
        self.next_req += 1;
        self.next_req
    }

    fn save_config(&mut self) -> Result<(), String> {
        let store = self
            .store
            .as_ref()
            .ok_or("config.toml could not be read at startup; not overwriting it")?;
        store.save(&self.config).map_err(|e| e.to_string())
    }

    fn active_account(&self) -> Option<&Account> {
        self.active.and_then(|id| self.config.account(id))
    }

    // --- accounts ------------------------------------------------------------------------------

    /// Makes `id` active and remembers it across restarts (ACC-4).
    fn activate(&mut self, id: Uuid) {
        let Some(account) = self.config.account(id).cloned() else {
            return;
        };
        self.reset_view();
        self.active = Some(id);
        self.status = AccountStatus::Connecting;
        self.dialogs.unlock = None;
        self.core.send(Command::SetAccount {
            account,
            settings: self.config.settings.clone(),
        });
        if self.config.last_account != Some(id) {
            self.config.last_account = Some(id);
            if let Err(e) = self.save_config() {
                self.message = Some(e);
            }
        }
    }

    fn deactivate(&mut self) {
        self.reset_view();
        self.active = None;
        self.status = AccountStatus::None;
    }

    fn reset_view(&mut self) {
        self.cancel_listing();
        self.listing = None;
        self.buckets.clear();
        self.buckets_error = None;
        self.buckets_loading = false;
        self.table.set_page("", None);
        self.path_text.clear();
    }

    fn refresh_buckets(&mut self) {
        if matches!(self.status, AccountStatus::Ready) {
            self.buckets_loading = true;
            self.buckets_error = None;
            self.core.send(Command::ListBuckets);
        }
    }

    fn save_edit(&mut self) {
        let Some(edit) = self.dialogs.edit.as_mut() else { return };
        let outcome = match edit.outcome() {
            Ok(o) => o,
            Err(e) => {
                edit.error = Some(e);
                return;
            }
        };
        let mut account = outcome.account;
        let is_new = self.config.account(account.id).is_none();

        let mut candidate = self.config.clone();
        match candidate.accounts.iter_mut().find(|a| a.id == account.id) {
            Some(slot) => *slot = account.clone(),
            None => candidate.accounts.push(account.clone()),
        }
        let issues = candidate.validate();
        if !issues.is_empty() {
            let label = |field: &str| match field.rsplit('.').next() {
                Some("name") => "Display name",
                Some("endpoint") => "Endpoint",
                Some("region") => "Default region",
                _ => "Setting",
            };
            edit.error = Some(
                issues
                    .iter()
                    .map(|i| format!("{} {}", label(&i.field), i.message))
                    .collect::<Vec<_>>()
                    .join("; "),
            );
            return;
        }

        let obsolete = match &outcome.credentials {
            Some(creds) => {
                let mode = match &outcome.master_password {
                    Some(password) => StorageMode::Master { password },
                    None => StorageMode::Keyring,
                };
                match store_credentials(&mut account, creds, mode) {
                    Ok(o) => Some(o),
                    Err(e) => {
                        edit.error = Some(e.to_string());
                        return;
                    }
                }
            }
            None => None,
        };

        let previous = self.config.clone();
        match self.config.accounts.iter_mut().find(|a| a.id == account.id) {
            Some(slot) => *slot = account.clone(),
            None => self.config.accounts.push(account.clone()),
        }
        if let Err(e) = self.save_config() {
            self.config = previous;
            if is_new {
                // Best effort: do not leave keys of an account that was never saved.
                let _ = delete_credentials(&account);
            }
            if let Some(edit) = self.dialogs.edit.as_mut() {
                edit.error = Some(e);
            }
            return;
        }
        if let Some(Err(e)) = obsolete.map(|o| o.purge()) {
            self.message = Some(format!("Could not remove the old copy of the keys: {e}"));
        }
        self.dialogs.edit = None;
        if is_new || self.active == Some(account.id) {
            self.activate(account.id);
        }
    }

    fn test_connection(&mut self) {
        let req_id = self.req_id();
        let settings = self.config.settings.clone();
        let Some(edit) = self.dialogs.edit.as_mut() else { return };
        let credentials = match edit.credentials() {
            Ok(c) => c,
            Err(e) => {
                edit.test_result = Some(Err(e));
                return;
            }
        };
        if credentials.is_none() && edit.original.is_none() {
            edit.test_result = Some(Err("Enter the keys first.".into()));
            return;
        }
        edit.test_req = Some(req_id);
        edit.test_result = None;
        self.core.send(Command::TestConnection {
            req_id,
            account: edit.account(),
            settings,
            credentials,
        });
    }

    fn delete_account(&mut self, id: Uuid) {
        let Some(account) = self.config.account(id).cloned() else {
            return;
        };
        let previous = self.config.clone();
        self.config.accounts.retain(|a| a.id != id);
        if self.config.last_account == Some(id) {
            self.config.last_account = None;
        }
        if let Err(e) = self.save_config() {
            self.config = previous;
            self.message = Some(e);
            return;
        }
        if let Err(e) = delete_credentials(&account) {
            self.message = Some(format!(
                "Account deleted, but its stored keys could not be removed: {e}"
            ));
        }
        if self.active == Some(id) {
            self.deactivate();
        }
    }

    // --- listing -------------------------------------------------------------------------------

    fn cancel_listing(&mut self) {
        if let Some(req_id) = self.listing.as_ref().and_then(|l| l.loading()) {
            self.core.send(Command::CancelRequest { req_id });
        }
    }

    fn navigate(&mut self, bucket: String, prefix: String) {
        self.cancel_listing();
        self.path_text = format!("{bucket}/{prefix}");
        let mut listing = PagedListing::new(bucket, prefix, self.config.settings.general.list_page_size);
        let req_id = self.req_id();
        if let Some(cmd) = listing.goto(0, req_id) {
            self.core.send(cmd);
        }
        self.listing = Some(listing);
        self.sync_table();
    }

    fn goto_page(&mut self, index: usize) {
        self.cancel_listing();
        let req_id = self.req_id();
        if let Some(cmd) = self.listing.as_mut().and_then(|l| l.goto(index, req_id)) {
            self.core.send(cmd);
        }
        self.sync_table();
    }

    fn refresh_listing(&mut self) {
        self.cancel_listing();
        let req_id = self.req_id();
        if let Some(cmd) = self.listing.as_mut().and_then(|l| l.refresh(req_id)) {
            self.core.send(cmd);
        }
        self.sync_table();
    }

    fn sync_table(&mut self) {
        match &self.listing {
            Some(l) => self.table.set_page(&l.prefix, l.page()),
            None => self.table.set_page("", None),
        }
    }

    fn open(&mut self, row: RowKind) {
        let Some(bucket) = self.listing.as_ref().map(|l| l.bucket.clone()) else {
            return;
        };
        match row {
            RowKind::Parent => self.go_up(),
            RowKind::Folder(prefix) => self.navigate(bucket, prefix),
            RowKind::File(_) => {}
        }
    }

    fn go_up(&mut self) {
        if let Some(l) = &self.listing
            && !l.prefix.is_empty()
        {
            let (bucket, parent) = (l.bucket.clone(), parent_prefix(&l.prefix).to_owned());
            self.navigate(bucket, parent);
        }
    }

    // --- events --------------------------------------------------------------------------------

    fn drain_events(&mut self) {
        while let Some(event) = self.core.try_recv() {
            match event {
                Event::AccountReady { account_id } if self.active == Some(account_id) => {
                    self.status = AccountStatus::Ready;
                    self.refresh_buckets();
                }
                Event::NeedMasterPassword {
                    account_id,
                    wrong_password,
                } if self.active == Some(account_id) => {
                    self.status = AccountStatus::Locked;
                    let name = self.active_account().map(|a| a.name.clone()).unwrap_or_default();
                    self.dialogs.unlock = Some(Unlock::new(account_id, name, wrong_password));
                }
                Event::AccountError { account_id, message } if self.active == Some(account_id) => {
                    self.status = AccountStatus::Failed(message);
                }
                Event::Buckets { account_id, result } if self.active == Some(account_id) => {
                    self.buckets_loading = false;
                    match result {
                        Ok(buckets) => self.buckets = buckets,
                        Err(e) => self.buckets_error = Some(e),
                    }
                }
                Event::Page { req_id, result } => {
                    if self.listing.as_mut().is_some_and(|l| l.on_page(req_id, result)) {
                        self.sync_table();
                    }
                }
                Event::ConnectionTested { req_id, result } => {
                    if let Some(edit) = self.dialogs.edit.as_mut().filter(|e| e.test_req == Some(req_id)) {
                        edit.test_req = None;
                        edit.test_result = Some(result.map(|n| format!("OK — {n} bucket(s)")));
                    }
                }
                _ => {}
            }
        }
    }

    // --- input ---------------------------------------------------------------------------------

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialogs.any_open() {
            return;
        }
        let consume = |s: KeyboardShortcut| ctx.input_mut(|i| i.consume_shortcut(&s));
        if consume(shortcut(Modifiers::COMMAND, Key::Q)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if consume(shortcut(CMD_ALT, Key::N)) {
            self.dialogs.edit = Some(EditAccount::new(None, self.backend_available));
        }
        if consume(shortcut(CMD_ALT, Key::M)) {
            self.dialogs.manage = Some(ManageAccounts::default());
        }
        for (i, key) in ACCOUNT_KEYS.into_iter().enumerate() {
            if consume(shortcut(CMD_ALT, key))
                && let Some(id) = self.config.accounts.get(i).map(|a| a.id)
            {
                self.activate(id);
            }
        }
        if consume(shortcut(Modifiers::NONE, Key::F5)) {
            self.refresh_buckets();
            self.refresh_listing();
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if consume(shortcut(Modifiers::COMMAND, Key::A)) {
            self.table.select_all();
        }
        if consume(shortcut(Modifiers::NONE, Key::Enter))
            && let Some(row) = self.table.focused()
        {
            self.open(row);
        }
        if consume(shortcut(Modifiers::NONE, Key::Backspace)) {
            self.go_up();
        }
    }

    // --- views ---------------------------------------------------------------------------------

    fn menus(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("Accounts", |ui| {
                let accounts: Vec<(Uuid, String)> =
                    self.config.accounts.iter().map(|a| (a.id, a.name.clone())).collect();
                for (i, (id, name)) in accounts.into_iter().enumerate() {
                    let mut button = egui::Button::new(name).selected(self.active == Some(id));
                    if let Some(&key) = ACCOUNT_KEYS.get(i) {
                        button = button.shortcut_text(ui.ctx().format_shortcut(&shortcut(CMD_ALT, key)));
                    }
                    if ui.add(button).clicked() {
                        self.activate(id);
                    }
                }
                if !self.config.accounts.is_empty() {
                    ui.separator();
                }
                let fmt = |s| ui.ctx().format_shortcut(&s);
                let (add, manage, exit) = (
                    fmt(shortcut(CMD_ALT, Key::N)),
                    fmt(shortcut(CMD_ALT, Key::M)),
                    fmt(shortcut(Modifiers::COMMAND, Key::Q)),
                );
                if ui
                    .add(egui::Button::new("Add new account…").shortcut_text(add))
                    .clicked()
                {
                    self.dialogs.edit = Some(EditAccount::new(None, self.backend_available));
                }
                if ui
                    .add(egui::Button::new("Manage accounts…").shortcut_text(manage))
                    .clicked()
                {
                    self.dialogs.manage = Some(ManageAccounts::default());
                }
                ui.separator();
                if ui.add(egui::Button::new("Exit").shortcut_text(exit)).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Buckets", |ui| {
                let enabled = matches!(self.status, AccountStatus::Ready);
                if ui
                    .add_enabled(enabled, egui::Button::new("Refresh buckets list").shortcut_text("F5"))
                    .clicked()
                {
                    self.refresh_buckets();
                }
            });
            ui.menu_button("Help", |ui| {
                ui.label(format!("s3ops {}", env!("CARGO_PKG_VERSION")));
            });
        });
    }

    fn bucket_tree(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Buckets");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let enabled = matches!(self.status, AccountStatus::Ready);
                if ui
                    .add_enabled(enabled, egui::Button::new("⟳"))
                    .on_hover_text("Refresh (F5)")
                    .clicked()
                {
                    self.refresh_buckets();
                }
                if self.buckets_loading {
                    ui.spinner();
                }
            });
        });
        ui.separator();
        match &self.status {
            AccountStatus::None => {
                ui.label("No account selected.");
                if ui.link("Add new account…").clicked() {
                    self.dialogs.edit = Some(EditAccount::new(None, self.backend_available));
                }
                return;
            }
            AccountStatus::Connecting => {
                ui.spinner();
                return;
            }
            AccountStatus::Locked => {
                ui.label("Account is locked.");
                if ui.link("Unlock…").clicked()
                    && let Some(id) = self.active
                {
                    self.activate(id);
                }
                return;
            }
            AccountStatus::Failed(e) => {
                ui.label(RichText::new(e).color(ERROR));
                return;
            }
            AccountStatus::Ready => {}
        }
        if let Some(e) = &self.buckets_error {
            ui.label(RichText::new(e).color(ERROR));
        }
        let current = self.listing.as_ref().map(|l| l.bucket.clone());
        let mut clicked = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for b in &self.buckets {
                let selected = current.as_deref() == Some(b.name.as_str());
                if ui.selectable_label(selected, format!("🗄 {}", b.name)).clicked() {
                    clicked = Some(b.name.clone());
                }
            }
        });
        if let Some(bucket) = clicked {
            self.navigate(bucket, String::new());
        }
    }

    fn file_pane(&mut self, ui: &mut egui::Ui) {
        // Path bar.
        ui.horizontal(|ui| {
            ui.label("Path:");
            let response = ui.add(
                TextEdit::singleline(&mut self.path_text)
                    .hint_text("bucket/prefix/")
                    .desired_width(f32::INFINITY),
            );
            if response.lost_focus() {
                if ui.input(|i| i.key_pressed(Key::Enter)) {
                    if let Some((bucket, prefix)) = parse_location(&self.path_text) {
                        self.navigate(bucket, prefix);
                    }
                } else if let Some(l) = &self.listing {
                    self.path_text = format!("{}/{}", l.bucket, l.prefix);
                }
            }
        });
        ui.separator();

        egui::Panel::bottom("file_footer").show(ui, |ui| {
            let mut goto = None;
            let mut refresh = false;
            if let Some(l) = &self.listing {
                ui.horizontal(|ui| {
                    if ui.add_enabled(l.has_prev(), egui::Button::new("◀ Prev")).clicked() {
                        goto = Some(l.current() - 1);
                    }
                    ui.label(format!("Page {}", l.current() + 1));
                    if ui.add_enabled(l.has_next(), egui::Button::new("Next ▶")).clicked() {
                        goto = Some(l.current() + 1);
                    }
                    if let Some((a, b)) = l.item_range() {
                        ui.label(format!("Items {a}–{b}"));
                    }
                    if l.has_next() {
                        ui.label(RichText::new("more available").italics());
                    }
                    if l.loading().is_some() {
                        ui.spinner();
                        ui.label("Loading…");
                    }
                });
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(self.listing.is_some(), egui::Button::new("⟳ Refresh"))
                    .clicked()
                {
                    refresh = true;
                }
                ui.separator();
                if let Some(e) = self.listing.as_ref().and_then(|l| l.error()) {
                    ui.label(RichText::new(e).color(ERROR));
                } else if self.listing.is_some() {
                    ui.label(self.table.summary());
                }
            });
            if let Some(index) = goto {
                self.goto_page(index);
            }
            if refresh {
                self.refresh_listing();
            }
        });

        egui::CentralPanel::default().show(ui, |ui| {
            if self.listing.is_none() {
                ui.centered_and_justified(|ui| ui.label("Select a bucket."));
                return;
            }
            if let Some(row) = self.table.ui(ui) {
                self.open(row);
            }
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            match (&self.status, self.active_account()) {
                (AccountStatus::None, _) | (_, None) => ui.label("No account"),
                (AccountStatus::Connecting, Some(a)) => ui.label(format!("{} — connecting…", a.name)),
                (AccountStatus::Locked, Some(a)) => ui.label(format!("{} — locked", a.name)),
                (AccountStatus::Ready, Some(a)) => ui.label(&a.name),
                (AccountStatus::Failed(_), Some(a)) => {
                    ui.label(RichText::new(format!("{} — error", a.name)).color(ERROR))
                }
            };
            if let Some(m) = &self.message {
                ui.separator();
                ui.label(RichText::new(m).color(ERROR));
                if ui.small_button("✕").clicked() {
                    self.message = None;
                }
            }
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if let Some(manage) = self.dialogs.manage.as_mut() {
            match manage.ui(ctx, &self.config) {
                Some(ManageAction::Add) => self.dialogs.edit = Some(EditAccount::new(None, self.backend_available)),
                Some(ManageAction::Edit(id)) => {
                    let original = self.config.account(id).cloned();
                    self.dialogs.edit = Some(EditAccount::new(original, self.backend_available));
                }
                Some(ManageAction::Delete(id)) => {
                    if let Some(a) = self.config.account(id) {
                        self.dialogs.delete = Some(ConfirmDelete {
                            account_id: id,
                            account_name: a.name.clone(),
                        });
                    }
                }
                Some(ManageAction::Close) => self.dialogs.manage = None,
                None => {}
            }
        }
        if let Some(edit) = self.dialogs.edit.as_mut() {
            match edit.ui(ctx, self.backend_available) {
                Some(EditAction::Save) => self.save_edit(),
                Some(EditAction::Test) => self.test_connection(),
                Some(EditAction::Cancel) => self.dialogs.edit = None,
                None => {}
            }
        }
        if let Some(delete) = &self.dialogs.delete {
            match delete.ui(ctx) {
                Some(true) => {
                    let id = delete.account_id;
                    self.dialogs.delete = None;
                    self.delete_account(id);
                }
                Some(false) => self.dialogs.delete = None,
                None => {}
            }
        }
        if let Some(unlock) = self.dialogs.unlock.as_mut() {
            match unlock.ui(ctx) {
                Some(UnlockAction::Submit(password)) => {
                    let account_id = unlock.account_id;
                    self.dialogs.unlock = None;
                    self.status = AccountStatus::Connecting;
                    self.core.send(Command::Unlock {
                        account_id,
                        password: SecretString::new(password.to_string()),
                    });
                }
                Some(UnlockAction::Cancel) => {
                    self.dialogs.unlock = None;
                    self.deactivate();
                }
                None => {}
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain_events();
        self.shortcuts(&ctx);

        egui::Panel::top("menu_bar").show(ui, |ui| self.menus(ui));
        egui::Panel::bottom("status_bar").show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("bucket_tree")
            .resizable(true)
            .default_size(240.0)
            .min_size(160.0)
            .show(ui, |ui| self.bucket_tree(ui));
        egui::CentralPanel::default().show(ui, |ui| self.file_pane(ui));

        self.dialogs(&ctx);
    }
}
