# s3ops — Release notes

Newest release first. Before pushing a `vX.Y.Z` tag, add a `## vX.Y.Z — YYYY-MM-DD` section here: the release workflow (`.github/workflows/release.yml`) publishes that section as the GitHub Release text and fails if the section is missing.

## v0.7.0 — 2026-12-27

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.7.0-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc 2.17+, X11 / Wayland) | `s3ops-v0.7.0-linux-x86_64.tar.gz`: binary, `.desktop` entry, icons; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.7.0-macos-aarch64.zip`: `s3ops.app` |

### Added

- **SFTP accounts.** Browse, search, upload, download, rename, move and delete files on a server over SSH, with the same task queue, bookmarks and settings as for S3. Log in with a password, a private key file (with or without passphrase), or a host from `~/.ssh/config`, including keys held by the SSH agent.
- **Import from SSH config.** Accounts → "Import from SSH config…" turns hosts of `~/.ssh/config` into accounts. Later changes to that file apply on the next connection.
- **Host key check.** Servers missing from `~/.ssh/known_hosts` are connected to only after you confirm their fingerprint; a changed key is refused. s3ops never writes to `~/.ssh`.
- **Resumable SFTP downloads.** A lost connection or a restart continues where the download stopped. Uploads appear under their name only when complete; an interrupted upload starts over.

Not supported for SFTP: jump hosts (`ProxyJump`, `ProxyCommand`), one-time codes, and Copy & Paste (Cut & Paste works).

### Changed

- **Download in the right-click menu** of the file list, for one or several files and folders.
- The download dialog opens in your home folder instead of Downloads, unless Tools → Options → Download sets another folder.
- **New app icon** on all platforms.
- The clipboard is cleared when you switch accounts, so a cut or copied selection can no longer be pasted into a same-named bucket of another account.

## v0.6.0 — 2026-12-26

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.6.0-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc 2.17+, X11 / Wayland) | `s3ops-v0.6.0-linux-x86_64.tar.gz`: binary, `.desktop` entry, icons; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.6.0-macos-aarch64.zip`: `s3ops.app` |

### Changed

- **Default upload part size 5 MiB** (was 8 MiB). A failed part now resends at most 5 MiB instead of 8 MiB; the minimum stays 5 MiB, as S3 requires for every part but the last. Existing `upload.part_size_mib` settings are unchanged.
- **Upload retry reasons in the Event log.** Each retry now logs why the previous attempt failed (HTTP status and reason), so a progress rollback after a failed part shows what went wrong.

### Fixed

- **File list now refreshes after a delete while an upload is running.** Previously the list stayed stale until the upload finished; it now refreshes when the delete batch drains, and again when each upload completes. A pending refresh is also no longer lost while search results are shown.

## v0.5.0 — 2026-12-09

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.5.0-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc 2.17+, X11 / Wayland) | `s3ops-v0.5.0-linux-x86_64.tar.gz`: binary, `.desktop` entry, icons; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.5.0-macos-aarch64.zip`: `s3ops.app` |

### New

- **New folder.** Right-click the empty space below the file list, or use the new toolbar button, to create a folder in the listed location. The name may be nested: `a/b/c` creates all missing levels (`mkdir -p` style, zero-byte folder markers only where needed). If the target already holds any object, nothing is written and the listing stays unchanged. Names accept letters (any script, so Chinese works), digits, `-`, `_` and `.`, with `/` separating levels; anything else — spaces, `?`, `%`, `#`, control characters, `.`/`..` segments — is refused in the dialog before a single request goes out.
- **Rename.** Right-click → Rename… (or F2) renames one selected file or folder after asking for the new name. Files move server-side like Copy & Cut; folders move every object below them, so progress shows up in the task list and survives pauses/cancels the same way pastes do. Renaming to the current name is refused, as is a destination that already exists.

## v0.4.0 — 2026-12-09

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.4.0-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc 2.17+, X11 / Wayland) | `s3ops-v0.4.0-linux-x86_64.tar.gz`: binary, `.desktop` entry, icons; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.4.0-macos-aarch64.zip`: `s3ops.app` |

### New

- **Office-style theme.** A Fluent-inspired look with the Inter font (bundled) and a refined light and dark palette, including softer buttons, headers, tables and menus. Choose System / Light / Dark under Options → General; "System" follows the OS setting (default). The choice is stored in `config.toml` (`[general] theme`) and applies immediately after Save.
- **Toolbar.** A new icon toolbar above the file list: Upload ▾, Download, Copy, Cut, Paste, Delete, Refresh, Web URLs, Bucket properties and Options — the same actions as the context menu, with shortcut hints on hover and disabled states kept in sync. The duplicate buttons in the status line were removed; that row now shows only status text.
- **Explorer-style bucket sidebar.** Buckets are full-width navigation rows with an accent-coloured icon, 26 px clickable height and whole-row highlight on hover/selection; bookmarks use a gold star for both "add bookmark" (path bar) and the list.

### Changed

- Emoji icons replaced by Phosphor vector icons throughout (menu, tasks, table sort arrows, file/folder badges), so they render consistently instead of as system emoji squares.
- Uniform row heights in the file table and task list; status colours follow the active theme.

### Note

- The new `[general] theme` key is ignored by older s3ops versions and dropped if an older version saves the configuration, so go back to v0.3.x only before relying on a specific theme setting.

## v0.3.0 — 2026-12-07

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.3.0-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc 2.17+, X11 / Wayland) | `s3ops-v0.3.0-linux-x86_64.tar.gz`: binary, `.desktop` entry, icons; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.3.0-macos-aarch64.zip`: `s3ops.app` |

### New

