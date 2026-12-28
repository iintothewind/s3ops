# s3ops — Requirements

## 1. Purpose & scope

s3ops is a desktop GUI client for Amazon S3, S3-compatible object storage and SFTP servers, modeled on S3 Browser. It is written in Rust and targets three first-class platforms:

| Platform | Minimum | Architectures | Notes |
|---|---|---|---|
| Windows | Windows 10 | x86_64 | |
| Linux | glibc 2.17+ (e.g. CentOS/RHEL 7, Ubuntu 14.04, Debian 8 or newer) | x86_64 | X11 and Wayland |
| macOS | macOS 12 | aarch64 (Apple silicon) | |

Storage back ends: AWS S3 (all regions), S3-compatible endpoints (custom endpoint, path-style addressing) and SFTP over SSH (§3.6).

In scope: account management; read-only bucket browsing and properties; object listing, upload, download, search and web URLs; a transfer queue with parallel, multipart/accelerated uploads and multi-threaded, resumable downloads.

Out of scope: bucket create/delete and any bucket configuration writes, ACL/policy editing, CloudFront, IAM, object versions, mounting as a drive; for SFTP: jump hosts (`ProxyJump`, `ProxyCommand`), one-time codes, copying on the server, changing permissions or owners.

## 2. Glossary

| Term | Meaning |
|---|---|
| Account | A named set of credentials plus connection options (endpoint, region, TLS, addressing style, acceleration). |
| Endpoint | Host serving the S3 API, e.g. `s3.amazonaws.com` or a self-hosted S3-compatible server. |
| Prefix ("folder") | Common key prefix ending with `/`; S3 has no real folders. |
| Object | A stored key with data and metadata. |
| Task | One file transfer (upload or download) in the queue. |
| Part / chunk | A byte range of a file transferred independently: a multipart-upload *part* or a ranged-GET download *chunk*. |
| Transfer Acceleration | AWS feature routing requests through `<bucket>.s3-accelerate.amazonaws.com` edge locations; must be enabled per bucket. |
| Presigned URL | Time-limited URL signed with the account's credentials granting access to a private object. |

## 3. Functional requirements

Each requirement has an ID, a statement and an acceptance criterion (AC). "Configurable via SET-1" means the value is a setting in the SET-1 table; the default given is the SET-1 default.

### 3.1 Accounts

- **ACC-1 Add account.** Dialog fields:
  - Display name — unique, non-empty.
  - Account type — `Amazon S3` | `S3 Compatible` | `SFTP (SSH)`; the fields below are for S3, those of SFTP are in SFT-1.
  - Access Key ID.
  - Secret Access Key — masked, with show/hide toggle.
  - Default region — default `us-east-1`.
  - Endpoint — default `s3.amazonaws.com`; editable only for `S3 Compatible`.
  - Use SSL/TLS — default on.
  - Path-style addressing — default off; default on for `S3 Compatible`.
  - Use Transfer Acceleration — default off.
  - Encrypt keys with master password — default off.

  AC: saving with an empty or duplicate name, or empty keys, is blocked with an inline message; a saved account appears in the Accounts menu and Manage Accounts list.
- **ACC-2 Edit account.** All ACC-1 fields are editable. AC: changes are persisted and used by the next request.
- **ACC-3 Remove account.** Requires a confirmation dialog; deletes the stored secret. AC: after removal the account is absent from config and its secret is absent from the OS credential store / config file.
- **ACC-4 Switch account.** The Accounts menu lists accounts with shortcuts Ctrl+Alt+1..9 (Cmd+Alt on macOS); the last-used account is remembered across restarts. AC: restarting the app opens the previously active account.
- **ACC-5 Test connection.** A "Test connection" button in the Edit Account dialog runs ListBuckets. AC: shows "OK" or the S3 error message without saving.
- **ACC-6 Secret storage.** Secrets are never written to disk in plaintext. Default store = OS credential store; optional master-password encryption; the master password is asked once per session on first use of such an account. AC: grepping config and data files for the secret finds nothing; a wrong master password re-prompts.

### 3.2 Buckets (read-only)

- **BKT-1 List buckets** of the active account in the left tree, sorted by name; F5 refreshes. AC: list matches ListBuckets output.
- **BKT-2 Bucket properties** dialog (Ctrl+P) showing: name, creation date, region, versioning status, transfer acceleration status, default encryption, public access block settings, policy status (is public), tags, CORS rules (raw), lifecycle rules (raw), website configuration, logging target. Each property loads independently; "Not configured" and "Access denied" are displayed per field and never fail the whole dialog. AC: a bucket with no tags and a denied policy-status call still shows all other fields.
- **BKT-3 Automatic region detection.** Buckets in any region are browsable without user action. AC: a bucket in `us-west-1` opens from an account whose default region is `us-east-1`.

