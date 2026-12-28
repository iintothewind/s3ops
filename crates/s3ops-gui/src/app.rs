//! Main window (docs/requirements.md §5): menu bar, bucket tree, path bar, file table, pager.

use eframe::egui::{self, Align, Key, KeyboardShortcut, Layout, Modifiers, RichText, TextEdit};
use s3ops_core::config::{Account, AccountKind, Bookmark, Capabilities, Config, ConfigStore};
use s3ops_core::events::{Command, Event, ReqId};
use s3ops_core::format::{human_size, local_time};
use s3ops_core::platform::secret_backend_available;
use s3ops_core::redact::SecretString;
use s3ops_core::s3::{ObjectHead, UrlInfo};
use s3ops_core::secrets::{StorageMode, delete_secret, store_secret};
use s3ops_core::service::CoreHandle;
use s3ops_core::sftp;
use s3ops_core::storage::{BucketInfo, parent_prefix, parse_location};
use s3ops_core::transfer::{LogLevel, TaskKind, TaskState, copy_blocker};
use std::collections::VecDeque;
use std::path::PathBuf;
use uuid::Uuid;

use crate::bookmarks::{BookmarksAction, BookmarksDialog};
use crate::dialogs::{
    BucketPropsDialog, ConfirmDelete, DeletePrompt, EditAccount, EditAction, ManageAccounts, ManageAction, Unlock,
    UnlockAction, WebUrlRow, WebUrlsAction, WebUrlsDialog, NewFolderAction, NewFolderDialog, RenameAction,
    RenameDialog, HostKeyDialog, ImportAction, ImportSsh, url_access_label,
};
use crate::file_table::{FileTable, RowKind, TableEvent};
use crate::listing::PagedListing;
use crate::options::{ConflictDialog, OptionsAction, OptionsDialog};
use crate::tasks::{Tasks, affects_listing};
use crate::theme::{self, icons};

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
    delete_prompt: Option<DeletePrompt>,
    new_folder: Option<NewFolderDialog>,
    rename: Option<RenameDialog>,
    import: Option<ImportSsh>,
    host_key: Option<HostKeyDialog>,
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
            || self.delete_prompt.is_some()
            || self.new_folder.is_some()
            || self.rename.is_some()
            || self.import.is_some()
            || self.host_key.is_some()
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
    objects: Vec<s3ops_core::storage::ObjectInfo>,
    scanned: u64,
    running: bool,
    limit_reached: bool,
    error: Option<String>,
}

/// Copy/cut selection waiting to be pasted: `files`/`folders` are keys below `root`, all inside
/// one bucket. Filled by Copy or Cut; consumed per paste (a cut is cleared once queued).
#[derive(Clone)]
struct Clipboard {
    bucket: String,
    root: String,
    files: Vec<(String, u64)>,
    folders: Vec<String>,
    /// `true` = cut: pasting moves instead of copies.
    cut: bool,
}

/// Actions of the file table's right-click context menu.
#[derive(Clone, Copy, PartialEq)]
enum MenuAction {
    Download,
    NewFolder,
    Paste,
    Copy,
    Cut,
    Rename,
    Delete,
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
    /// The user's `~/.ssh`.
    ssh_dir: PathBuf,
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
    /// A write task touched the listed folder; refresh once all writes have drained.
    refresh_after_writes: bool,
    clipboard: Option<Clipboard>,
    /// Pointer position of the open context menu, or `None` when closed.
    context_at: Option<egui::Pos2>,
    message: Option<String>,
}

