# s3ops — Design

Requirement IDs refer to [requirements.md](requirements.md).

## 1. Tech stack

Crate versions are pinned to the latest stable at implementation time and recorded in `Cargo.lock`, not here.

| Area | Crates | Notes |
|---|---|---|
| GUI | `eframe`, `egui`, `egui_extras` | Default features (wgpu renderer, `system_fonts`); wgpu adapter `PowerPreference::LowPower` (integrated GPU; presenting from a discrete GPU to an iGPU-composed X11 desktop froze the display), `WGPU_POWER_PREF` overrides; `TableBuilder` for virtualized rows; drag-and-drop via `RawInput::dropped_files` (FIL-2) |
| Native dialogs | `rfd` | `xdg-portal` feature on Linux (no GTK build dependency) |
| Async runtime | `tokio` (multi-thread), `tokio-util` | Runtime owned by core on its own threads; `CancellationToken` |
| S3 | `aws-sdk-s3` (`behavior-version-latest`; config built directly, no `aws-config` credential chain) | SigV4, presigning, `accelerate(true)`, `force_path_style`, `endpoint_url` |
| Anonymous HTTP | `reqwest` | Public-URL HEAD check (FIL-5) |
| Secrets | `keyring`, `argon2`, `chacha20poly1305`, `zeroize` | Native backends: Windows Credential Manager, macOS Keychain, Linux Secret Service (D-Bus) |
| Bandwidth limiting | own `RateLimiter` (no crate) | Token bucket; one limiter per direction shared by all transfers |
| Upload bodies | `bytes`, `http-body`, `crc32fast`, `mime_guess` | Progress-reporting body, per-request CRC32, Content-Type |
| Journal | `rusqlite` (`bundled`) | Transfer journal (TRF-6) |
| Config | `serde`, `toml`, `directories` | |
| Logging | `tracing`, `tracing-appender`, `tracing-subscriber` (`fmt`) | LOG-1 |
| Packaging | `winresource` (build dependency), `cargo-bundle` (CI tool) | NFR-4 |
| Misc | `async-trait` (object-safe `Storage`), `thiserror`, `anyhow`, `uuid`, `humansize`, `globset`, `percent-encoding`, `mime_guess`, `futures`, `crossbeam-channel` | |

If the Linux Secret Service is unavailable at runtime, the Edit Account dialog disables "OS credential store" and forces master-password mode with an explanatory note (ACC-6).

## 2. Workspace layout

```
s3ops/
├── Cargo.toml                  # workspace, profiles (§10b)
├── scripts/
│   ├── claim_disk.ps1          # Windows: target/ + Kiri Docker reclaim (§10b)
│   ├── claim_disk.cmd          # cmd.exe entry for claim_disk.ps1
│   ├── kiri_reclaim.ps1        # Windows: delete all Kiri containers/images/volumes + recreate the vhdx (§10b)
│   ├── reclaim.ps1             # Windows target/ hygiene, optional -Kiri (§10b)
│   ├── reclaim.cmd             # cmd.exe entry for reclaim.ps1
│   └── reclaim.sh              # Linux / macOS disk hygiene (--docker prunes the local engine)
├── crates/
│   ├── s3ops-core/             # lib, no UI deps
│   │   └── src/
│   │       ├── config.rs       # accounts, settings (SET-1)
│   │       ├── secrets.rs      # keyring + master password (ACC-6)
│   │       ├── storage/        # protocol-neutral `Storage` trait, listing types, search, keys (§4a)
│   │       ├── s3/             # `Storage` for S3: client factory, region cache, bucket props, url, transfer workers
│   │       ├── sftp/           # `Storage` for SFTP: session, auth, ssh config, host keys, transfer workers (§4b)
│   │       ├── transfer/       # queue, conflicts, rate limit, backoff, journal (no protocol code)
│   │       ├── events.rs       # Command / Event enums
│   │       └── platform.rs     # cfg-gated OS specifics (§10a)
│   └── s3ops-gui/              # bin `s3ops`
│       └── src/
│           ├── app.rs          # eframe::App
│           ├── views/          # bucket_tree, file_table, path_bar, tasks, properties, event_log
│           └── dialogs/        # accounts, edit_account, bucket_props, web_urls, options, conflict, unlock
└── docs/
```

## 3. Threading & messaging

The GUI thread never awaits I/O (NFR-1). It talks to core through a `CoreHandle`:

- `CoreHandle::send(Command)` → `tokio::sync::mpsc::UnboundedSender<Command>`.
- Core emits `Event` over `crossbeam_channel`; the GUI drains it at the start of each frame.
- After sending events, core invokes a repaint callback `Box<dyn Fn() + Send + Sync>` that wraps `egui::Context::request_repaint()`, so core has no egui dependency.

```mermaid
flowchart LR
  subgraph GUI["GUI thread (eframe)"]
    App["App::update()"]
  end
  subgraph Core["Core (tokio runtime threads)"]
    Disp["Dispatcher"]
    S3["S3 service: list / search / props / urls"]
    TM["TransferManager"]
    J[("transfers.db")]
  end
  App -- "Command (mpsc)" --> Disp
  Disp --> S3
  Disp --> TM
  TM --> J
  S3 -- "Event (crossbeam)" --> App
  TM -- "Event (crossbeam)" --> App
  S3 -. "repaint callback" .-> App
  TM -. "repaint callback" .-> App
```

