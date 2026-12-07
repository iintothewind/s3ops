//! Main window (docs/requirements.md §5): menu bar, bucket tree, path bar, file table, pager.

use eframe::egui::{self, Align, Color32, Key, KeyboardShortcut, Layout, Modifiers, RichText, TextEdit};
use s3ops_core::config::{Account, Bookmark, Config, ConfigStore};
use s3ops_core::events::{Command, Event, ReqId};
use s3ops_core::format::{human_size, local_time};
use s3ops_core::platform::secret_backend_available;
use s3ops_core::redact::SecretString;
use s3ops_core::s3::{BucketInfo, ObjectHead, UrlInfo, parent_prefix, parse_location};
use s3ops_core::secrets::{StorageMode, delete_credentials, store_credentials};
use s3ops_core::service::CoreHandle;
use s3ops_core::transfer::{LogLevel, TaskKind, TaskState};
use std::collections::VecDeque;
use std::path::PathBuf;
use uuid::Uuid;

use crate::bookmarks::{BookmarksAction, BookmarksDialog};
use crate::dialogs::{
    BucketPropsDialog, ConfirmDelete, EditAccount, EditAction, ManageAccounts, ManageAction, Unlock, UnlockAction,
    WebUrlRow, WebUrlsAction, WebUrlsDialog, url_access_label,
};
use crate::file_table::{FileTable, RowKind};
use crate::listing::PagedListing;
use crate::options::{ConflictDialog, OptionsAction, OptionsDialog};
use crate::tasks::Tasks;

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
    bucket_props: Option<BucketPropsDialog>,
    web_urls: Option<WebUrlsDialog>,
    options: Option<OptionsDialog>,
    conflict: Option<ConflictDialog>,
    bookmarks: Option<BookmarksDialog>,
}

impl Dialogs {
    fn any_open(&self) -> bool {
        self.manage.is_some()
            || self.edit.is_some()
            || self.unlock.is_some()
            || self.delete.is_some()
            || self.bucket_props.is_some()
            || self.web_urls.is_some()
            || self.options.is_some()
            || self.conflict.is_some()
            || self.bookmarks.is_some()
    }
}

/// Search box state (FIL-4): mode A filters the page, mode B searches recursively.
#[derive(Default)]
struct Search {
    text: String,
    recursive: bool,
    focus: bool,
    /// Recursive results replace the page while `Some`.
    results: Option<SearchResults>,
}

struct SearchResults {
    req_id: ReqId,
    prefix: String,
    objects: Vec<s3ops_core::s3::ObjectInfo>,
    scanned: u64,
    running: bool,
    limit_reached: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DockTab {
    Tasks,
    Properties,
    Headers,
    EventLog,
}

/// Event log entries kept in memory (LOG-1); older ones are dropped.
const MAX_LOG_LINES: usize = 1000;

struct LogLine {
    time: String,
    level: LogLevel,
    message: String,
}

/// Bottom dock with object details of the single selected file (FIL-6), plus that file's web
/// URL and public status for the status bar (FIL-5).
struct Dock {
    tab: DockTab,
    key: Option<String>,
    req_id: Option<ReqId>,
    result: Option<Result<ObjectHead, String>>,
    url_req: Option<ReqId>,
    url: Option<Result<UrlInfo, String>>,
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
    search: Search,
    dock: Dock,
    tasks: Tasks,
    log: VecDeque<LogLine>,
    /// An upload into the listed folder finished; refresh once the upload queue drains.
    refresh_after_uploads: bool,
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
            search: Search::default(),
            dock: Dock {
                tab: DockTab::Tasks,
                key: None,
                req_id: None,
                result: None,
                url_req: None,
                url: None,
            },
            tasks: Tasks::default(),
            log: VecDeque::new(),
            refresh_after_uploads: false,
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
        self.end_search();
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
        self.end_search();
        self.path_text = format!("{bucket}/{prefix}");
        let mut listing = PagedListing::new(bucket, prefix, self.config.settings.general.list_page_size);
        let req_id = self.req_id();
        if let Some(cmd) = listing.goto(0, req_id) {
            self.core.send(cmd);
        }
        self.listing = Some(listing);
        self.sync_table();
    }

    // --- bookmarks (FIL-8) ---------------------------------------------------------------------

