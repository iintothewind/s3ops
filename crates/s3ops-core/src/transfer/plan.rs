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

/// Ranged-GET chunk size (TRF-5): `chunk_mib` from `threshold_mib` on, else one chunk for the
/// whole object. Never 0, so `parts` always terminates.
pub fn chunk_size(object_size: u64, threshold_mib: u32, chunk_mib: u32) -> u64 {
    if object_size >= u64::from(threshold_mib) * MIB {
        (u64::from(chunk_mib) * MIB).max(1)
    } else {
        object_size.max(1)
    }
}

/// TRF-9 Rename: ` (n)` before the extension of the last path segment, e.g. `a/clip.mp4` →
/// `a/clip (1).mp4`; names without an extension (or dot files) get it at the end. Works for
/// keys (`/`) and file names alike.
pub fn numbered_name(name: &str, n: u32) -> String {
    let start = name.rfind('/').map_or(0, |i| i + 1);
    match name[start..].rfind('.').filter(|&dot| dot > 0) {
        Some(dot) => {
            let dot = start + dot;
            format!("{} ({n}){}", &name[..dot], &name[dot..])
        }
        None => format!("{name} ({n})"),
    }
}

/// An object and the local file it is downloaded to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadEntry {
    pub key: String,
    pub path: PathBuf,
    pub size: u64,
}

/// Local path of `key` under `dir`, relative to the selection root `root` (FIL-3): with root
/// `p/`, key `p/a/b/c.txt` lands in `dir/a/b/c.txt`. `None` for folder markers. Each key
/// segment is made safe identically on every OS (NFR-7) so a key can never escape `dir`.
pub fn download_target(dir: &Path, root: &str, key: &str) -> Option<PathBuf> {
    if key.is_empty() || key.ends_with('/') {
        return None;
    }
    let relative = key.strip_prefix(root).unwrap_or(key);
    let mut path = dir.to_path_buf();
    for segment in relative.split('/') {
        path.push(safe_segment(segment));
    }
    Some(path)
}

/// An object and the key it is copied/moved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyEntry {
    pub key: String,
    pub dest_key: String,
    pub size: u64,
}

/// `dest_prefix` + `key` relative to `root` (the listed folder the selection came from): with
/// root `p/`, key `p/a/b.txt`, dest `q/` → `q/a/b.txt`. Keys outside `root` keep their full key.
pub fn copy_target(dest_prefix: &str, root: &str, key: &str) -> String {
    format!("{dest_prefix}{}", key.strip_prefix(root).unwrap_or(key))
}