```rust
enum Command {
    ListBuckets { account: AccountId },
    ListPage { req_id: u64, bucket: String, prefix: String, start_token: Option<String>, page_size: u32 },
    Search { req_id: u64, bucket: String, prefix: String, pattern: String },
    CancelRequest { req_id: u64 },
    BucketProps { bucket: String },
    HeadObject { bucket: String, key: String },
    WebUrls { bucket: String, keys: Vec<String> },
    Presign { bucket: String, key: String, expiry: Duration },
    EnqueueUploads { bucket: String, prefix: String, local_paths: Vec<PathBuf> },
    EnqueueDownloads { bucket: String, root: String, files: Vec<(String, u64)>, prefixes: Vec<String>, target_dir: PathBuf },
    TaskCtl { task_id: TaskId, action: TaskAction },      // Pause | Resume | Cancel | Retry
    TaskCtlAll { action: TaskAllAction },                 // StartAll | StopAll | CancelAll | ClearCompleted
    ResolveConflict { prompt_id: u64, choice: ConflictChoice, apply_all: bool },
    SwitchAccount { account_id: AccountId },
    UpdateSettings(Settings),
}

enum Event {
    Buckets(Result<Vec<BucketInfo>, CoreError>),
    Page { req_id: u64, folders: Vec<String>, objects: Vec<ObjectInfo>, next_token: Option<String> },
    SearchChunk { req_id: u64, matches: Vec<ObjectInfo>, scanned: u64, done: bool },
    BucketProps { bucket: String, props: BucketProps },
    ObjectHead { bucket: String, key: String, head: ObjectHead },
    WebUrls(Vec<UrlInfo>),
    TaskAdded(TaskInfo),
    TaskProgress { task_id: TaskId, bytes_done: u64, speed: f64 },
    TaskState { task_id: TaskId, state: TaskState, error: Option<String> },
    ConflictPrompt { prompt_id: u64, kind: TaskKind, path: String },
    TaskUpdated(TaskInfo),                                // key / local path changed by Rename
    Log(LogLine),
    NeedMasterPassword { account_id: AccountId },
}
```

Each listing/search request carries a `req_id`; the GUI drops events whose `req_id` no longer matches the current view (stale responses).

## 4. Account & secret model (ACC-1..ACC-6, SET-1)

`config.toml` lives in `ProjectDirs::config_dir()` (§10a; Windows `%APPDATA%\s3ops\s3ops\config\config.toml`). SET-1 settings are stored in the same file under `[upload]`, `[download]`, `[network]`, `[general]` using the exact SET-1 keys.

```toml
last_account = "6f1c…"          # ACC-4

[upload]
concurrent_files = 4
# … all SET-1 keys

[[accounts]]
id = "6f1c…"                    # uuid
name = "AWS prod"
kind = "amazon_s3"              # | "s3_compatible"
endpoint = "s3.amazonaws.com"
region = "us-east-1"
use_tls = true
path_style = false
# accelerate = true             # omitted = follow upload.use_acceleration

[accounts.secret]
storage = "keyring"             # | "master"
# master mode only (base64):
# salt = "…"
# nonce = "…"
# ciphertext = "…"              # sealed JSON {access_key, secret_key}

[[accounts.bookmarks]]          # FIL-8; omitted when the account has none
name = "clips"
bucket = "acrotech-images"
prefix = "a/content/video/clips/"   # "" = bucket root
```

- **Keyring mode** (default): service `s3ops`, user `<account uuid>`, value JSON `{"access_key": …, "secret_key": …}`.
- **Master mode**: Argon2id (m = 64 MiB, t = 3, p = 1) → 32-byte key → XChaCha20-Poly1305 over the same JSON, with a fresh random salt (16 B) and nonce (24 B) per save; one ciphertext holds both keys, so a nonce is never reused under one key. The password is held in `Zeroizing<String>` for the session; core emits `NeedMasterPassword` on first use (Unlock dialog). A wrong password causes an AEAD failure → "Wrong password" prompt again.
- Switching storage mode in Edit Account migrates the secret and deletes the old copy only after the new config is saved (`secrets::Obsolete::purge`), so a crash in between never loses the keys. Remove account (ACC-3) deletes the keyring entry / encrypted fields.
- Config saves are atomic: write `config.toml.tmp`, then rename over `config.toml`.
- Test connection (ACC-5) builds a temporary client from the unsaved dialog values and runs ListBuckets.

## 4a. Storage abstraction