    fn bookmarks(&self) -> &[Bookmark] {
        self.active_account().map_or(&[], |a| a.bookmarks.as_slice())
    }

    fn current_bookmarked(&self) -> bool {
        match (self.active_account(), &self.listing) {
            (Some(a), Some(l)) => a.is_bookmarked(&l.bucket, &l.prefix),
            _ => false,
        }
    }

    /// Bookmarks the listed folder, or removes its bookmark; saved immediately.
    fn toggle_bookmark(&mut self) {
        let (Some(id), Some(l)) = (self.active, &self.listing) else {
            return;
        };
        let (bucket, prefix) = (l.bucket.clone(), l.prefix.clone());
        self.update_bookmarks(id, |a| {
            a.toggle_bookmark(&bucket, &prefix);
        });
    }

    /// Applies `change` to the account's bookmarks and saves; reverts if saving fails.
    fn update_bookmarks(&mut self, id: Uuid, change: impl FnOnce(&mut Account)) {
        let Some(account) = self.config.accounts.iter_mut().find(|a| a.id == id) else {
            return;
        };
        let before = account.bookmarks.clone();
        change(account);
        if let Err(e) = self.save_config() {
            if let Some(account) = self.config.accounts.iter_mut().find(|a| a.id == id) {
                account.bookmarks = before;
            }
            self.message = Some(format!("Could not save bookmarks: {e}"));
        }
    }

    fn open_bookmark(&mut self, bookmark: &Bookmark) {
        if matches!(self.status, AccountStatus::Ready) {
            self.navigate(bookmark.bucket.clone(), bookmark.prefix.clone());
        }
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
        match (&self.search.results, &self.listing) {
            (Some(r), _) => self.table.set_search_results(&r.prefix, &r.objects),
            (None, Some(l)) => self.table.set_page(&l.prefix, l.page()),
            (None, None) => self.table.set_page("", None),
        }
        let filter = if self.search.recursive {
            ""
        } else {
            self.search.text.as_str()
        };
        self.table.set_filter(filter);
    }

    // --- search (FIL-4) ------------------------------------------------------------------------

    fn start_search(&mut self) {
        let Some(l) = &self.listing else { return };
        let (bucket, prefix) = (l.bucket.clone(), l.prefix.clone());
        self.end_search();
        let req_id = self.req_id();
        self.core.send(Command::Search {
            req_id,
            bucket,
            prefix: prefix.clone(),
            pattern: self.search.text.clone(),
        });
        self.search.results = Some(SearchResults {
            req_id,
            prefix,
            objects: Vec::new(),
            scanned: 0,
            running: true,
            limit_reached: false,
            error: None,
        });
        self.sync_table();
    }

    fn cancel_search(&mut self) {
        if let Some(r) = self.search.results.as_mut().filter(|r| r.running) {
            r.running = false;
            self.core.send(Command::CancelRequest { req_id: r.req_id });
        }
    }

    /// Leaves search results and shows the page again.
    fn end_search(&mut self) {
        self.cancel_search();
        if self.search.results.take().is_some() {
            self.sync_table();
        }
    }

    // --- object details (FIL-6), bucket properties (BKT-2), web URLs (FIL-5) ------------------

    /// Loads HeadObject when the single selected file changes; cancels the previous request.
    fn sync_dock(&mut self) {
        let key = self.table.single_file().map(str::to_owned);
        if key == self.dock.key {
            return;
        }
        for req_id in [self.dock.req_id.take(), self.dock.url_req.take()]
            .into_iter()
            .flatten()
        {
            self.core.send(Command::CancelRequest { req_id });
        }
        self.dock.result = None;
        self.dock.url = None;
        self.dock.key = key.clone();
        if let (Some(key), Some(l)) = (key, &self.listing) {
            let bucket = l.bucket.clone();
            let req_id = self.req_id();
            self.dock.req_id = Some(req_id);
            self.core.send(Command::HeadObject {
                req_id,
                bucket: bucket.clone(),
                key: key.clone(),
            });
            let req_id = self.req_id();
            self.dock.url_req = Some(req_id);
            self.core.send(Command::WebUrls {
                req_id,
                bucket,
                keys: vec![key],
            });
        }
    }