- **Folder bookmarks.** Press ☆ at the right of the path bar (or Ctrl+D / Cmd+D) to bookmark the folder you are in; press it again to remove the bookmark. Bookmarks appear above the bucket list and in the new Bookmarks menu, and open the folder in one click. Bookmarks → Manage bookmarks… renames, reorders and deletes them. Bookmarks belong to the account and are kept across restarts.

### Note

- Bookmarks are stored in `config.toml`. Older s3ops versions ignore them and drop them if they save the configuration, so do not go back to v0.2.x after adding bookmarks.

## v0.2.3 — 2026-12-07

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.2.3-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc 2.17+, X11 / Wayland) | `s3ops-v0.2.3-linux-x86_64.tar.gz`: binary, `.desktop` entry, icons; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.2.3-macos-aarch64.zip`: `s3ops.app` |

### Fixed

- Linux: the s3ops icon was missing from the application menu and file manager when another app had already created a user icon cache. `install.sh` now rebuilds the icon cache and the menu database, and installs icons in all standard sizes (16–512 px).
- Linux: s3ops is listed once in the application menu (Network) instead of possibly twice.

## v0.2.2 — 2026-12-07

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.2.2-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc 2.17+, X11 / Wayland) | `s3ops-v0.2.2-linux-x86_64.tar.gz`: binary, `.desktop` entry, icon; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.2.2-macos-aarch64.zip`: `s3ops.app` |

### Fixed

- Hybrid graphics (integrated + discrete GPU): s3ops rendered on the discrete GPU while the desktop is drawn by the integrated one, which could freeze the display or blank the screen on Linux/X11 with NVIDIA. s3ops now prefers the integrated GPU; machines with only one GPU are unaffected. Set `WGPU_POWER_PREF=high` to force the discrete GPU.

## v0.2.1 — 2026-12-07

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.2.1-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc 2.17+, X11 / Wayland) | `s3ops-v0.2.1-linux-x86_64.tar.gz`: binary, `.desktop` entry, icon; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.2.1-macos-aarch64.zip`: `s3ops.app` |

### Fixed

- Linux: the v0.2.0 binary required glibc 2.43 and failed to start on most distributions (`GLIBC_2.43' not found`). It is now built against glibc 2.17 and runs on CentOS/RHEL 7, Ubuntu 14.04, Debian 8 and every newer glibc distribution. No other changes.

## v0.2.0 — 2026-12-07

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.2.0-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc, X11 / Wayland) | `s3ops-v0.2.0-linux-x86_64.tar.gz`: binary, `.desktop` entry, icon; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.2.0-macos-aarch64.zip`: `s3ops.app` |

### New

- The status bar shows the web URL of the selected file, with a Copy button and its anonymous access status, loaded in the background.

### Changed

- Anonymous access is shown as **Public** when the web URL opens without credentials and **Blocked** otherwise (403, other responses and network errors alike); hover for the reason. Same wording in the Web URLs dialog.
- macOS builds are Apple silicon only; there is no Intel (x86_64) package any more.

## v0.1.0 — 2026-12-07

First release of s3ops, a desktop client for Amazon S3 and S3-compatible storage modeled on S3 Browser.

### Downloads

| Platform | Package |
|---|---|
| Windows 10+ x64 | `s3ops-v0.1.0-windows-x86_64.zip`: a single `s3ops.exe`, no runtime to install |
| Linux x64 (glibc, X11 / Wayland) | `s3ops-v0.1.0-linux-x86_64.tar.gz`: binary, `.desktop` entry, icon; `install.sh` installs to `~/.local` |
| macOS 12+ Apple silicon | `s3ops-v0.1.0-macos-aarch64.zip`: `s3ops.app` |
| macOS 12+ Intel | `s3ops-v0.1.0-macos-x86_64.zip`: `s3ops.app` (last release with an Intel build) |

### Features

- **Accounts**: Amazon S3 and S3-compatible endpoints (custom endpoint, path-style addressing, TLS on/off, Transfer Acceleration); add, edit, remove, switch (Ctrl/Cmd+Alt+1..9), test connection. Keys live in the OS credential store or are encrypted with a master password; they are never written to disk in plaintext.
- **Buckets**: bucket list with automatic region detection; read-only bucket properties (versioning, encryption, public access block, policy status, tags, CORS, lifecycle, website, logging), each field loaded independently.
- **Files**: paged listing that stays responsive on prefixes with millions of keys; sortable columns, page filter, recursive search with `*` / `?` wildcards; object properties and raw headers; web URLs with public-access check and presigned URLs.
- **Uploads**: files and folders (menu or drag and drop), parallel files, multipart uploads with parallel parts, optional Transfer Acceleration, abort on cancel.
- **Downloads**: files and whole folders, parallel files, multi-range downloads, resume after pause, crash or restart; a download restarts from zero when the object changed on the server.
- **Transfer queue**: pause / resume / cancel / retry per task and for all tasks, speed and ETA, bandwidth limits, automatic retries with backoff; Overwrite / Skip / Rename prompt when the target exists, with "Apply to all".
- **Options**: every transfer, network and listing setting is configurable (Tools → Options) and applies to transfers started afterwards.
- **Event log**: in-app log of failed requests and transfer state changes, also written to a daily log file (last 14 days kept).

### Known limitations

- Uploads do not resume across restarts; an interrupted upload starts again from zero.
- Bucket create/delete, bucket configuration changes, ACL/policy editing and object versions are not supported.
- Multipart uploads to `rclone serve s3` fail because of an rclone bug (rclone/rclone#10474); AWS and other S3-compatible servers are not affected.
- The binaries are not code-signed: Windows SmartScreen and macOS Gatekeeper warn on first start (macOS: after the first blocked start, allow it in System Settings → Privacy & Security → Open Anyway).
