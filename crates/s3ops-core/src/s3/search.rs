//! Recursive search under a prefix (FIL-4 mode B).

use globset::{GlobBuilder, GlobMatcher};

use super::ObjectInfo;
use super::session::{S3Session, object_info, s3_error};
use crate::Result;

/// Case-insensitive key matcher. Patterns without `/` match the file name; patterns with `/`
/// match the key relative to the search prefix. `*`/`?` make it a glob, otherwise a substring.
pub struct Matcher {
    kind: Kind,
    whole_path: bool,
}

enum Kind {
    Substring(String),
    Glob(GlobMatcher),
}

impl Matcher {
    pub fn new(pattern: &str) -> Result<Self, String> {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return Err("Enter a search pattern.".into());
        }
        let kind = if pattern.contains(['*', '?']) {
            let glob = GlobBuilder::new(pattern)
                .case_insensitive(true)
                .literal_separator(false)
                .build()
                .map_err(|e| e.to_string())?;
            Kind::Glob(glob.compile_matcher())
        } else {
            Kind::Substring(pattern.to_lowercase())
        };
        Ok(Self {
            kind,
            whole_path: pattern.contains('/'),
        })
    }

    pub fn matches(&self, prefix: &str, key: &str) -> bool {
        let relative = key.strip_prefix(prefix).unwrap_or(key);
        let target = if self.whole_path {
            relative
        } else {
            relative.rsplit('/').next().unwrap_or(relative)
        };
        match &self.kind {
            Kind::Substring(needle) => target.to_lowercase().contains(needle.as_str()),
            Kind::Glob(glob) => glob.is_match(target),
        }
    }
}

/// Matches found in one listing call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchChunk {
    pub matches: Vec<ObjectInfo>,
    /// Keys scanned so far, including this chunk.
    pub scanned: u64,
    pub done: bool,
    /// Stopped because `max_results` matches were found.
    pub limit_reached: bool,
}

impl S3Session {
    /// Lists every key under `prefix` (no delimiter) and reports matches per listing call.
    pub async fn search(
        &self,
        bucket: &str,
        prefix: &str,
        matcher: &Matcher,
        max_results: usize,
        mut on_chunk: impl FnMut(SearchChunk),
    ) -> Result<()> {
        let region = self.bucket_region(bucket).await?;
        let client = self.client(&region, false);
        let (mut token, mut scanned, mut found) = (None, 0u64, 0usize);
        loop {
            let out = client
                .list_objects_v2()
                .bucket(bucket)
                .prefix(prefix)
                .set_continuation_token(token.take())
                .send()
                .await
                .map_err(s3_error)?;
            scanned += out.contents().len() as u64;
            let mut matches = Vec::new();
            for object in out.contents() {
                if found == max_results {
                    break;
                }
                // Folder markers are not files.
                let Some(key) = object.key().filter(|k| !k.ends_with('/')) else {
                    continue;
                };
                if matcher.matches(prefix, key) {
                    matches.push(object_info(object));
                    found += 1;
                }
            }
            let limit_reached = found == max_results;
            token = if out.is_truncated() == Some(true) {
                out.next_continuation_token().map(str::to_owned)
            } else {
                None
            };
            let done = token.is_none() || limit_reached;
            on_chunk(SearchChunk {
                matches,
                scanned,
                done,
                limit_reached,
            });
            if done {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, key: &str) -> bool {
        Matcher::new(pattern).unwrap().matches("root/", key)
    }

    #[test]
    fn substring_matches_file_name_case_insensitively() {
        assert!(m("CLIP", "root/a/clip01.mp4"));
        assert!(!m("root", "root/a/clip01.mp4"), "the prefix is not part of the name");
        assert!(m("01.MP", "root/a/clip01.mp4"));
        assert!(!m("video", "root/video/x.txt"), "folder names need a '/' pattern");
    }

    #[test]
    fn glob_matches_file_name() {
        assert!(m("*.MP4", "root/a/b/clip01.mp4"));
        assert!(m("clip??.mp4", "root/clip01.mp4"));
        assert!(!m("*.mp4", "root/a/clip01.mp4.txt"));
        assert!(m("视频*", "root/目录/视频 01.mov"));
    }

    #[test]
    fn slash_patterns_match_relative_path() {
        assert!(m("video/2026", "root/x/video/20261207/a.mp4"));
        assert!(m("*/video/*.mp4", "root/x/video/a.mp4"));
        assert!(!m("*/video/*.mp4", "root/x/audio/a.mp4"));
    }

    #[test]
    fn empty_and_invalid_patterns_are_rejected() {
        assert!(Matcher::new("  ").is_err());
        assert!(Matcher::new("[a-*").is_err());
    }
}