### 3.3 Files

- **FIL-1 List objects** under a prefix with delimiter `/`; folders first, then files. Columns: Name, Size (human readable, 2 decimals, binary units labeled like S3 Browser, e.g. `444.02 MB`), Type (by extension), Last Modified (local time `YYYY-MM-DD HH:MM:SS`), Storage Class. A `..` row navigates to the parent; double-click a folder to enter; the path bar is editable; columns are sortable. Status line: `N files (X MB) and M folders on this page`. AC: listing matches `ListObjectsV2` output for the prefix.
- **FIL-7 Paginated listing.** S3 Browser freezes when loading huge prefixes; s3ops must not. A prefix is shown one page at a time.
  - Page size configurable via SET-1 (`general.list_page_size`, default 1000, 100–10000). A UI page larger than 1000 is filled by consecutive `ListObjectsV2` calls with `max-keys=1000`.
  - Pager bar under the table: `◀ Prev | Page N | Next ▶`, plus "Items A–B" and a "more available" indicator. No total count is shown (S3 cannot provide it without a full scan).
  - Prev is instant: pages are cached in memory, at most the last 20 pages per prefix; older pages are re-fetched using the stored continuation token.
  - Sorting and the mode-A filter (FIL-4) apply to the current page only; a tooltip states this.

  AC: opening a prefix with ≥ 1,000,000 keys shows page 1 within one request round trip; UI frame time stays < 50 ms during loads; navigating away cancels in-flight requests.
- **FIL-8 Bookmarks.** Folder locations (`bucket/prefix`) can be bookmarked per account so deep prefixes open in one click.
  - Toggle: a ☆/★ button at the right of the path bar and Ctrl+D (Cmd+D on macOS) add a bookmark for the listed folder, or remove it when it exists. Bookmarks → "Bookmark this folder" / "Remove bookmark" does the same.
  - Open: the Bookmarks menu and a "Bookmarks" section above the bucket list show the active account's bookmarks (hover shows `bucket/prefix`); one click lists that folder.
  - Manage: Bookmarks → Manage bookmarks… renames, reorders and deletes; changes apply on Save, Cancel discards them.
  - A new bookmark is named after the folder (last prefix segment, or the bucket for its root); a blank name falls back to that.
  - Bookmarks are stored in `config.toml` with their account, survive restarts and are removed with the account. No S3 request is made until a bookmark is opened.

  AC: bookmarking `p/a/b/c/`, restarting the app and clicking the bookmark lists `p/a/b/c/`; pressing Ctrl+D there again removes it.
- **FIL-2 Upload.** Toolbar `Upload ▾` → "Files…" / "Folder…", plus drag-and-drop from the OS file manager onto the file list. Uploads go into the current prefix preserving relative folder structure; each file is one task in the queue. AC: uploading folder `a/` containing `b/c.txt` into prefix `p/` creates key `p/a/b/c.txt`.
- **FIL-3 Download.** Selected files and folders (folders expanded recursively) → choose a local target directory (the dialog opens in `download.default_dir`) → one task per object, preserving relative paths under the selection root. Folder expansion is paged in the background (tasks appear as pages arrive) so a huge folder never blocks the UI. AC: downloading folder `p/a/` to `D:\x` creates `D:\x\a\b\c.txt`.
- **FIL-4 Search.** A text box over the file list with two modes:
  - Mode A "filter current listing": instant, case-insensitive substring on the current page.
  - Mode B "recursive search" under the current prefix: server-side listing without delimiter plus client-side match on the key; supports substring and `*`/`?` wildcards; results stream into the table with the full key shown; cancellable; shows count scanned / matched; stops automatically at `general.search_max_results` matches (default 10000, configurable via SET-1) with message "Result limit reached — refine the pattern".

  AC: searching `*.mp4` under a prefix returns exactly the `.mp4` keys below it.
- **FIL-5 Web URL** (Ctrl+U on selection). For each selected object produce the public URL `https://<bucket>.s3.<region>.amazonaws.com/<url-encoded key>` (virtual-host style), or `https://<endpoint>/<bucket>/<key>` for path-style accounts. Public accessibility is checked with an anonymous `HEAD` on that URL: a 2xx response → "Public"; anything else (403, other status, network error) → "Blocked", with the reason on hover. The same status is shown in the status bar for a single selected file. The dialog lists URL + status with a "Copy all" button; for non-public objects it offers "Generate presigned URL" with expiry (default 1 h via `general.presign_expiry_s`, max 7 days). AC: a presigned URL downloads the object with an anonymous HTTP client.
- **FIL-6 Object details.** Bottom-dock tabs Properties (key, size, ETag, last modified, storage class, content-type, user metadata from HeadObject) and Headers (raw HeadObject headers). Read-only. AC: values match HeadObject.

