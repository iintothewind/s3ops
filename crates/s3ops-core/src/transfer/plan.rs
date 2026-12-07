//! Multipart part sizing (TRF-3) and local path → key mapping (FIL-2).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const MIB: u64 = 1 << 20;
/// S3 limits: at most 10000 parts, each at least 5 MiB (except the last).
pub const MAX_PARTS: u64 = 10_000;
pub const MIN_PART: u64 = 5 * MIB;

/// max(configured size, ceil(size / 10000) rounded up to a whole MiB), never below 5 MiB.
pub fn part_size(file_size: u64, configured_mib: u32) -> u64 {
    let for_count = file_size.div_ceil(MAX_PARTS).div_ceil(MIB) * MIB;
    (u64::from(configured_mib) * MIB).max(for_count).max(MIN_PART)
}

/// `(offset, length)` of every part; at least one part.
pub fn parts(file_size: u64, part_size: u64) -> Vec<(u64, u64)> {
    let count = file_size.div_ceil(part_size).max(1);
    (0..count)
        .map(|i| {
            let offset = i * part_size;
            (offset, part_size.min(file_size - offset))
        })
        .collect()
}

/// A local file and the key it is uploaded to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadEntry {
    pub path: PathBuf,
    pub key: String,
    pub size: u64,
}

/// Expands the selected files and folders into upload entries under `prefix`. A selected folder
/// keeps its own name and relative structure (`prefix/folder/sub/file`). Symbolic links to
/// folders are skipped to avoid cycles; empty folders produce nothing.
pub fn upload_entries(prefix: &str, paths: &[PathBuf]) -> io::Result<Vec<UploadEntry>> {
    let mut entries = Vec::new();
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{} has no name", path.display())))?;
        let key = format!("{prefix}{name}");
        let meta = fs::metadata(path)?;
        if meta.is_dir() {
            walk(path, &key, &mut entries)?;
        } else {
            entries.push(UploadEntry {
                path: path.clone(),
                key,
                size: meta.len(),
            });
        }
    }
    Ok(entries)
}

fn walk(dir: &Path, key: &str, out: &mut Vec<UploadEntry>) -> io::Result<()> {
    let mut children: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
    children.sort_by_key(|e| e.file_name());
    for child in children {
        let file_type = child.file_type()?;
        let child_key = format!("{key}/{}", child.file_name().to_string_lossy());
        let path = child.path();
        if file_type.is_dir() {
            walk(&path, &child_key, out)?;
        } else if file_type.is_symlink() {
            let meta = fs::metadata(&path)?;
            if meta.is_file() {
                out.push(UploadEntry {
                    path,
                    key: child_key,
                    size: meta.len(),
                });
            }
        } else {
            out.push(UploadEntry {
                size: child.metadata()?.len(),
                path,
                key: child_key,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_sizes() {
        assert_eq!(part_size(100 * MIB, 8), 8 * MIB);
        assert_eq!(part_size(100 * MIB, 5), 5 * MIB);
        // 5 TiB at the 8 MiB default must be raised so that parts <= 10000.
        let five_tib = 5 * (1u64 << 40);
        let size = part_size(five_tib, 8);
        assert_eq!(size % MIB, 0);
        assert!(five_tib.div_ceil(size) <= MAX_PARTS);
        assert_eq!(size, 525 * MIB);
    }

    #[test]
    fn part_ranges_cover_the_file() {
        let p = parts(20 * MIB + 1, 8 * MIB);
        assert_eq!(p, [(0, 8 * MIB), (8 * MIB, 8 * MIB), (16 * MIB, 4 * MIB + 1)]);
        assert_eq!(parts(16 * MIB, 8 * MIB).len(), 2);
        assert_eq!(parts(0, 8 * MIB), [(0, 0)]);
    }

    #[test]
    fn folders_keep_their_name_and_structure() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("相册");
        fs::create_dir_all(root.join("b").join("empty")).unwrap();
        fs::write(root.join("a.txt"), b"1").unwrap();
        fs::write(root.join("b").join("c d.jpg"), b"22").unwrap();
        let single = dir.path().join("single.bin");
        fs::write(&single, b"333").unwrap();

        let entries = upload_entries("p/", &[root, single]).unwrap();
        let keys: Vec<(&str, u64)> = entries.iter().map(|e| (e.key.as_str(), e.size)).collect();
        assert_eq!(
            keys,
            [("p/相册/a.txt", 1), ("p/相册/b/c d.jpg", 2), ("p/single.bin", 3)]
        );
    }
}
