//! Object details (FIL-6) and web URLs (FIL-5).

use std::sync::Arc;
use std::time::Duration;

use aws_sdk_s3::presigning::PresigningConfig;
use chrono::DateTime;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::session::{S3Session, endpoint_url, s3_error};
use crate::config::{Account, AccountKind};
use crate::format::{human_size, local_time};
use crate::{CoreError, Result};

/// Longest presigned URL lifetime SigV4 allows.
pub const MAX_PRESIGN_SECS: u32 = 604_800;
const PUBLIC_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const PUBLIC_CHECK_CONCURRENCY: usize = 8;

/// Everything except unreserved characters and `/` is percent-encoded.
const KEY_ENCODE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

pub fn encode_key(key: &str) -> String {
    utf8_percent_encode(key, KEY_ENCODE).to_string()
}

/// Unsigned URL of an object: virtual-host style, or path style for path-style accounts.
pub fn public_url(account: &Account, bucket: &str, region: &str, key: &str) -> String {
    let scheme = if account.use_tls { "https" } else { "http" };
    let key = encode_key(key);
    match account.kind {
        AccountKind::AmazonS3 if account.path_style => format!("{scheme}://s3.{region}.amazonaws.com/{bucket}/{key}"),
        AccountKind::AmazonS3 => format!("{scheme}://{bucket}.s3.{region}.amazonaws.com/{key}"),
        AccountKind::S3Compatible | AccountKind::Sftp => {
            let base = endpoint_url(account, region).unwrap_or_default();
            if account.path_style {
                format!("{base}/{bucket}/{key}")
            } else {
                let (scheme, host) = base.split_once("://").unwrap_or((scheme, &base));
                format!("{scheme}://{bucket}.{host}/{key}")
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UrlStatus {
    Public,
    NotPublic,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlInfo {
    pub key: String,
    pub url: String,
    pub status: UrlStatus,
}

/// What is known about one object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectHead {
    /// Raw HeadObject response headers, in response order; empty for protocols without them.
    pub headers: Vec<(String, String)>,
    /// Properties tab rows of such protocols.
    pub(crate) details: Vec<(String, String)>,
}

impl ObjectHead {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Properties tab rows, for S3 parsed from the headers.
    pub fn properties(&self, key: &str) -> Vec<(String, String)> {
        if !self.details.is_empty() {
            return self.details.clone();
        }
        let size = self.header("content-length").and_then(|v| v.parse::<u64>().ok());
        let modified = self.header("last-modified").map(|v| {
            DateTime::parse_from_rfc2822(v)
                .map(|t| local_time(t.timestamp()))
                .unwrap_or_else(|_| v.to_owned())
        });
        let mut rows = vec![
            ("Key".to_owned(), key.to_owned()),
            (
                "Size".to_owned(),
                size.map(|n| format!("{} ({n} bytes)", human_size(n)))
                    .unwrap_or_default(),
            ),
            ("ETag".to_owned(), self.header("etag").unwrap_or_default().to_owned()),
            ("Last Modified".to_owned(), modified.unwrap_or_default()),
            (
                "Storage Class".to_owned(),
                self.header("x-amz-storage-class").unwrap_or("STANDARD").to_owned(),
            ),
            (
                "Content-Type".to_owned(),
                self.header("content-type").unwrap_or_default().to_owned(),
            ),
        ];
        rows.extend(self.headers.iter().filter_map(|(k, v)| {
            let name = k.to_ascii_lowercase();
            name.strip_prefix("x-amz-meta-")
                .map(|meta| (format!("Metadata: {meta}"), v.clone()))
        }));
        rows
    }
}

fn presign_config(expires: Duration) -> Result<PresigningConfig> {
    PresigningConfig::expires_in(expires).map_err(|e| CoreError::S3 {
        code: None,
        message: e.to_string(),
    })
}

fn http_error(e: reqwest::Error) -> CoreError {
    CoreError::S3 {
        code: None,
        message: e.to_string(),
    }
}

impl S3Session {
    /// First object at or below `prefix`, as `(key, size)`; `None` when nothing exists there.
    /// Callers checking one exact key must compare the returned key: a longer key (`x.txt.bak`)
    /// sorts after its prefix (`x.txt`), so an existing exact key is always the first hit.
    pub async fn first_object(&self, bucket: &str, prefix: &str) -> Result<Option<(String, u64)>> {
        let client = self.bucket_client(bucket).await?;
        let out = client.list_objects_v2().bucket(bucket).prefix(prefix).max_keys(1).send().await.map_err(s3_error)?;
        Ok(out.contents().first().map(|o| (o.key().unwrap_or_default().to_owned(), o.size().unwrap_or(0).max(0) as u64)))
    }

    /// Creates folder `key` (ends in `/`) like `mkdir -p`: a zero-byte marker for `key` and for each
    /// ancestor folder with no object below it yet. Nothing is written when the key already
    /// exists — meaning any object at or below its prefix, a marker included — because such an
    /// ancestor necessarily has objects under it too.
    pub async fn create_folder(&self, bucket: &str, key: &str) -> Result<bool> {
        // `p/a/b/` → ["p/", "p/a/", "p/a/b/"] (each level including its trailing slash).
        let levels: Vec<&str> = key.match_indices('/').map(|(i, _)| &key[..=i]).collect();
        let mut missing = Vec::new();
        for level in levels.iter().rev() {
            if self.first_object(bucket, level).await?.is_some() {
                break; // this level has objects below it (it or a deeper child); ancestors likewise
            }
            missing.push(*level);
        }
        if missing.is_empty() {
            return Ok(false);
        }
        let client = self.bucket_client(bucket).await?;
        for level in missing.iter().rev() {
            client
                .put_object()
                .bucket(bucket)
                .key(*level)
                .content_length(0)
                .body(aws_sdk_s3::primitives::ByteStream::from_static(b""))
                .send()
                .await
                .map_err(s3_error)?;
        }
        Ok(true)
    }

    /// HeadObject through a presigned request so the raw response headers are available.
    pub async fn head_object(&self, bucket: &str, key: &str) -> Result<ObjectHead> {
        let region = self.bucket_region(bucket).await?;
        let presigned = self
            .client(&region, false)
            .head_object()
            .bucket(bucket)
            .key(key)
            .presigned(presign_config(Duration::from_secs(300))?)
            .await
            .map_err(s3_error)?;
        let mut request = self.http.head(presigned.uri());
        for (name, value) in presigned.headers() {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(http_error)?;
        let status = response.status();
        if !status.is_success() {
            return Err(CoreError::S3 {
                code: response
                    .headers()
                    .get("x-amz-error-code")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
                message: format!("HTTP {status}"),
            });
        }
        let headers = response
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        Ok(ObjectHead {
            headers,
            ..Default::default()
        })
    }

    /// Public URLs of `keys`, each checked with an anonymous HEAD: 200 = public, 403 = not.
    pub async fn web_urls(&self, bucket: &str, keys: Vec<String>) -> Result<Vec<UrlInfo>> {
        let region = self.bucket_region(bucket).await?;
        let permits = Arc::new(Semaphore::new(PUBLIC_CHECK_CONCURRENCY));
        let mut checks = JoinSet::new();
        for (index, key) in keys.into_iter().enumerate() {
            let url = public_url(self.account(), bucket, &region, &key);
            let (http, permits) = (self.http.clone(), permits.clone());
            checks.spawn(async move {
                let _permit = permits.acquire_owned().await.expect("semaphore is never closed");
                let status = match http.head(&url).timeout(PUBLIC_CHECK_TIMEOUT).send().await {
                    Ok(r) if r.status().is_success() => UrlStatus::Public,
                    Ok(r) if r.status() == reqwest::StatusCode::FORBIDDEN => UrlStatus::NotPublic,
                    Ok(r) => UrlStatus::Error(format!("HTTP {}", r.status())),
                    Err(e) => UrlStatus::Error(e.to_string()),
                };
                (index, UrlInfo { key, url, status })
            });
        }
        let mut results: Vec<(usize, UrlInfo)> = checks.join_all().await;
        results.sort_by_key(|(i, _)| *i);
        Ok(results.into_iter().map(|(_, info)| info).collect())
    }

    /// Presigned GET URL valid for `expires_s` seconds (1..=604800).
    pub async fn presign_get(&self, bucket: &str, key: &str, expires_s: u32) -> Result<String> {
        let region = self.bucket_region(bucket).await?;
        let expires = Duration::from_secs(expires_s.clamp(1, MAX_PRESIGN_SECS).into());
        let presigned = self
            .client(&region, false)
            .get_object()
            .bucket(bucket)
            .key(key)
            .presigned(presign_config(expires)?)
            .await
            .map_err(s3_error)?;
        Ok(presigned.uri().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_encoded_except_slash() {
        assert_eq!(encode_key("a b/c+d.mp4"), "a%20b/c%2Bd.mp4");
        assert_eq!(encode_key("视频/1.txt"), "%E8%A7%86%E9%A2%91/1.txt");
        assert_eq!(encode_key("x~y_z-1"), "x~y_z-1");
    }

    #[test]
    fn url_styles() {
        let mut aws = Account::new("a", AccountKind::AmazonS3);
        assert_eq!(
            public_url(&aws, "bkt", "us-west-1", "a b.txt"),
            "https://bkt.s3.us-west-1.amazonaws.com/a%20b.txt"
        );
        aws.path_style = true;
        assert_eq!(
            public_url(&aws, "bkt", "us-west-1", "k"),
            "https://s3.us-west-1.amazonaws.com/bkt/k"
        );

        let mut minio = Account::new("m", AccountKind::S3Compatible);
        minio.endpoint = "127.0.0.1:9000".into();
        minio.use_tls = false;
        assert_eq!(public_url(&minio, "bkt", "x", "d/k"), "http://127.0.0.1:9000/bkt/d/k");
        minio.path_style = false;
        minio.endpoint = "s3.example.com".into();
        assert_eq!(public_url(&minio, "bkt", "x", "k"), "http://bkt.s3.example.com/k");
    }

    #[test]
    fn properties_from_headers() {
        let head = ObjectHead {
            headers: vec![
                ("content-length".into(), "465588879".into()),
                ("etag".into(), "\"abc\"".into()),
                ("last-modified".into(), "Mon, 07 Dec 2026 06:43:22 GMT".into()),
                ("content-type".into(), "video/mp4".into()),
                ("X-Amz-Meta-Camera".into(), "front".into()),
            ],
            ..Default::default()
        };
        let rows = head.properties("a/clip.mp4");
        let get = |k: &str| rows.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("Size"), Some("444.02 MB (465588879 bytes)"));
        assert_eq!(get("Storage Class"), Some("STANDARD"));
        assert_eq!(get("Metadata: camera"), Some("front"));
        assert_eq!(get("Last Modified"), Some(local_time(1_796_625_802).as_str()));
    }
}