    fn open_bucket_props(&mut self) {
        let Some(bucket) = self.listing.as_ref().map(|l| l.bucket.clone()) else {
            self.message = Some("Select a bucket first.".into());
            return;
        };
        let created = self.buckets.iter().find(|b| b.name == bucket).and_then(|b| b.created);
        let req_id = self.req_id();
        self.core.send(Command::BucketProps {
            req_id,
            bucket: bucket.clone(),
        });
        self.dialogs.bucket_props = Some(BucketPropsDialog {
            req_id,
            bucket,
            created,
            result: None,
        });
    }

    fn open_web_urls(&mut self) {
        let keys = self.table.selected_files();
        let Some(bucket) = self
            .listing
            .as_ref()
            .map(|l| l.bucket.clone())
            .filter(|_| !keys.is_empty())
        else {
            self.message = Some("Select one or more files first.".into());
            return;
        };
        let req_id = self.req_id();
        let count = keys.len();
        self.core.send(Command::WebUrls {
            req_id,
            bucket: bucket.clone(),
            keys,
        });
        self.dialogs.web_urls = Some(WebUrlsDialog {
            req_id,
            bucket,
            count,
            rows: None,
            expires_s: self.config.settings.general.presign_expiry_s,
        });
    }

    /// Queues `paths` (files or folders) for upload into the listed folder (FIL-2).
    fn enqueue_uploads(&mut self, paths: Vec<PathBuf>) {
        let Some(l) = &self.listing else {
            self.message = Some("Open a bucket folder to upload into.".into());
            return;
        };
        if paths.is_empty() {
            return;
        }
        self.core.send(Command::EnqueueUploads {
            bucket: l.bucket.clone(),
            prefix: l.prefix.clone(),
            paths,
        });
        self.dock.tab = DockTab::Tasks;
    }