impl App {
    pub fn new(core: CoreHandle, store: ConfigStore, loaded: Result<Config, String>, ssh_dir: PathBuf) -> Self {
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
            ssh_dir,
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
            refresh_after_writes: false,
            clipboard: None,
            context_at: None,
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

    /// What the active account supports.
    fn can(&self) -> Capabilities {
        self.active_account()
            .map_or(AccountKind::AmazonS3, |a| a.kind)
            .capabilities()
    }

    fn edit_account(&mut self, original: Option<Account>) {
        let hosts = sftp::hosts(&self.ssh_dir);
        self.dialogs.edit = Some(EditAccount::new(original, self.backend_available, hosts));
    }

    /// Folder an SFTP account opens first.
    fn home(&self) -> Option<&str> {
        self.buckets.first().and_then(|b| b.home.as_deref())
    }

    fn import_accounts(&mut self, accounts: Vec<Account>) {
        let before = self.config.accounts.len();
        let first = accounts.first().map(|a| a.id);
        self.config.accounts.extend(accounts);
        if let Err(e) = self.save_config() {
            self.config.accounts.truncate(before);
            if let Some(dialog) = self.dialogs.import.as_mut() {
                dialog.error = Some(e);
            }
            return;
        }
        self.dialogs.import = None;
        if self.active.is_none()
            && let Some(id) = first
        {
            self.dialogs.manage = None;
            self.activate(id);
        }
    }

    // --- accounts ------------------------------------------------------------------------------

    /// Makes `id` active and remembers it across restarts (ACC-4).
    fn activate(&mut self, id: Uuid) {
        let Some(account) = self.config.account(id).cloned() else {
            return;
        };
        self.reset_view();
        // Keys on the clipboard mean nothing in another account.
        if self.active != Some(id) {
            self.clipboard = None;
        }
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
                Some("host") => "Host",
                Some("port") => "Port",
                Some("user") => "User name",
                Some("key_file") => "Private key",
                Some("host_alias") => "Host",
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

        let obsolete = match &outcome.secret {
            Some(creds) => {
                let mode = match &outcome.master_password {
                    Some(password) => StorageMode::Master { password },
                    None => StorageMode::Keyring,
                };
                match store_secret(&mut account, creds, mode) {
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
                let _ = delete_secret(&account);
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
        let secret = match edit.secret() {
            Ok(c) => c,
            Err(e) => {
                edit.test_result = Some(Err(e));
                return;
            }
        };
        if secret.is_none() && edit.original.is_none() {
            edit.test_result = Some(Err("Enter the password or keys first.".into()));
            return;
        }
        edit.test_req = Some(req_id);
        edit.test_result = None;
        self.core.send(Command::TestConnection {
            req_id,
            account: edit.account(),
            settings,
            secret,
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
        if let Err(e) = delete_secret(&account) {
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
        self.context_at = None;
        // The new listing is fetched fresh below; a deferred refresh for the old one is moot.
        self.refresh_after_writes = false;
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
        self.table.permissions = self.home().is_some();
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
            if self.can().web_urls {
                let req_id = self.req_id();
                self.dock.url_req = Some(req_id);
                self.core.send(Command::WebUrls {
                    req_id,
                    bucket,
                    keys: vec![key],
                });
            }
        }
    }

    fn open_bucket_props(&mut self) {
        if !self.can().bucket_props {
            return;
        }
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
        if !self.can().web_urls {
            return;
        }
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

    /// Fills the clipboard with the selection; `cut` makes pasting a move (DEL/CUT).
    fn copy_selection(&mut self, cut: bool) {
        if !cut && !self.can().server_copy {
            self.message = Some("SFTP cannot copy on the server; use Cut to move.".into());
            return;
        }
        let Some(l) = &self.listing else { return };
        let (files, folders) = self.table.selected_items();
        if files.is_empty() && folders.is_empty() {
            self.message = Some(if cut {
                "Select files or folders to cut.".into()
            } else {
                "Select files or folders to copy.".into()
            });
            return;
        }
        self.clipboard = Some(Clipboard {
            bucket: l.bucket.clone(),
            root: l.prefix.clone(),
            files,
            folders,
            cut,
        });
        self.context_at = None;
    }

    /// Queues a copy — or a move when the clipboard was filled by Cut — of everything on it into
    /// the listed folder. Refused with a status message across buckets or onto the source itself.
    fn paste(&mut self) {
        let Some(clip) = self.clipboard.clone() else { return };
        self.context_at = None;
        let Some(l) = &self.listing else { return };
        if clip.bucket != l.bucket {
            self.message = Some("Copy and move stay within one bucket.".into());
            return;
        }
        if let Some(why) = copy_blocker(&clip.bucket, &clip.root, &clip.folders, &l.bucket, &l.prefix) {
            self.message = Some(format!("Cannot paste here — {why}."));
            return;
        }
        if clip.files.is_empty() && clip.folders.is_empty() {
            return;
        }
        let as_move = clip.cut;
        self.core.send(Command::EnqueueCopies {
            bucket: l.bucket.clone(),
            root: clip.root,
            dest_prefix: l.prefix.clone(),
            files: clip.files,
            prefixes: clip.folders,
            as_move,
        });
        // A move has a single destination; once queued the sources are on their way out.
        if as_move {
            self.clipboard = None;
        }
        self.dock.tab = DockTab::Tasks;
    }

    /// Asks before queueing deletions of the selection (DEL-1); folder keys delete whole folders.
    fn ask_delete(&mut self) {
        let Some(l) = &self.listing else { return };
        let (files, folders) = self.table.selected_items();
        if files.is_empty() && folders.is_empty() {
            self.message = Some("Select files or folders to delete.".into());
            return;
        }
        // Display name of a key: the last segment, folder keys keeping their trailing `/`.
        let name_of = |key: &str| {
            let trimmed = key.trim_end_matches('/');
            format!(
                "{}{}",
                trimmed.rsplit('/').next().unwrap_or(trimmed),
                if key.ends_with('/') { "/" } else { "" }
            )
        };
        let mut keys = Vec::with_capacity(files.len() + folders.len());
        let mut names = Vec::with_capacity(keys.capacity());
        for (key, _) in &files {
            keys.push(key.clone());
            names.push(name_of(key));
        }
        for prefix in &folders {
            keys.push(prefix.clone());
            names.push(name_of(prefix));
        }
        self.dialogs.delete_prompt = Some(DeletePrompt {
            bucket: l.bucket.clone(),
            keys,
            names,
        });
        self.context_at = None;
    }

    /// Opens the New folder dialog for the listed folder.
    fn ask_new_folder(&mut self) {
        self.context_at = None;
        let Some(l) = &self.listing else { return };
        self.dialogs.new_folder = Some(NewFolderDialog::new(
            l.bucket.clone(),
            l.prefix.clone(),
            self.can().free_names,
        ));
    }

    /// Opens the Rename dialog for the single selected file or folder.
    fn ask_rename(&mut self) {
        self.context_at = None;
        let Some(sole) = self.table.sole_selection() else {
            self.message = Some("Select one file or folder to rename.".into());
            return;
        };
        let source = match sole {
            RowKind::Folder(prefix) => prefix,
            RowKind::File(key) => key,
            RowKind::Parent => return,
        };
        // Prefill with the display name: the last segment (folder keys keep no trailing slash).
        let trimmed = source.trim_end_matches('/');
        let name = trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned();
        self.dialogs.rename = Some(RenameDialog::new(
            self.listing.as_ref().map(|l| l.bucket.clone()).unwrap_or_default(),
            source,
            name,
            self.can().free_names,
        ));
    }

    /// Right-click menu over the file table (DEL/CUT/PASTE), open at `context_at`.
    fn context_menu(&mut self, ctx: &egui::Context) {
        let Some(pos) = self.context_at else { return };
        let has_sel = self.table.has_selection();
        let sole_sel = self.table.sole_selection().is_some();
        let can_copy = self.can().server_copy;
        let listing_bucket = self.listing.as_ref().map(|l| l.bucket.clone());
        let paste_enabled = match (&self.clipboard, &listing_bucket) {
            (Some(c), Some(b)) => c.bucket == *b,
            _ => false,
        };
        let paste_tip = match &self.clipboard {
            None => "Nothing copied yet.".to_owned(),
            Some(_) if paste_enabled => ctx.format_shortcut(&shortcut(Modifiers::COMMAND, Key::V)),
            Some(_) => "Copy and move stay within one bucket.".to_owned(),
        };
        let mut action = None;
        egui::Area::new(egui::Id::unique("file_context_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    let listing_open = listing_bucket.is_some();
                    if ui
                        .add_enabled(has_sel, egui::Button::new(format!("{} Download…", icons::DOWNLOAD_SIMPLE)))
                        .on_hover_text("Download the selected files and folders to a folder you choose")
                        .clicked()
                    {
                        action = Some(MenuAction::Download);
                    }
                    if ui
                        .add_enabled(listing_open, egui::Button::new(format!("{} New folder…", icons::FOLDER_PLUS)))
                        .on_hover_text("Create a folder here; a/b/c creates nested folders")
                        .clicked()
                    {
                        action = Some(MenuAction::NewFolder);
                    }
                    ui.separator();
                    if ui
                        .add_enabled(paste_enabled, egui::Button::new(format!("{} Paste", icons::CLIPBOARD)))
                        .on_hover_text(paste_tip)
                        .clicked()
                    {
                        action = Some(MenuAction::Paste);
                    }
                    ui.separator();
                    let copy_tip = ctx.format_shortcut(&shortcut(Modifiers::COMMAND, Key::C));
                    if can_copy && ui
                        .add_enabled(has_sel, egui::Button::new(format!("{} Copy", icons::COPY)))
                        .on_hover_text(copy_tip)
                        .clicked()
                    {
                        action = Some(MenuAction::Copy);
                    }
                    let cut_tip = ctx.format_shortcut(&shortcut(Modifiers::COMMAND, Key::X));
                    if ui
                        .add_enabled(has_sel, egui::Button::new(format!("{} Cut", icons::SCISSORS)))
                        .on_hover_text(cut_tip)
                        .clicked()
                    {
                        action = Some(MenuAction::Cut);
                    }
                    let rename_tip = ctx.format_shortcut(&shortcut(Modifiers::NONE, Key::F2));
                    if ui
                        .add_enabled(sole_sel, egui::Button::new(format!("{} Rename…", icons::PENCIL)))
                        .on_hover_text(&rename_tip)
                        .clicked()
                    {
                        action = Some(MenuAction::Rename);
                    }
                    let delete_tip = ctx.format_shortcut(&shortcut(Modifiers::NONE, Key::Delete));
                    if ui
                        .add_enabled(has_sel, egui::Button::new(format!("{} Delete…", icons::TRASH)))
                        .on_hover_text(delete_tip)
                        .clicked()
                    {
                        action = Some(MenuAction::Delete);
                    }
                });
            });
        match action {
            Some(MenuAction::Download) => {
                self.context_at = None;
                self.download_selection();
            }
            // These clear `context_at` themselves.
            Some(MenuAction::NewFolder) => self.ask_new_folder(),
            Some(MenuAction::Paste) => self.paste(),
            Some(MenuAction::Copy) => self.copy_selection(false),
            Some(MenuAction::Cut) => self.copy_selection(true),
            Some(MenuAction::Rename) => self.ask_rename(),
            Some(MenuAction::Delete) => self.ask_delete(),
            None => {}
        }
        let dismissed =
            action.is_none() && ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.pointer.primary_clicked());
        if dismissed {
            self.context_at = None;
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
                        Ok(buckets) => {
                            self.buckets = buckets;
                            let first = self.buckets.first().and_then(|b| Some((b.name.clone(), b.home.clone()?)));
                            if self.listing.is_none()
                                && let Some((name, home)) = first
                            {
                                self.navigate(name, home);
                            }
                        }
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
                        && row.info.kind != TaskKind::Download
                        && listed.is_some_and(|(b, p)| affects_listing(&b, &p, &row.info))
                    {
                        self.refresh_after_writes = true;
                    }
                }
                Event::TasksRemoved(ids) => self.tasks.removed(&ids),
                Event::FolderCreated { bucket, key, result } => match result {
                    Ok(true) => {
                        if self.search.results.is_none()
                            && self.listing.as_ref().is_some_and(|l| l.bucket == bucket && key.starts_with(&l.prefix))
                        {
                            self.refresh_listing();
                        }
                    }
                    Ok(false) => {}
                    Err(e) => self.message = Some(format!("Cannot create folder {key}: {e}")),
                },
                Event::Renamed { result, .. } => {
                    // Without a native rename the move tasks refresh the listing via `affects_listing`.
                    match result {
                        Ok(()) if self.can().native_rename => self.refresh_after_writes = true,
                        Ok(()) => {}
                        Err(e) => self.message = Some(format!("Rename failed: {e}")),
                    }
                }
                Event::UnknownHostKey { key, test } => {
                    if !test || self.dialogs.edit.is_some() {
                        self.dialogs.host_key = Some(HostKeyDialog { key, test });
                    }
                }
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
                        let sftp = edit.account().kind == AccountKind::Sftp;
                        edit.test_result = Some(result.map(|n| match sftp {
                            true => "OK — connected".to_owned(),
                            false => format!("OK — {n} bucket(s)"),
                        }));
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
            self.edit_account(None);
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
        if consume(shortcut(Modifiers::COMMAND, Key::C)) {
            self.copy_selection(false);
        }
        if consume(shortcut(Modifiers::COMMAND, Key::X)) {
            self.copy_selection(true);
        }
        if consume(shortcut(Modifiers::COMMAND, Key::V)) {
            self.paste();
        }
        if consume(shortcut(Modifiers::NONE, Key::Delete)) {
            self.ask_delete();
        }
        if consume(shortcut(Modifiers::NONE, Key::F2)) {
            self.ask_rename();
        }
    }

    // --- views ---------------------------------------------------------------------------------

    /// Icon toolbar below the menu bar: upload/download, clipboard, refresh, per-item actions and
    /// Options. Enabled states mirror `context_menu` and the keyboard shortcuts.
    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let can = self.can();
        let has_sel = self.table.has_selection();
        let listing_open = self.listing.is_some();
        let ready = matches!(self.status, AccountStatus::Ready);
        let has_files = !self.table.selected_files().is_empty();
        let paste_enabled = match (&self.clipboard, self.listing.as_ref()) {
            (Some(c), Some(l)) => c.bucket == l.bucket,
            _ => false,
        };
        let paste_tip = match &self.clipboard {
            None => "Nothing copied yet.".to_owned(),
            Some(_) if paste_enabled => ctx.format_shortcut(&shortcut(Modifiers::COMMAND, Key::V)),
            Some(_) => "Copy and move stay within one bucket.".to_owned(),
        };
        let copy_tip = ctx.format_shortcut(&shortcut(Modifiers::COMMAND, Key::C));
        let cut_tip = ctx.format_shortcut(&shortcut(Modifiers::COMMAND, Key::X));
        let delete_tip = ctx.format_shortcut(&shortcut(Modifiers::NONE, Key::Delete));
        let urls_tip = ctx.format_shortcut(&shortcut(Modifiers::COMMAND, Key::U));
        let props_tip = ctx.format_shortcut(&shortcut(Modifiers::COMMAND, Key::P));

        let mut picked: Option<Vec<PathBuf>> = None;
        let (mut download, mut copy, mut cut, mut paste, mut delete) = (false, false, false, false, false);
        let (mut refresh, mut web_urls, mut props, mut options) = (false, false, false, false);
        let mut new_folder = false;

        ui.horizontal(|ui| {
            ui.add_enabled_ui(listing_open, |ui| {
                ui.menu_button(format!("{} Upload {}", icons::UPLOAD_SIMPLE, icons::CARET_DOWN), |ui| {
                    if ui.button("Files…").clicked() {
                        picked = rfd::FileDialog::new().set_title("Upload files").pick_files();
                    }
                    if ui.button("Folder…").clicked() {
                        picked = rfd::FileDialog::new().set_title("Upload folder").pick_folders();
                    }
                });
            });
            if ui
                .add_enabled(listing_open, egui::Button::new(format!("{} New folder", icons::FOLDER_PLUS)))
                .on_hover_text("Create a folder here; a/b/c creates nested folders")
                .clicked()
            {
                new_folder = true;
            }
            if ui
                .add_enabled(has_sel, egui::Button::new(format!("{} Download", icons::DOWNLOAD_SIMPLE)))
                .on_hover_text("Download the selection to a folder")
                .clicked()
            {
                download = true;
            }
            ui.separator();
            if can.server_copy && ui
                .add_enabled(has_sel, egui::Button::new(format!("{} Copy", icons::COPY)))
                .on_hover_text(&copy_tip)
                .clicked()
            {
                copy = true;
            }
            if ui
                .add_enabled(has_sel, egui::Button::new(format!("{} Cut", icons::SCISSORS)))
                .on_hover_text(&cut_tip)
                .clicked()
            {
                cut = true;
            }
            if ui
                .add_enabled(paste_enabled, egui::Button::new(format!("{} Paste", icons::CLIPBOARD)))
                .on_hover_text(paste_tip)
                .clicked()
            {
                paste = true;
            }
            if ui
                .add_enabled(has_sel, egui::Button::new(format!("{} Delete…", icons::TRASH)))
                .on_hover_text(&delete_tip)
                .clicked()
            {
                delete = true;
            }
            ui.separator();
            if ui
                .add_enabled(ready, egui::Button::new(format!("{} Refresh", icons::ARROW_CLOCKWISE)))
                .on_hover_text("Refresh (F5)")
                .clicked()
            {
                refresh = true;
            }
            if can.web_urls || can.bucket_props {
                ui.separator();
            }
            if can.web_urls && ui
                .add_enabled(has_files, egui::Button::new(format!("{} Web URLs", icons::LINK)))
                .on_hover_text(&urls_tip)
                .clicked()
            {
                web_urls = true;
            }
            if can.bucket_props && ui
                .add_enabled(listing_open, egui::Button::new(format!("{} Bucket properties", icons::INFO)))
                .on_hover_text(&props_tip)
                .clicked()
            {
                props = true;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(format!("{} Options", icons::GEAR_SIX)).clicked() {
                    options = true;
                }
            });
        });

        if let Some(paths) = picked {
            self.enqueue_uploads(paths);
        }
        if new_folder {
            self.ask_new_folder();
        }
        if download {
            self.download_selection();
        }
        if copy {
            self.copy_selection(false);
        }
        if cut {
            self.copy_selection(true);
        }
        if paste {
            self.paste();
        }
        if delete {
            self.ask_delete();
        }
        if refresh {
            self.refresh_buckets();
            self.refresh_listing();
        }
        if web_urls {
            self.open_web_urls();
        }
        if props {
            self.open_bucket_props();
        }
        if options {
            self.dialogs.options = Some(OptionsDialog::new(&self.config.settings));
        }
    }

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
                    self.edit_account(None);
                }
                if ui
                    .add(egui::Button::new("Manage accounts…").shortcut_text(manage))
                    .clicked()
                {
                    self.dialogs.manage = Some(ManageAccounts::default());
                }
                if ui.button("Import from SSH config…").clicked() {
                    self.dialogs.import = Some(ImportSsh::new(sftp::hosts(&self.ssh_dir)));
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
                        self.listing.is_some() && self.can().bucket_props,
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
                    .add_enabled(
                        has_files && self.can().web_urls,
                        egui::Button::new("Generate Web URLs…").shortcut_text(urls),
                    )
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
                        .add_enabled(ready, egui::Button::new(format!("{} {}", icons::STAR, b.name)))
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
            let title = if self.home().is_some() { "Server" } else { "Buckets" };
            ui.label(theme::semibold(ui, title));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let enabled = matches!(self.status, AccountStatus::Ready);
                let button = egui::Button::new(icons::ARROW_CLOCKWISE).frame_when_inactive(false);
                if ui.add_enabled(enabled, button).on_hover_text("Refresh (F5)").clicked() {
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
                    self.edit_account(None);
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
                ui.label(RichText::new(e).color(theme::error(ui)));
                return;
            }
            AccountStatus::Ready => {}
        }
        let bookmarks = self.bookmarks().to_vec();
        if !bookmarks.is_empty() {
            let here = self.listing.as_ref().map(|l| (l.bucket.clone(), l.prefix.clone()));
            let mut open = None;
            egui::CollapsingHeader::new(theme::semibold(ui, "Bookmarks"))
                .default_open(true)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for b in &bookmarks {
                        let selected = here.as_ref().is_some_and(|(bk, p)| *bk == b.bucket && *p == b.prefix);
                        if theme::nav_item(ui, selected, icons::STAR, theme::GOLD, &b.name)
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
            ui.label(RichText::new(e).color(theme::error(ui)));
        }
        if let Some(home) = self.home().map(str::to_owned) {
            let here = self.listing.as_ref().map(|l| l.prefix.clone());
            let mut open = None;
            let mut places = vec![("Home", home.as_str()), ("/", "")];
            places.dedup_by_key(|(_, prefix)| *prefix);
            for (label, prefix) in places {
                let selected = here.as_deref() == Some(prefix);
                let item = theme::nav_item(ui, selected, icons::ARCHIVE_BOX, theme::accent(ui), label);
                if item.on_hover_text(format!("/{prefix}")).clicked() {
                    open = Some(prefix.to_owned());
                }
            }
            if let Some(prefix) = open {
                self.navigate(String::new(), prefix);
            }
            return;
        }
        let current = self.listing.as_ref().map(|l| l.bucket.clone());
        let mut clicked = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for b in &self.buckets {
                let selected = current.as_deref() == Some(b.name.as_str());
                if theme::nav_item(ui, selected, icons::ARCHIVE_BOX, theme::accent(ui), &b.name).clicked() {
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
        let sftp = self.home().is_some();
        let bookmarked = self.current_bookmarked();
        let mut toggle = false;
        ui.horizontal(|ui| {
            ui.label("Path:");
            let star = ui.ctx().format_shortcut(&shortcut(Modifiers::COMMAND, Key::D));
            let (icon, tip) = if bookmarked {
                (
                    RichText::new(icons::STAR).color(theme::GOLD),
                    format!("Remove bookmark ({star})"),
                )
            } else {
                (
                    RichText::new(icons::STAR).color(ui.visuals().weak_text_color()),
                    format!("Bookmark this folder ({star})"),
                )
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
                            .hint_text(if sftp { "/folder/" } else { "bucket/prefix/" })
                            .desired_width(f32::INFINITY),
                    )
                })
                .inner;
            if response.lost_focus() {
                if ui.input(|i| i.key_pressed(Key::Enter)) {
                    let location = match self.home() {
                        Some(home) => Some((String::new(), typed_folder(&self.path_text, home))),
                        None => parse_location(&self.path_text),
                    };
                    if let Some((bucket, prefix)) = location {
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
                        ui.label(RichText::new("Result limit reached — refine the pattern").color(theme::error(ui)));
                    }
                    if let Some(e) = &r.error {
                        ui.label(RichText::new(e).color(theme::error(ui)));
                    }
                });
            } else if let Some(l) = &self.listing {
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(l.has_prev(), egui::Button::new(format!("{} Prev", icons::CARET_LEFT)))
                        .clicked()
                    {
                        goto = Some(l.current() - 1);
                    }
                    ui.label(format!("Page {}", l.current() + 1));
                    if ui
                        .add_enabled(l.has_next(), egui::Button::new(format!("Next {}", icons::CARET_RIGHT)))
                        .clicked()
                    {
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
            if self.search.results.is_none() {
                ui.horizontal(|ui| {
                    if let Some(e) = self.listing.as_ref().and_then(|l| l.error()) {
                        ui.label(RichText::new(e).color(theme::error(ui)));
                    } else if self.listing.is_some() {
                        ui.label(self.table.summary());
                    }
                });
            }
            if let Some(index) = goto {
                self.goto_page(index);
            }
        });

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).fill(ui.visuals().extreme_bg_color))
            .show(ui, |ui| {
            if self.listing.is_none() {
                let text = match self.active_account() {
                    Some(a) if a.kind == AccountKind::Sftp => "Not connected.",
                    _ => "Select a bucket.",
                };
                ui.centered_and_justified(|ui| ui.label(text));
                return;
            }
            match self.table.ui(ui) {
                Some(TableEvent::Open(row)) => self.open(row),
                Some(TableEvent::Context(pos)) => self.context_at = Some(pos),
                None => {}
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
            if self.search.results.is_some() && ui.button(format!("{} Close results", icons::X)).clicked() {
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
                            LogLevel::Warn => ("WARN ", theme::warn(ui)),
                            LogLevel::Error => ("ERROR", theme::error(ui)),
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
            // HTTP headers: only accounts with URLs have them.
            if self.can().web_urls {
                ui.selectable_value(&mut self.dock.tab, DockTab::Headers, "Headers");
            } else if self.dock.tab == DockTab::Headers {
                self.dock.tab = DockTab::Properties;
            }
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
                ui.label(RichText::new(e).color(theme::error(ui)));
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
                    ui.label(RichText::new(format!("{} — error", a.name)).color(theme::error(ui)))
                }
            };
            self.url_status(ui);
            if let Some(m) = &self.message {
                ui.separator();
                ui.label(RichText::new(m).color(theme::error(ui)));
                if ui.small_button(icons::X).clicked() {
                    self.message = None;
                }
            }
        });
    }