### 3.4 Transfers

- **TRF-1 Unified task queue** (Tasks tab). Columns: Task, Size, %, Progress bar, Status, Speed, ETA. Filter tabs: Running / Queued / Stopped / Failed / Completed / All. Per-task Pause / Resume / Cancel / Retry; global Start All / Stop All / Cancel All / Clear completed. AC: each control changes task state as labeled.
- **TRF-2 Parallel upload.** N files upload concurrently; N configurable via SET-1 (`upload.concurrent_files`, default 4). AC: with N=4 and 10 queued files, exactly 4 are Running.
- **TRF-3 Accelerated upload.** Files ≥ the multipart threshold (`upload.multipart_threshold_mib`, default 16 MiB, configurable via SET-1) use multipart upload with M concurrent parts per file (`upload.parts_per_file`, default 4, configurable via SET-1). Part size = max(`upload.part_size_mib` (default 5 MiB), ceil(size / 10000) rounded up to a whole MiB). If the account option "Use Transfer Acceleration" (or `upload.use_acceleration` when the account does not set it) is on and the bucket's accelerate status is `Enabled`, requests go to `<bucket>.s3-accelerate.amazonaws.com`; otherwise a warning is written to the Event log and the normal endpoint is used. AC: a 5 TiB object plans ≤ 10000 parts.
- **TRF-4 Download queue.** N files download concurrently (`download.concurrent_files`, default 3, configurable via SET-1); others wait Queued in FIFO order.
- **TRF-5 Multi-threaded download.** Objects ≥ `download.multithread_threshold_mib` (default 16 MiB) are split into ranged GETs of `download.chunk_size_mib` (default 8 MiB) with K concurrent ranges per file (`download.ranges_per_file`, default 4); all configurable via SET-1.
- **TRF-6 Resumable download.** Pause, app crash or network failure keeps partial data; Cancel discards it (Retry starts from zero). On Resume — or at next app start, where unfinished tasks are restored in Paused state — only missing chunks are fetched. If the remote object's ETag or size changed, the partial file is discarded and the download restarts from zero (logged). AC: killing the app mid-download and resuming yields a file with the same SHA-256 as the object.
- **TRF-7 Retries.** Each request is retried on network errors, 5xx and throttling with exponential backoff; max retries (`network.max_retries`, default 5), base delay (`network.retry_base_ms`, default 1 s) and max delay (`network.retry_max_ms`, default 30 s) are configurable via SET-1. After the last retry the task becomes Failed with the error text; Retry re-queues it.
- **TRF-8 Progress.** Speed = moving average over the last 5 s; UI progress refresh ≤ 10 Hz.
- **TRF-9 Conflicts.** Download target exists and is complete → ask once per batch: Overwrite / Skip / Rename (`name (1).ext`) with "Apply to all". Upload key already exists → same three choices (Rename appends ` (1)` before the extension).
- **TRF-10 Upload cancel.** Cancelling an in-progress multipart upload calls AbortMultipartUpload. Upload resume across restarts is out of scope (an interrupted upload restarts from zero).

### 3.5 Logging & settings

- **LOG-1 Event log.** Event log tab with timestamped info / warn / error lines for every failed S3 call and every task state change; also written to a rolling file log.
- **SET-1 Settings.** Settings dialog (Tools → Options) with tabs General / Upload / Download / Network. Every transfer parameter is configurable, validated on input (out of range → field turns red and Save is disabled), persisted, and applied to files started after Save (running files keep their parameters).

  | key | default | range |
  |---|---|---|
  | `upload.concurrent_files` | 4 | 1–32 |
  | `upload.parts_per_file` | 4 | 1–32 |
  | `upload.multipart_threshold_mib` | 16 | 5–5120 |
  | `upload.part_size_mib` | 5 | 5–5120 (auto-raised so parts ≤ 10000) |
  | `upload.use_acceleration` | false (global default; account flag overrides when set) | bool |
  | `download.concurrent_files` | 3 | 1–32 |
  | `download.ranges_per_file` | 4 | 1–32 |
  | `download.multithread_threshold_mib` | 16 | 1–5120 |
  | `download.chunk_size_mib` | 8 | 1–1024 |
  | `download.default_dir` | home dir | path |
  | `network.max_retries` | 5 | 0–20 |
  | `network.retry_base_ms` | 1000 | 100–60000 |
  | `network.retry_max_ms` | 30000 | 1000–300000 |
  | `network.connect_timeout_s` | 10 | 1–120 |
  | `network.read_timeout_s` | 60 | 5–600 |
  | `network.upload_limit_kibps` | 0 (= unlimited) | 0–10^7 |
  | `network.download_limit_kibps` | 0 (= unlimited) | 0–10^7 |
  | `general.list_page_size` | 1000 | 100–10000 |
  | `general.search_max_results` | 10000 | 100–1000000 |
  | `general.presign_expiry_s` | 3600 | 1–604800 |

  AC: entering `0` for `upload.concurrent_files` disables Save; a saved value survives restart.