    /// Downloads the selected files and folders into a chosen directory, keeping their paths
    /// below the listed folder (FIL-3).
    fn download_selection(&mut self) {
        let Some(l) = &self.listing else { return };
        let (files, prefixes) = self.table.selected_items();
        if files.is_empty() && prefixes.is_empty() {
            self.message = Some("Select files or folders to download.".into());
            return;
        }
        let mut dialog = rfd::FileDialog::new().set_title("Download to folder");
        if let Some(dir) = self.config.settings.download.effective_dir() {
            dialog = dialog.set_directory(dir);
        }
        let Some(target_dir) = dialog.pick_folder() else { return };
        self.core.send(Command::EnqueueDownloads {
            bucket: l.bucket.clone(),
            root: l.prefix.clone(),
            files,
            prefixes,
            target_dir,
        });
        self.dock.tab = DockTab::Tasks;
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
                    if self.listing.as_mut().is_some_and(|l| l.on_page(req_id, result)) && self.search.results.is_none()
                    {
                        self.sync_table();
                    }
                }
                Event::Search { req_id, result } => {
                    let Some(r) = self.search.results.as_mut().filter(|r| r.req_id == req_id) else {
                        continue;
                    };
                    match result {
                        Ok(chunk) => {
                            r.objects.extend(chunk.matches);
                            r.scanned = chunk.scanned;
                            r.running = !chunk.done;
                            r.limit_reached = chunk.limit_reached;
                        }
                        Err(e) => {
                            r.running = false;
                            r.error = Some(e);
                        }
                    }
                    self.sync_table();
                }
                Event::BucketProps { req_id, result } => {
                    if let Some(d) = self.dialogs.bucket_props.as_mut().filter(|d| d.req_id == req_id) {
                        d.result = Some(result);
                    }
                }
                Event::ObjectHead { req_id, result } => {
                    if self.dock.req_id == Some(req_id) {
                        self.dock.req_id = None;
                        self.dock.result = Some(result);
                    }
                }
                Event::WebUrls { req_id, result } if self.dock.url_req == Some(req_id) => {
                    self.dock.url_req = None;
                    let first =
                        result.and_then(|urls| urls.into_iter().next().ok_or_else(|| "no URL returned".to_owned()));
                    self.dock.url = Some(first);
                }
                Event::WebUrls { req_id, result } => {
                    if let Some(d) = self.dialogs.web_urls.as_mut().filter(|d| d.req_id == req_id) {
                        d.rows = Some(result.map(|urls| {
                            urls.into_iter()
                                .map(|info| WebUrlRow {
                                    info,
                                    presign_req: None,
                                    presigned: None,
                                })
                                .collect()
                        }));
                    }
                }
                Event::Presigned { req_id, result } => {
                    if let Some(Some(Ok(rows))) = self.dialogs.web_urls.as_mut().map(|d| &mut d.rows)
                        && let Some(row) = rows.iter_mut().find(|r| r.presign_req == Some(req_id))
                    {
                        row.presign_req = None;
                        row.presigned = Some(result);
                    }
                }
                Event::TaskAdded(info) => self.tasks.added(info),
                Event::TaskUpdated(info) => self.tasks.updated(info),
                Event::ConflictPrompt { prompt_id, kind, path } => {
                    self.dialogs.conflict = Some(ConflictDialog {
                        prompt_id,
                        kind,
                        path,
                        apply_all: false,
                    });
                }
                Event::TaskProgress { id, bytes_done, speed } => self.tasks.progress(id, bytes_done, speed),
                Event::TaskState { id, state, error } => {
                    let listed = self.listing.as_ref().map(|l| (l.bucket.clone(), l.prefix.clone()));
                    if let Some(row) = self.tasks.state(id, state, error)
                        && state == TaskState::Completed
                        && row.info.kind == TaskKind::Upload
                        && listed.is_some_and(|(b, p)| row.info.bucket == b && row.info.key.starts_with(&p))
                    {
                        self.refresh_after_uploads = true;
                    }
                }
                Event::TasksRemoved(ids) => self.tasks.removed(&ids),
                Event::Log { level, message } => {
                    let secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    if self.log.len() == MAX_LOG_LINES {
                        self.log.pop_front();
                    }
                    self.log.push_back(LogLine {
                        time: local_time(secs),
                        level,
                        message,
                    });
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
        if consume(shortcut(Modifiers::COMMAND, Key::P)) {
            self.open_bucket_props();
        }
        if consume(shortcut(Modifiers::COMMAND, Key::U)) {
            self.open_web_urls();
        }
        if consume(shortcut(Modifiers::COMMAND, Key::F)) {
            self.search.focus = true;
        }
        if consume(shortcut(Modifiers::COMMAND, Key::D)) {
            self.toggle_bookmark();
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
                let props = ui.ctx().format_shortcut(&shortcut(Modifiers::COMMAND, Key::P));
                if ui
                    .add_enabled(
                        self.listing.is_some(),
                        egui::Button::new("Properties…").shortcut_text(props),
                    )
                    .clicked()
                {
                    self.open_bucket_props();
                }
            });
            ui.menu_button("Files", |ui| {
                let fmt = |s| ui.ctx().format_shortcut(&s);
                let (urls, find) = (
                    fmt(shortcut(Modifiers::COMMAND, Key::U)),
                    fmt(shortcut(Modifiers::COMMAND, Key::F)),
                );
                let has_files = !self.table.selected_files().is_empty();
                if ui
                    .add_enabled(self.table.has_selection(), egui::Button::new("Download…"))
                    .clicked()
                {
                    self.download_selection();
                }
                if ui
                    .add_enabled(has_files, egui::Button::new("Generate Web URLs…").shortcut_text(urls))
                    .clicked()
                {
                    self.open_web_urls();
                }
                if ui
                    .add_enabled(self.listing.is_some(), egui::Button::new("Search…").shortcut_text(find))
                    .clicked()
                {
                    self.search.focus = true;
                }
            });
            ui.menu_button("Bookmarks", |ui| {
                let toggle = ui.ctx().format_shortcut(&shortcut(Modifiers::COMMAND, Key::D));
                let label = if self.current_bookmarked() {
                    "Remove bookmark"
                } else {
                    "Bookmark this folder"
                };
                if ui
                    .add_enabled(self.listing.is_some(), egui::Button::new(label).shortcut_text(toggle))
                    .clicked()
                {
                    self.toggle_bookmark();
                }
                if ui
                    .add_enabled(self.active.is_some(), egui::Button::new("Manage bookmarks…"))
                    .clicked()
                    && let Some(a) = self.active_account()
                {
                    self.dialogs.bookmarks = Some(BookmarksDialog::new(a.name.clone(), &a.bookmarks));
                }
                let bookmarks = self.bookmarks().to_vec();
                if !bookmarks.is_empty() {
                    ui.separator();
                }
                let ready = matches!(self.status, AccountStatus::Ready);
                for b in &bookmarks {
                    if ui
                        .add_enabled(ready, egui::Button::new(format!("★ {}", b.name)))
                        .on_hover_text(b.location())
                        .clicked()
                    {
                        self.open_bookmark(b);
                    }
                }
            });
            ui.menu_button("Tools", |ui| {
                if ui.button("Options…").clicked() {
                    self.dialogs.options = Some(OptionsDialog::new(&self.config.settings));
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
        let bookmarks = self.bookmarks().to_vec();
        if !bookmarks.is_empty() {
            let here = self.listing.as_ref().map(|l| (l.bucket.clone(), l.prefix.clone()));
            let mut open = None;
            egui::CollapsingHeader::new("Bookmarks")
                .default_open(true)
                .show(ui, |ui| {
                    for b in &bookmarks {
                        let selected = here.as_ref().is_some_and(|(bk, p)| *bk == b.bucket && *p == b.prefix);
                        if ui
                            .selectable_label(selected, format!("★ {}", b.name))
                            .on_hover_text(b.location())
                            .clicked()
                        {
                            open = Some(b.clone());
                        }
                    }
                });
            ui.separator();
            if let Some(b) = open {
                self.open_bookmark(&b);
            }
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
        let bookmarked = self.current_bookmarked();
        let mut toggle = false;
        ui.horizontal(|ui| {
            ui.label("Path:");
            let star = ui.ctx().format_shortcut(&shortcut(Modifiers::COMMAND, Key::D));
            let (icon, tip) = if bookmarked {
                ("★", format!("Remove bookmark ({star})"))
            } else {
                ("☆", format!("Bookmark this folder ({star})"))
            };
            let response = ui
                .with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(self.listing.is_some(), egui::Button::new(icon))
                        .on_hover_text(tip)
                        .clicked()
                    {
                        toggle = true;
                    }
                    ui.add(
                        TextEdit::singleline(&mut self.path_text)
                            .hint_text("bucket/prefix/")
                            .desired_width(f32::INFINITY),
                    )
                })
                .inner;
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
        if toggle {
            self.toggle_bookmark();
        }
        if self.listing.is_some() {
            self.search_bar(ui);
        }
        ui.separator();

        egui::Panel::bottom("file_footer").show(ui, |ui| {
            let mut goto = None;
            let mut refresh = false;
            let mut download = false;
            if let Some(r) = &self.search.results {
                ui.horizontal(|ui| {
                    if r.running {
                        ui.spinner();
                    }
                    let (files, bytes) = self.table.totals();
                    ui.label(format!(
                        "{files} matches ({}), {} keys scanned",
                        human_size(bytes),
                        r.scanned
                    ));
                    if r.limit_reached {
                        ui.label(RichText::new("Result limit reached — refine the pattern").color(ERROR));
                    }
                    if let Some(e) = &r.error {
                        ui.label(RichText::new(e).color(ERROR));
                    }
                });
            } else if let Some(l) = &self.listing {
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
            let mut picked = None;
            ui.horizontal(|ui| {
                ui.add_enabled_ui(self.listing.is_some(), |ui| {
                    ui.menu_button("⬆ Upload ▾", |ui| {
                        if ui.button("Files…").clicked() {
                            picked = rfd::FileDialog::new().set_title("Upload files").pick_files();
                        }
                        if ui.button("Folder…").clicked() {
                            picked = rfd::FileDialog::new().set_title("Upload folder").pick_folders();
                        }
                    });
                });
                if ui
                    .add_enabled(self.table.has_selection(), egui::Button::new("⬇ Download"))
                    .clicked()
                {
                    download = true;
                }
                if ui
                    .add_enabled(self.listing.is_some(), egui::Button::new("⟳ Refresh"))
                    .clicked()
                {
                    refresh = true;
                }
                ui.separator();
                if self.search.results.is_some() {
                } else if let Some(e) = self.listing.as_ref().and_then(|l| l.error()) {
                    ui.label(RichText::new(e).color(ERROR));
                } else if self.listing.is_some() {
                    ui.label(self.table.summary());
                }
            });
            if let Some(index) = goto {
                self.goto_page(index);
            }
            if download {
                self.download_selection();
            }
            if refresh {
                self.refresh_listing();
            }
            if let Some(paths) = picked {
                self.enqueue_uploads(paths);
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

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Search:");
            let hint = if self.search.recursive {
                "*.mp4, name, or path/with/slash — Enter to search"
            } else {
                "filter this page"
            };
            let response = ui.add(
                TextEdit::singleline(&mut self.search.text)
                    .hint_text(hint)
                    .desired_width(320.0),
            );
            if std::mem::take(&mut self.search.focus) {
                response.request_focus();
            }
            let mut changed = response.changed();
            changed |= ui
                .radio_value(&mut self.search.recursive, false, "Filter page")
                .on_hover_text("Instant, case-insensitive; current page only")
                .changed();
            changed |= ui
                .radio_value(&mut self.search.recursive, true, "Recursive")
                .on_hover_text("Lists every key below the current folder")
                .changed();
            let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if self.search.recursive {
                let running = self.search.results.as_ref().is_some_and(|r| r.running);
                if (ui.add_enabled(!running, egui::Button::new("Search")).clicked() || enter)
                    && !self.search.text.trim().is_empty()
                {
                    self.start_search();
                }
                if running && ui.button("Cancel").clicked() {
                    self.cancel_search();
                }
            }
            if self.search.results.is_some() && ui.button("✕ Close results").clicked() {
                self.end_search();
            }
            if changed && self.search.results.is_none() {
                self.sync_table();
            }
        });
    }

    /// Drag-and-drop from the OS file manager uploads into the listed folder (FIL-2).
    fn file_drops(&mut self, ctx: &egui::Context) {
        if self.dialogs.any_open() {
            return;
        }
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering && let Some(l) = &self.listing {
            let text = format!("Drop to upload into {}/{}", l.bucket, l.prefix);
            egui::Area::new(egui::Id::unique("drop_overlay"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| ui.heading(text));
                });
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if !dropped.is_empty() {
            self.enqueue_uploads(dropped);
        }
    }

    fn event_log(&mut self, ui: &mut egui::Ui) {
        if self.log.is_empty() {
            ui.weak("No events yet.");
            return;
        }
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in &self.log {
                    ui.horizontal(|ui| {
                        ui.monospace(&line.time);
                        let (text, color) = match line.level {
                            LogLevel::Info => ("INFO ", ui.visuals().text_color()),
                            LogLevel::Warn => ("WARN ", Color32::from_rgb(200, 140, 20)),
                            LogLevel::Error => ("ERROR", ERROR),
                        };
                        ui.label(RichText::new(text).monospace().color(color));
                        ui.label(&line.message);
                    });
                }
            });
    }

    fn dock(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.dock.tab, DockTab::Tasks, "Tasks");
            ui.selectable_value(&mut self.dock.tab, DockTab::Properties, "Properties");
            ui.selectable_value(&mut self.dock.tab, DockTab::Headers, "Headers");
            ui.selectable_value(&mut self.dock.tab, DockTab::EventLog, "Event log");
        });
        ui.separator();
        match self.dock.tab {
            DockTab::Tasks => {
                for command in self.tasks.ui(ui) {
                    self.core.send(command);
                }
                return;
            }
            DockTab::EventLog => {
                self.event_log(ui);
                return;
            }
            DockTab::Properties | DockTab::Headers => {}
        }
        let Some(key) = self.dock.key.clone() else {
            ui.weak("Select a single file to see its details.");
            return;
        };
        let rows = match &self.dock.result {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => {
                ui.label(RichText::new(e).color(ERROR));
                return;
            }
            Some(Ok(head)) => match self.dock.tab {
                DockTab::Headers => head.headers.clone(),
                DockTab::Properties | DockTab::Tasks | DockTab::EventLog => head.properties(&key),
            },
        };
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            egui::Grid::new("dock_grid")
                .num_columns(2)
                .striped(true)
                .show(ui, |ui| {
                    for (name, value) in &rows {
                        ui.strong(name);
                        ui.label(RichText::new(value).monospace());
                        ui.end_row();
                    }
                });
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
            self.url_status(ui);
            if let Some(m) = &self.message {
                ui.separator();
                ui.label(RichText::new(m).color(ERROR));
                if ui.small_button("✕").clicked() {
                    self.message = None;
                }
            }
        });
    }

    /// Web URL and public status of the single selected file (FIL-5), loaded in the background.
    fn url_status(&self, ui: &mut egui::Ui) {
        if self.dock.key.is_none() {
            return;
        }
        ui.separator();
        match &self.dock.url {
            None => {
                ui.spinner();
                ui.weak("Loading web URL…");
            }
            Some(Err(e)) => {
                ui.label(RichText::new(format!("Web URL: {e}")).color(ERROR));
            }
            Some(Ok(info)) => {
                if ui.small_button("Copy").on_hover_text("Copy the web URL").clicked() {
                    ui.ctx().copy_text(info.url.clone());
                }
                url_access_label(ui, &info.status);
                ui.add(egui::Label::new(RichText::new(&info.url).monospace()).truncate())
                    .on_hover_text(&info.url);
            }
        }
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
        if let Some(props) = &self.dialogs.bucket_props
            && props.ui(ctx)
        {
            let req_id = props.req_id;
            self.dialogs.bucket_props = None;
            self.core.send(Command::CancelRequest { req_id });
        }
        if let Some(dialog) = self.dialogs.bookmarks.as_mut() {
            match dialog.ui(ctx) {
                Some(BookmarksAction::Save(bookmarks)) => {
                    self.dialogs.bookmarks = None;
                    if let Some(id) = self.active {
                        self.update_bookmarks(id, |a| a.bookmarks = bookmarks);
                    }
                }
                Some(BookmarksAction::Cancel) => self.dialogs.bookmarks = None,
                None => {}
            }
        }
        if let Some(options) = self.dialogs.options.as_mut() {
            match options.ui(ctx) {
                Some(OptionsAction::Save(settings)) => {
                    let previous = std::mem::replace(&mut self.config.settings, settings.clone());
                    match self.save_config() {
                        Ok(()) => {
                            self.dialogs.options = None;
                            self.core.send(Command::UpdateSettings(settings));
                        }
                        Err(e) => {
                            self.config.settings = previous;
                            if let Some(options) = self.dialogs.options.as_mut() {
                                options.save_error = Some(e);
                            }
                        }
                    }
                }
                Some(OptionsAction::Cancel) => self.dialogs.options = None,
                None => {}
            }
        }
        if let Some(conflict) = self.dialogs.conflict.as_mut()
            && let Some((choice, apply_all)) = conflict.ui(ctx)
        {
            let prompt_id = conflict.prompt_id;
            self.dialogs.conflict = None;
            self.core.send(Command::ResolveConflict {
                prompt_id,
                choice,
                apply_all,
            });
        }
        if let Some(urls) = self.dialogs.web_urls.as_mut() {
            match urls.ui(ctx) {
                Some(WebUrlsAction::Presign { index, key, expires_s }) => {
                    let bucket = urls.bucket.clone();
                    self.next_req += 1;
                    let req_id = self.next_req;
                    if let Some(Ok(rows)) = urls.rows.as_mut() {
                        rows[index].presign_req = Some(req_id);
                    }
                    self.core.send(Command::Presign {
                        req_id,
                        bucket,
                        key,
                        expires_s,
                    });
                }
                Some(WebUrlsAction::Close) => {
                    let req_id = urls.req_id;
                    self.dialogs.web_urls = None;
                    self.core.send(Command::CancelRequest { req_id });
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
        egui::Panel::bottom("dock")
            .resizable(true)
            .default_size(200.0)
            .min_size(160.0)
            .show(ui, |ui| self.dock(ui));
        egui::Panel::left("bucket_tree")
            .resizable(true)
            .default_size(240.0)
            .min_size(160.0)
            .show(ui, |ui| self.bucket_tree(ui));
        egui::CentralPanel::default().show(ui, |ui| self.file_pane(ui));

        self.sync_dock();
        self.dialogs(&ctx);
        self.file_drops(&ctx);
        if self.refresh_after_uploads && !self.tasks.uploads_pending() {
            self.refresh_after_uploads = false;
            if self.search.results.is_none() {
                self.refresh_listing();
            }
        }
    }
}