    /// Web URL and public status of the single selected file (FIL-5), loaded in the background.
    fn url_status(&self, ui: &mut egui::Ui) {
        if self.dock.key.is_none() || !self.can().web_urls {
            return;
        }
        ui.separator();
        match &self.dock.url {
            None => {
                ui.spinner();
                ui.weak("Loading web URL…");
            }
            Some(Err(e)) => {
                ui.label(RichText::new(format!("Web URL: {e}")).color(theme::error(ui)));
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
                Some(ManageAction::Add) => self.edit_account(None),
                Some(ManageAction::Import) => {
                    self.dialogs.import = Some(ImportSsh::new(sftp::hosts(&self.ssh_dir)));
                }
                Some(ManageAction::Edit(id)) => {
                    let original = self.config.account(id).cloned();
                    self.edit_account(original);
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
        if let Some(import) = self.dialogs.import.as_mut() {
            match import.ui(ctx, &self.config) {
                Some(ImportAction::Import(accounts)) => self.import_accounts(accounts),
                Some(ImportAction::Cancel) => self.dialogs.import = None,
                None => {}
            }
        }
        if let Some(dialog) = &self.dialogs.host_key
            && let Some(trusted) = dialog.ui(ctx)
        {
            let (key, test) = (dialog.key.clone(), dialog.test);
            self.dialogs.host_key = None;
            if trusted {
                self.core.send(Command::TrustHostKey(key));
                if test {
                    self.test_connection();
                } else {
                    self.refresh_buckets();
                }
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
                            theme::apply(ctx, settings.general.theme);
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
        if let Some(dialog) = self.dialogs.new_folder.as_mut() {
            match dialog.ui(ctx) {
                Some(NewFolderAction::Create(key)) => {
                    let bucket = dialog.bucket.clone();
                    self.dialogs.new_folder = None;
                    self.core.send(Command::CreateFolder { bucket, key });
                }
                Some(NewFolderAction::Cancel) => self.dialogs.new_folder = None,
                None => {}
            }
        }
        if let Some(dialog) = self.dialogs.rename.as_mut() {
            match dialog.ui(ctx) {
                Some(RenameAction::Rename(name)) => {
                    let bucket = dialog.bucket.clone();
                    let key = dialog.source.clone();
                    self.dialogs.rename = None;
                    self.core.send(Command::Rename { bucket, key, name });
                }
                Some(RenameAction::Cancel) => self.dialogs.rename = None,
                None => {}
            }
        }
        if let Some(prompt) = self.dialogs.delete_prompt.clone() {
            match prompt.ui(ctx) {
                Some(true) => {
                    self.dialogs.delete_prompt = None;
                    self.dock.tab = DockTab::Tasks;
                    self.core.send(Command::EnqueueDeletes {
                        bucket: prompt.bucket,
                        keys: prompt.keys,
                    });
                }
                Some(false) => self.dialogs.delete_prompt = None,
                // No button clicked yet: keep the prompt open.
                None => {}
            }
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

/// Folder key for path-bar text of an SFTP account; `~` is the folder opened first.
fn typed_folder(text: &str, home: &str) -> String {
    let text = text.trim();
    let full = match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{}", rest.trim_start_matches('/')),
        _ => text.to_owned(),
    };
    match full.trim_matches('/') {
        "" => String::new(),
        path => format!("{path}/"),
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }
}

impl App {
    /// One frame of the main window.
    fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.drain_events();
        self.shortcuts(&ctx);

        egui::Panel::top("menu_bar").show(ui, |ui| self.menus(ui));
        let toolbar_frame = egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(8, 4));
        egui::Panel::top("toolbar").frame(toolbar_frame).show(ui, |ui| self.toolbar(ui));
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
        self.context_menu(&ctx);
        self.file_drops(&ctx);
        // Refresh once writes affecting the current listing have drained. Writes for other
        // buckets/prefixes do not block it; while search results are shown the flag is kept
        // (not dropped) so the page refreshes when the search ends.
        let pending = self.listing.as_ref().is_some_and(|l| {
            self.tasks.writes_pending_for(&l.bucket, &l.prefix)
        });
        if self.refresh_after_writes && !pending && self.search.results.is_none() {
            self.refresh_after_writes = false;
            self.refresh_listing();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use s3ops_core::config::{SftpConfig, SftpLogin};

    /// Every text drawn in a frame.
    fn frame(ctx: &egui::Context, app: &mut App) -> String {
        fn collect(shape: &egui::Shape, out: &mut String) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push_str(t.galley.text());
                    out.push('\n');
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0))),
            ..Default::default()
        };
        // Areas are laid out invisibly in their first frame.
        ctx.run_ui(input(), |ui| app.show(ui)).textures_delta.clear();
        let mut output = ctx.run_ui(input(), |ui| app.show(ui));
        output.textures_delta.clear();
        let mut text = String::new();
        output.shapes.iter().for_each(|s| collect(&s.shape, &mut text));
        assert!(!text.contains("use of"), "egui reports an id clash:\n{text}");
        text
    }

    fn expect(text: &str, wanted: &[&str]) {
        for w in wanted {
            assert!(text.contains(w), "{w:?} missing in:\n{text}");
        }
    }

    /// Draws the real window without a display: SFTP account, its dialogs, and an S3 account.
    #[test]
    fn draws_sftp_accounts() {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            "Host web\n  HostName web.example.com\n  User joe\nHost inner\n  ProxyJump web\n",
        )
        .unwrap();
        let paths = sftp::SshPaths {
            ssh_dir: ssh.clone(),
            known_hosts: home.path().join("known_hosts"),
        };
        // Nothing listens on port 1, so the connection fails at once.
        let login = SftpLogin::Key {
            host: "127.0.0.1".into(),
            port: 1,
            user: "joe".into(),
            key_file: "~/.ssh/none".into(),
        };
        let start_dir = String::new();
        let mut config = Config::default();
        config.accounts.push(Account::new_sftp("files", SftpConfig { login, start_dir }));
        config.last_account = Some(config.accounts[0].id);
        let core = CoreHandle::start(std::sync::Arc::new(|| {}), &home.path().join("t.db"), paths).unwrap();
        let store = ConfigStore::new(home.path().join("config.toml"));
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut app = App::new(core, store, Ok(config), ssh);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let text = loop {
            let text = frame(&ctx, &mut app);
            if text.contains("cannot connect to 127.0.0.1:1") {
                break text;
            }
            assert!(std::time::Instant::now() < deadline, "{text}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        expect(&text, &["files", "Not connected."]);
        assert!(!text.contains("Bucket properties") && !text.contains("Web URLs") && !text.contains("Headers"));

        // As if connected.
        app.buckets_error = None;
        app.buckets = vec![BucketInfo {
            name: String::new(),
            created: None,
            region: None,
            home: Some("home/joe/".into()),
        }];
        app.navigate(String::new(), "home/joe/".into());
        expect(&frame(&ctx, &mut app), &["Home", "/home/joe/", "Permissions"]);

        app.context_at = Some(egui::pos2(400.0, 200.0));
        expect(&frame(&ctx, &mut app), &["Download…", "Rename…"]);
        app.context_at = None;

        app.edit_account(app.active_account().cloned());
        expect(&frame(&ctx, &mut app), &["Edit Account", "Private key file", "~/.ssh/none", "Start folder:"]);
        app.dialogs.edit = None;

        app.dialogs.import = Some(ImportSsh::new(sftp::hosts(&app.ssh_dir)));
        expect(
            &frame(&ctx, &mut app),
            &["Import from SSH config", "joe@web.example.com", "not supported"],
        );
        app.dialogs.import = None;

        app.config.accounts.push(Account::new("s3", AccountKind::AmazonS3));
        app.edit_account(app.config.accounts.last().cloned());
        expect(&frame(&ctx, &mut app), &["Access Key ID:", "Use path-style addressing"]);
    }

    #[test]
    fn typed_folders() {
        let key = |text| typed_folder(text, "home/me/");
        assert_eq!(key("/var/log"), "var/log/");
        assert_eq!(key(" / "), "");
        assert_eq!(key("~"), "home/me/");
        assert_eq!(key("~/a b/"), "home/me/a b/");
        assert_eq!(key("~x"), "~x/");
    }
}