### 3.6 SFTP

An SFTP account shows the server's file system instead of buckets. Requirements of §3.1–3.5 apply unless stated otherwise here.

- **SFT-1 Logins.** Three ways to log in, chosen in the Edit Account dialog; every one also has a start folder (default: the home folder):
  - *User name and password* (host, port, user, password), including servers that ask for the password through keyboard-interactive.
  - *Private key file* (host, port, user, key file, optional passphrase). Only the path of the key is stored. An encrypted key without a stored passphrase works if the SSH agent holds it.
  - *Host from `~/.ssh/config`*: only the alias is stored. `HostName`, `Port`, `User`, `IdentityFile`, `IdentitiesOnly`, `IdentityAgent`, `HostKeyAlias`, `Include`, `Host` patterns and simple `Match` blocks are read anew for every connection. Keys come from the SSH agent and the key files.

  Passwords and passphrases are stored as in ACC-6. AC: each login opens the start folder; a wrong password, an encrypted key without passphrase and a host behind a proxy each give a message that names the problem.
- **SFT-2 Import.** Accounts → "Import from SSH config…" lists the hosts of `~/.ssh/config`; the chosen ones become accounts of the third kind. Hosts that need a proxy are listed but cannot be chosen. AC: an imported host opens without entering anything when `ssh <alias>` does so with a key.
- **SFT-3 Host keys.** A server's key must be listed in `~/.ssh/known_hosts` or have been accepted in s3ops; otherwise its SHA-256 fingerprint is shown and nothing is sent until the user accepts it. Accepted keys go to s3ops' own `known_hosts` in the data folder; files in `~/.ssh` are never written. A changed or revoked key is refused without a way to click past it. AC: after accepting once, no further prompt; a changed key fails with a message naming the file.
- **SFT-4 Files.** Listing (paged, FIL-7), filter and recursive search, New folder, Rename, Delete, Properties (size, times, permissions, UID/GID, symlink target). The Storage Class column shows permissions. Rename and Cut & Paste use the server's rename, move folders as a whole and never replace anything. Names may contain any character except `/` and control characters. Symlinks: a link to a folder opens like a folder; recursive search and folder downloads do not descend into linked folders; Delete removes the link, never its target. AC: deleting a folder that contains a link leaves the linked folder intact.
- **SFT-5 Uploads.** Data goes to a temporary file next to the target, which is renamed when complete. Overwrite keeps the old file's permissions and writes through a symlink. An interrupted upload starts over; Cancel removes the temporary file. AC: the target name never shows a partial file.
- **SFT-6 Downloads.** One stream per file, several files at once (TRF-4). Resume as in TRF-6, with size and modification time in place of the ETag. AC: a connection lost mid-download continues from the last finished chunk.
- **SFT-7 Not available for SFTP:** bucket properties, web URLs and presigned URLs, response headers, Copy (Cut works), Transfer Acceleration and the multipart settings. The controls are hidden or disabled.

## 4. Non-functional requirements

- **NFR-1** The UI never blocks on network or disk I/O; all I/O runs off the UI thread.
- **NFR-2** Startup to visible window < 1 s.
- **NFR-3** Memory bounded: buffered transfer data ≤ (concurrency × chunk size × 2).
- **NFR-4** Single self-contained binary per OS: `s3ops.exe` (Windows), `s3ops` (Linux), `s3ops.app` bundle (macOS); no runtime besides OS libraries.
- **NFR-5** No secret in logs; access keys are redacted to their first 4 characters + `****`.
- **NFR-6** HiDPI and CJK file names render correctly on all three OSes (system CJK font fallback).
- **NFR-7** Cross-platform parity: every functional requirement behaves identically on Windows, Linux and macOS. Platform differences are confined to the secret-storage backend, font paths, file dialogs, positioned file writes and config/data directories. Shortcuts use Cmd instead of Ctrl on macOS.
- **NFR-8** Listing and search memory bounded: one page in view + ≤ 20 cached pages per prefix; search results capped by `general.search_max_results`.

