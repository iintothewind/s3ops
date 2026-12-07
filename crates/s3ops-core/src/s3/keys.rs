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
    fn locations() {
        assert_eq!(parse_location("bkt"), Some(("bkt".into(), "".into())));
        assert_eq!(parse_location("/bkt/a/b"), Some(("bkt".into(), "a/b/".into())));
        assert_eq!(parse_location(" bkt/a/ "), Some(("bkt".into(), "a/".into())));
        assert_eq!(parse_location("  "), None);
    }
}
