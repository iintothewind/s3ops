//! Key and prefix arithmetic for "folder" navigation.

/// Display name of `key` below `prefix`: `a/b/c.txt` under `a/b/` → `c.txt`; folders keep no
/// trailing slash (`a/b/` under `a/` → `b`).
pub fn child_name<'a>(prefix: &str, key: &'a str) -> &'a str {
    let rest = key.strip_prefix(prefix).unwrap_or(key);
    rest.strip_suffix('/').unwrap_or(rest)
}

/// Parent of a folder prefix: `a/b/` → `a/`, `a/` → ``.
pub fn parent_prefix(prefix: &str) -> &str {
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    match trimmed.rfind('/') {
        Some(i) => &prefix[..=i],
        None => "",
    }
}

/// S3 caps object keys at 1024 bytes (UTF-8).
const MAX_KEY_BYTES: usize = 1024;

/// First character of a name segment outside letters, digits, `-`, `_` and `.`.
fn awkward(s: &str) -> Option<char> {
    s.chars().find(|&c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.')))
}

/// Why `name` cannot be one path segment. `free` names may hold anything but `/` and control
/// characters (SFTP); others are kept readable in URLs.
fn segment_problem(name: &str, free: bool) -> Option<String> {
    if name == "." || name == ".." {
        return Some(format!("“{name}” is not a valid name."));
    }
    if free {
        let bad = name.chars().find(|c| *c == '/' || c.is_control())?;
        return Some(format!("“{}” is not allowed in names.", bad.escape_default()));
    }
    awkward(name).map(|c| format!("“{c}” {BAD_CHAR_MSG}"))
}

const BAD_CHAR_MSG: &str = "is not allowed in names: use letters, digits, - _ . and / between levels.";

/// Folder key for the New folder input `input` below `prefix` (ends in `/` or is empty):
/// `a/b/c` under `p/` → `p/a/b/c/`. The input is trimmed; empty segments (leading, trailing,
/// doubled `/`) are dropped. Each segment may only hold letters, digits, `-`, `_`, `.` so keys
/// stay readable in URLs, unless names are `free`; `.` and `..` are refused.
pub fn folder_key(prefix: &str, input: &str, free: bool) -> Result<String, String> {
    let segments: Vec<&str> = input.trim().split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return Err("Enter a folder name.".into());
    }
    for s in &segments {
        if let Some(problem) = segment_problem(s, free) {
            return Err(problem);
        }
    }
    let key = format!("{prefix}{}/", segments.join("/"));
    if !free && key.len() > MAX_KEY_BYTES {
        return Err(format!("Folder path is too long: {} bytes, S3 allows {MAX_KEY_BYTES}.", key.len()));
    }
    Ok(key)
}

/// A single rename target name: trimmed, no `/`, not `.`/`..`, same allowed characters as one
/// [`folder_key`] segment. Returned as owned text.
pub fn check_name(name: &str, free: bool) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a new name.".into());
    }
    if let Some(problem) = segment_problem(name, free) {
        return Err(problem);
    }
    Ok(name.to_owned())
}

/// New key when `source` (an object key or, ending in `/`, a folder prefix) is renamed to the
/// single-segment `name`: parent and trailing slash are kept. `p/a/c.txt` → `p/a/{name}`,
/// `p/a/` → `p/{name}/`. Validated by [`check_name`].
pub fn renamed_key(source: &str, name: &str, free: bool) -> Result<String, String> {
    let name = check_name(name, free)?;
    let folder = source.ends_with('/');
    // Parent = everything up to and including the last `/` of the part before the trailing slash.
    let base = if folder && source.len() > 1 { &source[..source.len() - 1] } else { source };
    let parent = match base.rfind('/') {
        Some(i) => &base[..=i],
        None => "",
    };
    Ok(format!("{parent}{name}{}", if folder { "/" } else { "" }))
}

/// Parses path-bar text `bucket/some/prefix` into `(bucket, prefix)`; the prefix is
/// normalized to end with `/` (or be empty). Returns `None` without a bucket name.
pub fn parse_location(text: &str) -> Option<(String, String)> {
    let text = text.trim().trim_start_matches('/');
    let (bucket, rest) = text.split_once('/').unwrap_or((text, ""));
    if bucket.is_empty() {
        return None;
    }
    let mut prefix = rest.to_owned();
    if !prefix.is_empty() && !prefix.ends_with('/') {
        prefix.push('/');
    }
    Some((bucket.to_owned(), prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_names() {
        assert_eq!(child_name("a/b/", "a/b/c.txt"), "c.txt");
        assert_eq!(child_name("a/", "a/b/"), "b");
        assert_eq!(child_name("", "视频/"), "视频");
    }

    #[test]
    fn parents() {
        assert_eq!(parent_prefix("a/b/"), "a/");
        assert_eq!(parent_prefix("a/"), "");
        assert_eq!(parent_prefix(""), "");
    }

    #[test]
    fn folder_keys() {
        assert_eq!(folder_key("p/", "a", false), Ok("p/a/".into()));
        assert_eq!(folder_key("p/", " a/b//c/ ", false), Ok("p/a/b/c/".into()));
        assert_eq!(folder_key("", "视频-1_v.2", false), Ok("视频-1_v.2/".into()));
        for bad in ["  ", "/", ".", "..", "a/../b", "a b", "a?b", "a#b", "a%20", "a\\b", "a&b", "a+b", "a~b", "a(1)"] {
            assert!(folder_key("p/", bad, false).is_err(), "{bad:?} should be refused");
        }
        assert!(folder_key("", &"a".repeat(1100), false).is_err());
        assert_eq!(folder_key("p/", "a b/c+(1)", true), Ok("p/a b/c+(1)/".into()));
        assert!(folder_key("p/", "a/../b", true).is_err() && folder_key("p/", "a\nb", true).is_err());
    }

    #[test]
    fn rename_targets() {
        assert_eq!(renamed_key("p/a/c.txt", "d.txt", false), Ok("p/a/d.txt".into()));
        assert_eq!(renamed_key("c.txt", " d ", false), Ok("d".into())); // trimmed, root-level file
        assert_eq!(renamed_key("p/a/", "b", false), Ok("p/b/".into()));
        assert_eq!(renamed_key("a/", "b", false), Ok("b/".into()));
        for bad in ["  ", ".", "..", "a/b", "a b"] {
            assert!(renamed_key("p/x.txt", bad, false).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn locations() {
        assert_eq!(parse_location("bkt"), Some(("bkt".into(), "".into())));
        assert_eq!(parse_location("/bkt/a/b"), Some(("bkt".into(), "a/b/".into())));
        assert_eq!(parse_location(" bkt/a/ "), Some(("bkt".into(), "a/".into())));
        assert_eq!(parse_location("  "), None);
    }
}