## 5. UI layout

Main window (mirrors S3 Browser):

```
+----------------------------------------------------------------------------------+
| Accounts  Buckets  Files  Bookmarks  Tools  Help                                 |
+------------------------+---------------------------------------------------------+
| [Refresh]              | Path: [ acrotech-images/<uuid>/content/video/        ] |
|                        | Search: [__________] (o) filter page  ( ) recursive     |
| > bucket-a             +---------------------------------------------------------+
| > bucket-b             | Name          | Size      | Type | Last Modified       | Storage Class |
| v bucket-c             | ..            |           |      |                     |               |
|                        | 20261207/     |           | Folder |                     |               |
|                        | clip01.mp4    | 14.32 MB  | MP4  | 2026-12-07 10:21:03 | STANDARD      |
|                        | ...           |           |      |                     |               |
|                        +---------------------------------------------------------+
|                        | ◀ Prev | Page 1 | Next ▶   Items 1–1000  (more available) |
|                        | [Upload ▾] [Download] [Refresh]                         |
|                        | 31 files (444.02 MB) and 0 folders on this page          |
+------------------------+---------------------------------------------------------+
| [Tasks] [Properties] [Headers] [Event log]                                       |
| Running | Queued | Stopped | Failed | Completed | All                            |
| Task             | Size     | %   | Progress      | Status  | Speed     | ETA     |
| clip01.mp4       | 14.32 MB | 42% | #####.......  | Running | 8.1 MB/s  | 0:01    |
| [Start All] [Stop All] [Cancel All] [Clear completed]                            |
+----------------------------------------------------------------------------------+
```

Dialogs:

| Dialog | Opened from | Content |
|---|---|---|
| Manage Accounts | Accounts → Manage accounts… (Ctrl+Alt+M) | Table `Account Name | Account Type`; Add / Import from SSH config / Edit / Delete; Save changes / Cancel |
| Edit Account | Add / Edit in Manage Accounts; Accounts → Add new account… (Ctrl+Alt+N) | ACC-1 fields; Test connection (ACC-5) |
| Import from SSH config | Accounts → Import from SSH config… | Hosts with address and state; Import / Cancel (SFT-2) |
| Unknown server | First connection to an SFTP server | Host, key type, SHA-256 fingerprint; Trust and connect / Cancel (SFT-3) |
| Unlock | First use of a master-password account | Master password field; "Wrong password" on failure |
| Bucket Properties | Buckets → Properties… (Ctrl+P) | BKT-2 fields, one row each |
| Web URLs | Files → Generate Web URLs… (Ctrl+U) | URL + Public/Blocked per object; Copy all; Generate presigned URL + expiry |
| Manage Bookmarks | Bookmarks → Manage bookmarks… | Name / `bucket/prefix` per bookmark; ↑ ↓ ✕; Save / Cancel |
| Options | Tools → Options | SET-1 tabs General / Upload / Download / Network |
| Conflict prompt | Transfer conflict (TRF-9) | Path; Overwrite / Skip / Rename; Apply to all |

## 6. Traceability

| User ask | Requirement IDs |
|---|---|
| Accounts: add / edit / remove | ACC-1, ACC-2, ACC-3, ACC-4, ACC-5, ACC-6 |
| Buckets: read-only list, properties | BKT-1, BKT-2, BKT-3 |
| Files: list, upload, download, search, web URL | FIL-1, FIL-2, FIL-3, FIL-4, FIL-5, FIL-6 |
| Folder bookmarks | FIL-8 |
| SFTP: password, private key, `~/.ssh/config` import | SFT-1, SFT-2, SFT-3, SFT-4, SFT-5, SFT-6, SFT-7 |
| Upload: multiple files, accelerated, parallel | FIL-2, TRF-2, TRF-3, TRF-10 |
| Download: multi-file queue, multi-threaded, resumable | TRF-4, TRF-5, TRF-6 |
| Transfer queue, retries, progress, conflicts | TRF-1, TRF-7, TRF-8, TRF-9 |
| Windows / Linux / macOS | NFR-4, NFR-6, NFR-7 |
| Huge listings paginated, no UI freeze | FIL-7, NFR-1, NFR-8 |
| All transfer parameters configurable | SET-1 |
| Diagnostics | LOG-1, NFR-5 |
| Responsiveness & resources | NFR-1, NFR-2, NFR-3 |