- `storage::Storage` (object-safe, `Arc<dyn Storage>`) is all the dispatcher (`service.rs`) and the transfer manager know about an account: listing, search input (`list_flat`), object head, create folder, rename, and one method per transfer kind (`upload`, `download`, `copy`, `delete`).
- `storage::connect(account, settings, secret)` picks the implementation from the account kind. `aws_sdk_s3` is used only inside `s3/`.
- `transfer/` owns what every protocol shares: lanes, state machine, conflicts, rate limiter, backoff, journal, part files (`transfer::local`). It hands a worker a `Job` (plus limiter and conflicts for uploads and downloads); the worker belongs to the protocol, so S3 keeps multipart uploads and ranged downloads.
- S3-only features (bucket properties, web URLs, presigned URLs) are reached through `Storage::s3()`, which is `None` for other protocols; such a request then fails with "not available for this account type".
- `Storage::rename` either renames natively or passes the server-side moves that make up the rename to the queue (S3).
- `secrets::Secret` is what an account authenticates with: S3 key pair, login password or key-file passphrase. Keyring and master-password storage work the same for each; the stored JSON is told apart by its fields, and the S3 form is unchanged. `Secret::None` (`SecretRef::None`) is for logins that need nothing stored.
- `AccountKind::capabilities()` tells the GUI and the dispatcher what to offer: server-side copy, web URLs, bucket properties, native rename, free names.

## 4b. SFTP (SFT-1 … SFT-7)

Crates: `russh` (SSH, `aws-lc-rs` backend as for TLS) and `russh-sftp` (`RawSftpSession`, pipelined requests).

- **Addressing.** The file system is one container named `""`, so `bucket/key` reads as an absolute path everywhere; folder keys end in `/`. `BucketInfo::home` is the folder to open first.
- **Config.** `[accounts.sftp]` with `auth = "password" | "key" | "ssh_config"`; S3 fields are optional and only validated for S3 kinds. Older config files load unchanged.
- **Connection** (`sftp/session.rs`). One SSH connection per account, shared by `with_settings` clones, with a pool of SFTP channels: 6 for transfers, 2 for browsing, so transfers never block browsing (OpenSSH allows 10). A channel returns to the pool only after success; otherwise it is closed, which also releases remote handles. A dead connection is replaced on the next use; browsing requests are repeated once. A refused login is remembered until the next ListBuckets (Refresh), so a queue of files does not cause a series of failed logins and a ban.
- **Login** (`sftp/auth.rs`). Order for keys as in ssh: agent keys that match a configured file, up to 5 other agent keys unless `IdentitiesOnly`, then the files. Agent: `IdentityAgent`, else `SSH_AUTH_SOCK`; on Windows the OpenSSH agent pipe, then Pageant (`platform::ssh_agent`).
- **ssh config** (`sftp/ssh_config.rs`). Own parser for the keywords in SFT-1; unknown keywords are ignored, `Match` with `exec` and the like never applies. Resolved at every connect.
- **Host keys** (`sftp/host_keys.rs`). `CoreError::UnknownHostKey` → `Event::UnknownHostKey` → dialog → `Command::TrustHostKey` → the GUI repeats the request. Host certificates (`@cert-authority`) are not supported.
- **Listing.** SFTP cannot page; a folder is read once, sorted, and pages are cut from memory (last folder only). The continuation token is an index.
- **Upload.** `.s3ops-<random>.part` in the target folder, 2 MiB of unconfirmed writes in flight, size check, then `posix-rename@openssh.com` for Overwrite, else a plain rename (preceded by a delete for Overwrite when the server lacks the extension).
- **Download.** 2 MiB of reads in flight, written in order; every `download.chunk_size_mib` is synced and journaled. The journal's ETag column holds `mtime-<seconds>`. Size and time are checked again at the end.
- **Delete.** `lstat` decides, so symlinks are removed and not followed; the root is refused.

## 5. S3 client & regions (BKT-1, BKT-3)

- One `aws_sdk_s3::Client` per `(account, region, accelerate)`, cached in a `HashMap`; cache cleared on account edit or `SwitchAccount`.
- Credentials: `aws_sdk_s3::config::Credentials::new(ak, sk, None, None, "s3ops")`. The env / profile credential chain is never consulted.
- Bucket region: `GetBucketLocation` (empty → `us-east-1`, `EU` → `eu-west-1`), cached per bucket. On `PermanentRedirect` / 301 read the `x-amz-bucket-region` header, update the cache and retry once.
- S3 Compatible accounts: `endpoint_url = "<scheme>://<endpoint>"`, `force_path_style(path_style)`, region from the account.
- Timeouts from `network.connect_timeout_s` / `network.read_timeout_s`; SDK retries disabled (§9 retry).

## 6. Listing & search (FIL-1, FIL-4, FIL-7, NFR-8)

GUI state per open prefix:

```rust
struct PagedListing {
    bucket: String,
    prefix: String,
    page_size: u32,                    // general.list_page_size
    pages: VecDeque<(usize, Page)>,    // page index → content, ≤ 20 entries (NFR-8)
    tokens: Vec<Option<String>>,       // start token of page i; tokens[0] = None
    current: usize,
    has_more: bool,
}
```