/// Why pasting is refused, or `None`. Same bucket only:
/// - `dest_prefix == root` → "the items are already in {dest_bucket}/{dest_prefix}"
/// - `dest_prefix` starts with a selected folder `p` → "cannot paste folder {p} into itself"
pub fn copy_blocker(
    bucket: &str,
    root: &str,
    prefixes: &[String],
    dest_bucket: &str,
    dest_prefix: &str,
) -> Option<String> {
    if bucket != dest_bucket {
        return None;
    }
    if dest_prefix == root {
        return Some(format!("the items are already in {dest_bucket}/{dest_prefix}"));
    }
    for p in prefixes {
        if dest_prefix.starts_with(p.as_str()) {
            return Some(format!("cannot paste folder {} into itself", p));
        }
    }
    None
}

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// One path component that is valid on Windows, Linux and macOS: no separators, no `.`/`..`,
/// no characters or trailing dots/spaces Windows rejects, no reserved device names.
fn safe_segment(segment: &str) -> String {
    let mut name: String = segment
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Trailing dots/spaces (this also turns `.` and `..` into `_` / `__`).
    let kept = name.trim_end_matches(['.', ' ']).len();
    let trailing = name.len() - kept;
    name.truncate(kept);
    name.extend(std::iter::repeat_n('_', trailing));
    if name.is_empty() {
        return "_".to_owned();
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        name.insert(0, '_');
    }
    name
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
    fn renamed_names_number_before_the_extension() {
        assert_eq!(numbered_name("clip.mp4", 1), "clip (1).mp4");
        assert_eq!(numbered_name("p/v.1/clip.tar.gz", 2), "p/v.1/clip.tar (2).gz");
        assert_eq!(numbered_name("p/v.1/README", 3), "p/v.1/README (3)");
        assert_eq!(numbered_name(".bashrc", 1), ".bashrc (1)");
        assert_eq!(numbered_name("视频 01.mov", 1), "视频 01 (1).mov");
    }

    #[test]
    fn download_chunks() {
        assert_eq!(chunk_size(16 * MIB, 16, 8), 8 * MIB);
        assert_eq!(chunk_size(16 * MIB - 1, 16, 8), 16 * MIB - 1);
        assert_eq!(chunk_size(0, 16, 8), 1);
        assert_eq!(parts(20 * MIB, chunk_size(20 * MIB, 16, 8)).len(), 3);
    }

    #[test]
    fn download_targets_keep_structure_below_the_root() {
        let dir = Path::new("x");
        assert_eq!(
            download_target(dir, "p/", "p/a/b/c.txt"),
            Some(dir.join("a").join("b").join("c.txt"))
        );
        assert_eq!(download_target(dir, "p/", "p/a/"), None);
        assert_eq!(
            download_target(dir, "q/", "p/视频 01.mp4"),
            Some(dir.join("p").join("视频 01.mp4"))
        );
    }

    #[test]
    fn download_targets_never_escape_the_directory() {
        let dir = Path::new("x");
        let t = download_target(dir, "", "../../etc/passwd").unwrap();
        assert_eq!(t, dir.join("__").join("__").join("etc").join("passwd"));
        assert_eq!(
            download_target(dir, "", "/abs//f").unwrap(),
            dir.join("_").join("abs").join("_").join("f")
        );
        assert_eq!(download_target(dir, "", "a\\..\\b").unwrap(), dir.join("a_.._b"));
        assert_eq!(download_target(dir, "", "./c:d").unwrap(), dir.join("_").join("c_d"));
    }

    #[test]
    fn download_targets_are_valid_windows_names() {
        let dir = Path::new("x");
        assert_eq!(download_target(dir, "", "a?b*.txt ").unwrap(), dir.join("a_b_.txt_"));
        assert_eq!(download_target(dir, "", "con.txt").unwrap(), dir.join("_con.txt"));
        assert_eq!(download_target(dir, "", "LPT1").unwrap(), dir.join("_LPT1"));
        assert_eq!(
            download_target(dir, "", "console.txt").unwrap(),
            dir.join("console.txt")
        );
        assert_eq!(download_target(dir, "", "tab\tname.").unwrap(), dir.join("tab_name_"));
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

    #[test]
    fn copy_targets_and_blockers() {
        assert_eq!(copy_target("q/", "p/", "p/a/b.txt"), "q/a/b.txt");
        // Folder markers map like files.
        assert_eq!(copy_target("q/", "p/", "p/a/"), "q/a/");
        // Keys outside the root keep their full key.
        assert_eq!(copy_target("q/", "p/", "x/y"), "q/x/y");

        let same = copy_blocker("b", "p/", &[], "b", "p/").unwrap();
        assert!(same.contains("already in b/p/"), "{same}");
        let into_itself = copy_blocker("b", "p/", &["p/a/".into()], "b", "p/a/x/").expect("refused");
        assert!(into_itself.contains("into itself"), "{into_itself}");
        // A different bucket is always fine, even onto the source.
        assert_eq!(copy_blocker("b", "p/", &[], "other", "p/"), None);
        // "p/ab/" is a sibling of "p/a/", not inside it.
        assert_eq!(copy_blocker("b", "p/", &["p/a/".into()], "b", "p/ab/"), None);
    }
}
