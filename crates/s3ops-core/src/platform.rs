//! OS-specific glue (docs/design.md §10a, NFR-7). Everything platform-dependent lives here.

use std::fs::File;
use std::io;
use std::path::PathBuf;

use directories::ProjectDirs;

use crate::{CoreError, Result};

/// Writes all of `buf` at `offset` without relying on a shared file cursor, so concurrent
/// range downloads can write into one pre-allocated file.
pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let (mut buf, mut offset) = (buf, offset);
        while !buf.is_empty() {
            match file.seek_write(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// CJK fallback fonts probed in order at startup (NFR-6).
pub fn cjk_font_candidates() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[r"C:\Windows\Fonts\msyh.ttc", r"C:\Windows\Fonts\simsun.ttc"]
    }
    #[cfg(target_os = "macos")]
    {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
        ]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        ]
    }
}

/// Whether the OS credential store can be used. On Linux this is false when no Secret
/// Service is reachable over D-Bus; the UI then forces master-password mode (ACC-6).
pub fn secret_backend_available() -> bool {
    keyring::v1::Entry::store_status().is_ok()
}

/// Per-user locations of s3ops files.
#[derive(Clone, Debug)]
pub struct AppPaths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
}

impl AppPaths {
    /// Windows `%APPDATA%\s3ops\s3ops\config`, Linux `~/.config/s3ops`,
    /// macOS `~/Library/Application Support/dev.s3ops.s3ops`.
    pub fn from_os() -> Result<Self> {
        let dirs = ProjectDirs::from("dev", "s3ops", "s3ops").ok_or(CoreError::NoHomeDir)?;
        Ok(Self {
            config_file: dirs.config_dir().join("config.toml"),
            data_dir: dirs.data_dir().to_path_buf(),
        })
    }

    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn journal_file(&self) -> PathBuf {
        self.data_dir.join("transfers.db")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    #[test]
    fn write_at_fills_out_of_order_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.set_len(12).unwrap();

        write_at(&file, b"world!", 6).unwrap();
        write_at(&file, b"hello ", 0).unwrap();
        drop(file);

        assert_eq!(std::fs::read(&path).unwrap(), b"hello world!");
    }
}