- `Command::ListPage` → core loops `ListObjectsV2(delimiter = "/", max-keys = min(1000, remaining), continuation_token)` until `page_size` entries (folders + files) are collected or the listing ends, then emits one `Event::Page { next_token }`. If `next_token` is `Some`, it is pushed as `tokens[current + 1]` and `has_more = true`.
- Next = request with `tokens[current + 1]`; Prev = cached page, or re-request with the stored token if evicted.
- Cancellation: one `tokio_util::sync::CancellationToken` per `req_id`; navigating away sends `CancelRequest`.
- Rendering: `egui_extras::TableBuilder::body().rows(row_height, n, …)` builds only visible rows, keeping frame time < 50 ms. Column-click sorting and mode-A filtering are in-memory on the current page.
- Recursive search (mode B): `ListObjectsV2` without delimiter under the prefix. Matcher = case-insensitive substring unless the pattern contains `*` or `?`, then `globset::GlobBuilder::new(p).case_insensitive(true)`. A pattern without `/` is matched against the key's file name; a pattern containing `/` is matched against the key relative to the search prefix. Folder markers (keys ending in `/`) are skipped. A `SearchChunk` is emitted per page with `scanned` / matched counts; the search stops at `general.search_max_results` matches with the "Result limit reached — refine the pattern" message.
- Folder downloads (FIL-3) reuse the no-delimiter paged listing in the background, enqueuing tasks per page.

## 7. Bucket properties (BKT-2)

All GET calls run concurrently via `futures::future::join_all`: `GetBucketLocation`, `GetBucketVersioning`, `GetBucketAccelerateConfiguration`, `GetBucketEncryption`, `GetPublicAccessBlock`, `GetBucketPolicyStatus`, `GetBucketTagging`, `GetBucketCors`, `GetBucketLifecycleConfiguration`, `GetBucketWebsite`, `GetBucketLogging`; creation date comes from ListBuckets.

```rust
enum PropValue { Ok(String), NotConfigured, Denied, Error(String) }
```

`NoSuch*Configuration` / `NoSuchTagSet` / `NoSuchPublicAccessBlockConfiguration` → `NotConfigured`; `AccessDenied` → `Denied`; anything else → `Error`. One field failing never fails the dialog.

## 8. Web URLs (FIL-5)

- Key encoded with `percent-encoding`, keeping `/` unencoded.
- Virtual-host: `https://<bucket>.s3.<region>.amazonaws.com/<key>`; path-style: `<scheme>://<endpoint>/<bucket>/<key>`.
- Public check: anonymous `reqwest::Client::head`, timeout 10 s, concurrency 8; `UrlStatus::Public` on 2xx, `NotPublic` on 403, `Error(text)` otherwise; the GUI shows "Public" or "Blocked" (403 and errors alike, reason on hover). The status bar shows the URL and status of the single selected file, loaded with the same `WebUrls` command (cancelled when the selection changes).
- Object details (FIL-6): HeadObject is presigned and sent with `reqwest`, so the Headers tab shows the raw response headers; the Properties tab is parsed from them (missing `x-amz-storage-class` = `STANDARD`, `x-amz-meta-*` = user metadata).
- Presign: `client.get_object().bucket(b).key(k).presigned(PresigningConfig::expires_in(d))`, default `general.presign_expiry_s`, max 604800 s.

## 9. Transfer engine (TRF-1..TRF-10)

### Queue

- A `TransferManager` tokio task owns all task state. Two lanes (upload, download), each a FIFO queue with its own running count capped at `upload.concurrent_files` / `download.concurrent_files` (TRF-2, TRF-4) and its own bandwidth limiter.
- Per-file inner `Semaphore` sized `upload.parts_per_file` / `download.ranges_per_file`.
- Settings snapshot taken when a file starts; `UpdateSettings` affects only files started afterwards (SET-1). Core rebuilds the active session (`Storage::with_settings`) with the new settings (same keys, region cache kept) and hands it to the manager; a running file keeps the session it started with.

### Conflicts (TRF-9)

- One Enqueue command = one batch. Before transferring, a worker checks its target: downloads whether the local file exists, uploads `HeadObject` on the key (404 = free; any other error → upload anyway with a warning, e.g. write-only credentials).
- On a conflict the worker asks the manager and waits (task stays Running). The manager shows one `ConflictPrompt` at a time; prompts of a batch answered with "Apply to all" are answered without asking, now and later. A prompt whose task was paused or cancelled meanwhile is dropped.
- Overwrite: uploads PUT as usual; downloads replace the target when the part file is renamed into place. Skip: the task ends Cancelled with "Skipped: … already exists". Rename: the first free `name (n).ext` (` (n)` before the last extension; dot files and names without one get it at the end). Locally a name is free when neither it nor its `.s3ops-part` exists; for uploads when `HeadObject` returns 404.
- Targets of unfinished tasks are claimed (`transfer::Claims`: local paths, `(bucket, key)` pairs), so a rename never picks a name another queued task will write; a second download into a claimed path is skipped at enqueue. Claims are released when a task completes, is cleared, or is renamed.
- A rename is reported to the manager, which updates the task, the journal row (`local_path`) and the GUI (`TaskUpdated`); a resumed download's partial file moves to the new name.
- Bandwidth: one token-bucket limiter per direction (`transfer::RateLimiter`, no burst) when `network.*_limit_kibps > 0`, shared by all transfers; request bodies wait on it per 64 KiB frame.

```mermaid
stateDiagram-v2
  [*] --> Queued
  Queued --> Running: slot free
  Running --> Completed
  Running --> Failed: retries exhausted
  Running --> Paused: Pause / app exit
  Running --> Cancelled: Cancel
  Queued --> Paused: Pause
  Queued --> Cancelled: Cancel
  Paused --> Queued: Resume
  Failed --> Queued: Retry
  Paused --> Cancelled: Cancel
  Completed --> [*]
  Cancelled --> [*]
```

### Upload (FIL-2, TRF-2, TRF-3, TRF-10)

- size < `upload.multipart_threshold_mib` → `PutObject`.
- Otherwise `CreateMultipartUpload` (checksum algorithm CRC32); part size = max(`upload.part_size_mib`, ceil(size / 10000) rounded up to MiB); `UploadPart` concurrently; `CompleteMultipartUpload` with parts sorted by number and their CRC32s.
- Bodies: the file (or part) is read into memory and sent through `ProgressBody`, an `http_body::Body` that yields 64 KiB frames, adds each frame to the task's progress counter and waits on the upload limiter. Buffered data is bounded by concurrent files × parts per file × part size (NFR-3). A failed attempt's bytes are subtracted before the retry.
- Integrity: payload signing is disabled (`UNSIGNED-PAYLOAD`) and the SDK's automatic checksums are off (`RequestChecksumCalculation::WhenRequired`); s3ops sends its own `x-amz-checksum-crc32` per request, which the server verifies. This avoids the SDK's aws-chunked streaming encoding, which some S3-compatible servers (e.g. `rclone serve s3`) store verbatim.
- Content-Type from `mime_guess`.
- Acceleration: effective flag = account `accelerate` if set, else `upload.use_acceleration`. When on, the bucket's `GetBucketAccelerateConfiguration` status (cached) must be `Enabled` to use an `accelerate(true)` client; otherwise warn in Event log and use the normal client.
- Pause / Cancel → cancel in-flight parts and `AbortMultipartUpload`; Resume restarts from zero.
- Existing key detected with `HeadObject` before start → conflict prompt (see Conflicts).
- Known server bug: `rclone serve s3` answers CreateMultipartUpload with the root element `InitiateMultipartUpload` instead of `InitiateMultipartUploadResult` (rclone/rclone#10474), which aws-sdk-rust rejects; multipart uploads to such servers fail until rclone is fixed.

### Download (FIL-3, TRF-4, TRF-5, TRF-6, TRF-9)

0. Local path = `target_dir` + the key relative to the listed folder (`root`). Every key segment is made safe identically on all OSes (NFR-7): `<>:"\|?*` and control characters → `_`, trailing dots/spaces → `_` (so `.`/`..` can never escape `target_dir`), empty segments → `_`, Windows device names (`CON`, `COM1`, …) get a `_` prefix. Folder markers (keys ending in `/`) are skipped. A second task for a local path that an unfinished task already targets is skipped with a warning.
1. Target already exists → conflict prompt (see Conflicts).
2. `HeadObject` → size + ETag.
3. Temp file `<target>.s3ops-part`, pre-allocated with `File::set_len(size)`. It is kept only when the journaled ETag, size and the part file length all still match; otherwise the download starts from zero with a warning.
4. size ≥ `download.multithread_threshold_mib` → chunks of `download.chunk_size_mib`; otherwise a single chunk. The chunk size is journaled, so a resumed download keeps its chunk layout after a settings change.
5. Each missing chunk (≤ `download.ranges_per_file` at once): `GetObject` with `range = bytes=a-b` and `if_match = etag`; the body is streamed, throttled per frame by the download limiter and written with `platform::write_at` (§10a) inside `spawn_blocking` in pieces of ≤ 1 MiB, so buffered data stays ≤ concurrent files × ranges × 1 MiB (NFR-3). A failed attempt's bytes are subtracted from progress and the whole chunk is retried (TRF-7).
6. Chunk written → `sync_data`, then recorded as done in the journal, so a journaled chunk is always on disk.
7. All chunks done → rename temp → target, replacing it only when Overwrite was chosen; a target that appeared meanwhile otherwise ends the task as Skipped.
8. `412 PreconditionFailed` / `416` during a run → ETag/size changed → discard chunk rows, restart from zero (at most 3 times per run), log a warning.
- Pause keeps the part file and finished chunks. Cancel discards both (part file deleted, chunk rows cleared), so Retry starts from zero.
- Folder downloads list `ListObjectsV2` without delimiter one page at a time and enqueue each page's objects as it arrives.

### Journal

`transfers.db` in `ProjectDirs::data_dir()` (`AppPaths::journal_file`), WAL mode. Only downloads are journaled (upload resume is out of scope, TRF-10).

```sql
CREATE TABLE tasks (
  id INTEGER PRIMARY KEY,            -- = TaskId; new ids continue after MAX(id)
  kind TEXT, account_id TEXT, bucket TEXT, key TEXT,
  local_path TEXT,                   -- UTF-8; non-UTF-8 targets are rejected at enqueue
  size INTEGER, etag TEXT,
  chunk_size INTEGER,                -- NULL / 0 = not started
  state TEXT, error TEXT, created_at INTEGER
);
CREATE TABLE chunks (
  task_id INTEGER, idx INTEGER,      -- a row = chunk idx is on disk
  PRIMARY KEY (task_id, idx)
);
```

- Writes run on a dedicated `s3ops-journal` thread fed by a channel, so neither the GUI nor the tokio workers wait on SQLite. Task rows are written immediately; chunk rows are committed in batches every 1 s. Dropping `CoreHandle` stops the runtime, then joins the writer, which commits what it still holds.
- Completed downloads are deleted from the journal; Cancelled rows stay until Clear completed or the next start.
- At startup Completed/Cancelled rows are dropped, Queued/Running/Paused tasks load as Paused, Failed stays Failed, with their finished chunks shown as progress.
- A task keeps the `account_id` it was queued under. It runs with the active session when that is its account (so edited keys apply), else with the session it was queued with; a restored task whose account is not active fails with "Open the account this download belongs to, then resume it".

### Retry & progress (TRF-7, TRF-8)

- Own retry loop around each request: up to `network.max_retries`, delay = min(`retry_base_ms` × 2^n, `retry_max_ms`) with jitter, on network errors / 5xx / throttling. SDK retry disabled with `RetryConfig::standard().with_max_attempts(1)` to avoid double retries.
- Per-task `AtomicU64` bytes counter; a 100 ms ticker aggregates and emits `TaskProgress` (≤ 10 Hz); speed = 5 s sliding window; ETA = remaining / speed.

## 10. GUI layout

eframe ≥ 0.37 API: `App::ui(&mut self, ui, frame)`, panels via `egui::Panel::{top, bottom, left}` and `egui::CentralPanel`, dialogs via `egui::Modal`. Renderer: eframe default (wgpu).

- `Panel::top` — menu bar (Accounts, Buckets, Files, Bookmarks, Tools, Help).
- `Panel::left` — Bookmarks section (active account, collapsible) above the bucket tree (resizable).
- `Panel::bottom` — dock (resizable): Tasks, Properties, Headers, Event log as selectable-label tabs.
- `CentralPanel` — path bar with the ☆/★ bookmark toggle, search box, file table, pager bar (FIL-7), toolbar, status line.
- Bookmarks (FIL-8) are GUI-only: `Account::bookmarks`, edited through `Account::toggle_bookmark` and the Manage Bookmarks dialog, saved with `ConfigStore::save` right away (reverted in memory if the save fails). Edit Account starts from the stored account, so editing an account keeps its bookmarks.
- Keyboard: F5 refresh, Ctrl+U web URLs, Ctrl+P properties, Enter open, Backspace parent, Ctrl+A select all, Ctrl+F focus search, Ctrl+D bookmark / unbookmark the listed folder. Shortcuts use `egui::Modifiers::COMMAND`, so Ctrl maps to Cmd on macOS (NFR-7).
- Fonts (NFR-6): eframe's default `system_fonts` feature (`egui_system_font_provider`) asks the OS for a font covering any glyph egui's bundled fonts lack, through DirectWrite (Windows), CoreText (macOS) and fontconfig (Linux). No font paths are hard-coded.

## 10a. Platform abstraction (NFR-4, NFR-7)

Module `s3ops-core::platform`, `#[cfg]`-gated:

| fn | Windows | Linux / macOS |
|---|---|---|
| `write_at(file, buf, offset)` | `std::os::windows::fs::FileExt::seek_write`, looped until the buffer is fully written | `std::os::unix::fs::FileExt::write_all_at` |
| `secret_backend_available() -> bool` | always true | macOS true; Linux probes Secret Service over D-Bus |

Paths (`platform::AppPaths::resolve`): if the environment variable `S3OPS_HOME` is set, config is `$S3OPS_HOME/config/config.toml` and data is `$S3OPS_HOME/data` (portable use, tests). Otherwise `directories::ProjectDirs::from("dev", "s3ops", "s3ops")`:

| OS | Config dir |
|---|---|
| Windows | `%APPDATA%\s3ops\s3ops\config` |
| Linux | `~/.config/s3ops` |
| macOS | `~/Library/Application Support/dev.s3ops.s3ops` |

Packaging (`.github/workflows/release.yml`, the only GitHub workflow; it runs only when a `v*` tag is pushed, builds every package and publishes a GitHub Release with them; the release text is the `## vX.Y.Z` section of `docs/release_notes.md`, which must be added before tagging, otherwise the workflow fails before building):

| OS | Package | Notes |
|---|---|---|
| Windows | `s3ops-<ver>-windows-x86_64.zip` → `s3ops.exe` | `winresource` embeds `assets/icon.ico` (`crates/s3ops-gui/build.rs`); MSVC CRT linked statically (`.cargo/config.toml`, `+crt-static`) |
| Linux | `s3ops-<ver>-linux-x86_64.tar.gz` | linked against glibc 2.17 (Rust std's minimum) with `cargo zigbuild --target x86_64-unknown-linux-gnu.2.17` (zig 0.17.1, cargo-zigbuild 0.24.1); the job fails if the binary requires a newer glibc. X11, Wayland, xkbcommon and GPU libraries are loaded at runtime, so only libc/libm/libpthread/libdl are linked; binary + `packaging/linux/s3ops.desktop` + hicolor icons 16–512 px (`assets/linux/`) + `install.sh` (per-user install to `~/.local`; rebuilds the user icon cache and menu database, because GTK trusts a stale `icon-theme.cache` and would not find the new icon) |
| macOS | `s3ops-<ver>-macos-aarch64.zip` → `s3ops.app` | `cargo bundle --release` (cargo-bundle 0.12.0, no `--bin`: that switches to `[package.metadata.bundle.bin.<name>]`) with `[package.metadata.bundle]` in `crates/s3ops-gui/Cargo.toml`; `MACOSX_DEPLOYMENT_TARGET=12.0`; the job fails unless `Info.plist` has the identifier, icon and `LSMinimumSystemVersion` 12.0 |

Icons are scaled from `assets/logo.png` by `scripts/make_icons.py` (Pillow) into `assets/`; the window icon is `assets/icon.png`, compiled into the binary.

No CI runs on push or PR: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` (with rclone on PATH) are run locally before a push. Each tagged release builds on Windows, Linux and macOS runners, which catches platform-specific build breakage (NFR-7).

## 10b. Development environment & disk hygiene

Rust builds of this dependency set (aws-sdk-s3, egui) consume many GiB under `target/`. Space is reclaimed after every build/debug session.

Workspace `Cargo.toml` profiles:

```toml
[profile.dev]
debug = "line-tables-only"
# split-debuginfo = "unpacked" on non-Windows targets (set via .cargo/config.toml per target)

[profile.dev.package."*"]
debug = false
opt-level = 1        # deps compiled once, small, fast enough to drive aws-sdk

[profile.release]
lto = "thin"
codegen-units = 1
strip = true
panic = "abort"
```

Workflow:

- Day-to-day loop: `cargo check` / `cargo clippy` (no codegen). `cargo build` only when running the app. `cargo test -p <crate>` scoped to the crate being changed. `--release` only at milestone end.
- `scripts/claim_disk.ps1` (Windows; cmd.exe entry: `scripts/claim_disk.cmd`) runs after every build/compile/test job (see Containers below); it calls `scripts/reclaim.ps1 -Full`, which runs `cargo clean` and removes every build/test artifact under `target/` (debug + all target triples), then the Kiri steps. `scripts/reclaim.ps1` without `-Full` (Windows; cmd.exe entry: `scripts/reclaim.cmd`) and `scripts/reclaim.sh` (Linux/macOS, `--full` for the same full clean) are the conservative variants, run after every build/debug session and mandatory at the end of each milestone:
  1. Print `target/` size before.
  2. `cargo clean --release`.
  3. Delete `target/debug/incremental` and `target/debug/deps/*.pdb` older than the newest build.
  4. If `cargo sweep` is installed: `cargo sweep --time 3`.
  5. If `target/` is still > 5 GiB → `cargo clean`.
  6. Delete integration-test temp dirs under the OS temp dir matching `s3ops-test-*`.
  7. Print size after and the freed amount.
  `-DryRun` (both `.ps1` and `.cmd`) prints the sizes and the plan and deletes nothing.
- Optional once: `cargo install cargo-sweep`.
- Containers (Kiri on Windows): Kiri's Docker engine runs inside the `kiri` WSL2 distro, whose disk is the sparse file `%LOCALAPPDATA%\Kiri\wsl\kiri\ext4.vhdx`. `scripts/kiri_reclaim.ps1` is the single place that reclaims what containers take; `claim_disk.ps1` calls it and `reclaim.ps1 -Kiri` runs it directly. Measured facts, so no step here is wasted effort: pruning frees space **inside the guest only**; guest `wsl -d kiri -u root fstrim -v /` discarded 1 TiB and left the vhdx allocation unchanged; `wsl --manage kiri --set-sparse true` reclaimed only part (76 GB → 23 GB, the old blocks stayed); `diskpart compact vdisk` rejects a sparse vdisk, and switching sparse off first expands the file to its logical size (22 GB → 51 GB). Therefore the only reliable reclaim is recreating the vhdx, which is `kiri_reclaim.ps1`'s default: delete every container, image, volume, network and build-cache entry, stop `kiri-win.exe` (it would auto-restart the distro and the next step would fail with `WSL_E_DISTRO_NOT_STOPPED`), `wsl --terminate kiri`, `wsl --unregister kiri`, start `kiri-win.exe` again so Kiri rebuilds the distro (fresh vhdx ≈ 90 MB). `-Keep` does the same shrink with the content preserved: `wsl --export` → `--unregister` → `--import --version 2` (measured 76 GB → 357 MB, data intact; `--import` resets the distro's default user to root) and leaves the backup tar for the user to delete. `-PruneOnly` prunes inside the guest and keeps the engine up (no vhdx shrink), which is `claim_disk.ps1`'s default so the next build is not slowed down; `-SkipVolumes` keeps volumes, named and anonymous (`claim_disk.ps1 -Volumes` deletes them); `-Force` skips the confirmation; `-DryRun` (and `-WhatIf`) prints the plan. `-SkipDocker` on `claim_disk.ps1` skips all Kiri steps.
  Acceptance, in this order: the vhdx **allocated** size (`fsutil file queryallocranges`, cluster-aligned ranges summed; Explorer "Size" and `Get-Item .Length` keep the logical value and must not be used) close to `wsl -d kiri -- df -h /`; C: free space increased by the same amount; `docker version` reports the server and `docker context ls` marks `kiri` current. `kiri_reclaim.ps1` prints all of it.
- Linux/macOS containers: `scripts/reclaim.sh --docker` deletes every container, image, volume, network and build-cache entry of the local Docker engine. There the engine's data dir (`docker info --format '{{.DockerRootDir}}'`) is a normal directory on the host filesystem, so pruning does return the space, and the script prints `docker system df` plus `df -h` before and after.
- Toolchain note: on the development machine cargo lives at `%USERPROFILE%\.cargo\bin` (rustc 1.100.1, `stable-x86_64-pc-windows-msvc`); ensure it is on PATH (in Git Bash: `export PATH="$USERPROFILE/.cargo/bin:$PATH"`).

## 11. Error handling & logging (LOG-1, NFR-5)

- Core errors: `thiserror` enum `CoreError { Auth, NotFound, Denied, Network, Conflict, Io, Other }`, mapped from SDK errors. User-facing text = short message + S3 error code.
- Event log tab receives `Event::Log` for every failed S3 call and every task state change.
- Every Event log line passes through core's single emitter, which also writes it to the file log; every event carrying a failed request result (listing, search, properties, HeadObject, web URLs, presign, ListBuckets, test connection, opening an account) adds an error line "<what> failed: <error>"; the transfer manager logs every task state change ("Download <key>: Running") and every rename.
- `tracing` file log (`s3ops_core::logging::init`, installed by the GUI at startup), daily rolling `data_dir/logs/s3ops.YYYY-MM-DD.log`, the last 14 files kept. A redaction helper renders access keys as first 4 chars + `****`; secret keys and master passwords are never formatted (wrapped in types without `Debug`/`Display`).

## 12. Testing strategy

- **Unit**: URL builder/encoding; part-size calculation (incl. 5 TiB object → ≤ 10000 parts); chunk planning; glob matcher; journal resume logic; config round-trip; master-password encrypt/decrypt + wrong password.
- **Settings**: validation rejects out-of-range values per the SET-1 table; config round-trip keeps every key.
- **Local integration** (default `cargo test`): spawn `rclone serve s3 --auth-key s3ops,s3opssecret --addr 127.0.0.1:<free port> <tempdir>` with an `S3 Compatible` + path-style account. Cover list, search, upload (small), download (multi-range, folders), resume after a simulated kill mid-download (drop the core, restart on the same journal → identical bytes), ETag-change restart, cancel discarding data, conflicts (Overwrite / Skip / Rename / Apply to all, uploads and downloads), settings applied to later files. The file log has its own test binary (`tests/logging.rs`, the logger is process-global). Skip with a message if `rclone` is not on PATH.
- **Pagination**: seed 2,500 keys under one prefix on the rclone server with `list_page_size = 1000` → pages of 1000 / 1000 / 500; Next/Prev return identical page contents; `has_more = false` on page 3.
- **SFTP** (`tests/sftp.rs`, Unix only, default `cargo test`): against a private `sshd` on 127.0.0.1 (key, agent and ssh-config logins, listing, moves, uploads, downloads, resume through a proxy that cuts the connection, restart) and `rclone serve sftp` (password login, deletes). `sshd` serves the real file system, so deletes are only tested against rclone, whose root is a temporary folder; the rules against deleting the root or through symlinks have unit tests. Skipped when the programs are missing.
- **GUI**: one test draws the real window without a display (SFTP account, edit and import dialogs).
- **Live AWS** (ignored by default; `cargo test -- --ignored live_`): reads `S3OPS_TEST_ACCESS_KEY`, `S3OPS_TEST_SECRET_KEY`, `S3OPS_TEST_BUCKET` (= `acrotech-images`), `S3OPS_TEST_REGION` (= `us-west-1`) from the environment. Covers list buckets, list prefix, bucket props, web-URL public check. Writes only under `s3ops-test/<uuid>/` and deletes it at the end.
- Credentials never appear in docs, tests or repo files; only the env var names above.

## 13. Milestones

Each milestone ends with running `scripts/reclaim.ps1` / `scripts/reclaim.sh` (§10b).

| Milestone | Scope | Requirement IDs |
|---|---|---|
| M0 | Workspace, profiles and reclaim scripts (§10b), config, secrets, platform module (`s3ops-gui` and `events.rs` start in M1) | ACC-6, SET-1 (config model), NFR-4, NFR-5, NFR-7 |
| M1 | Accounts UI, bucket tree, paged listing, system font fallback, `events.rs` + core service | ACC-1, ACC-2, ACC-3, ACC-4, ACC-5, BKT-1, BKT-3, FIL-1, FIL-7, NFR-1, NFR-2, NFR-6, NFR-8 |
| M2 | Bucket properties, object Properties/Headers, web URLs, search | BKT-2, FIL-4, FIL-5, FIL-6 |
| M3 | Transfer engine + uploads | FIL-2, TRF-1, TRF-2, TRF-3, TRF-7, TRF-8, TRF-10, NFR-3 |
| M4 | Downloads + resume | FIL-3, TRF-4, TRF-5, TRF-6 |
| M5 | Polish: Options dialog, conflicts, Event log, packaging per OS, tag-triggered release workflow | SET-1, TRF-9, LOG-1, NFR-4, NFR-7 |
