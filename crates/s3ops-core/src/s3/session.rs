//! Per-account S3 access: cached clients, bucket region resolution (BKT-3), paged listing
//! (FIL-1, FIL-7).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{BehaviorVersion, Credentials as SdkCredentials, Region, RequestChecksumCalculation};
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};

use crate::config::{Account, AccountKind, Settings};
use crate::secrets::Credentials;
use crate::storage::{BucketInfo, Matcher, ObjectInfo, OnObjects, Page, SearchChunk};
use crate::{CoreError, Result};

/// S3 caps one ListObjectsV2 response at 1000 keys.
const MAX_KEYS_PER_CALL: usize = 1000;

/// S3 access for one account. Clients are cached per (region, accelerate).
pub struct S3Session {
    account: Account,
    settings: Settings,
    creds: Credentials,
    clients: Mutex<HashMap<(String, bool), Client>>,
    regions: Mutex<HashMap<String, String>>,
    /// Bucket → Transfer Acceleration status is `Enabled`.
    accelerated: Mutex<HashMap<String, bool>>,
    /// Plain HTTP for presigned and anonymous requests (FIL-5, FIL-6).
    pub(super) http: reqwest::Client,
}

impl S3Session {
    pub fn new(account: Account, settings: Settings, creds: Credentials) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(settings.network.connect_timeout_s.into()))
            .read_timeout(Duration::from_secs(settings.network.read_timeout_s.into()))
            .build()
            .expect("the rustls TLS backend initializes");
        Self {
            account,
            settings,
            creds,
            clients: Mutex::default(),
            regions: Mutex::default(),
            accelerated: Mutex::default(),
            http,
        }
    }

    /// Same account and keys with new settings (SET-1); known bucket regions are kept.
    pub fn with_settings(&self, settings: Settings) -> Self {
        let session = Self::new(self.account.clone(), settings, self.creds.clone());
        session
            .regions
            .lock()
            .expect("region cache poisoned")
            .clone_from(&self.regions.lock().expect("region cache poisoned"));
        session
    }

    pub fn account(&self) -> &Account {
        &self.account
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub(crate) fn client(&self, region: &str, accelerate: bool) -> Client {
        let mut clients = self.clients.lock().expect("client cache poisoned");
        clients
            .entry((region.to_owned(), accelerate))
            .or_insert_with(|| self.build_client(region, accelerate))
            .clone()
    }

    fn build_client(&self, region: &str, accelerate: bool) -> Client {
        let net = &self.settings.network;
        let timeouts = TimeoutConfig::builder()
            .connect_timeout(Duration::from_secs(net.connect_timeout_s.into()))
            .read_timeout(Duration::from_secs(net.read_timeout_s.into()))
            .build();
        let mut builder = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region.to_owned()))
            .credentials_provider(SdkCredentials::new(
                &self.creds.access_key,
                self.creds.secret_key.expose(),
                None,
                None,
                "s3ops",
            ))
            .force_path_style(self.account.path_style)
            .accelerate(accelerate)
            // Retries are owned by s3ops (TRF-7), not the SDK.
            .retry_config(RetryConfig::standard().with_max_attempts(1))
            // Upload bodies are streamed; s3ops sends its own CRC32 per request instead of the
            // SDK's aws-chunked trailers, which some S3-compatible servers store verbatim.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .timeout_config(timeouts);
        if let Some(url) = endpoint_url(&self.account, region) {
            builder = builder.endpoint_url(url);
        }
        Client::from_conf(builder.build())
    }

    /// All buckets of the account, sorted by name (BKT-1).
    pub async fn list_buckets(&self) -> Result<Vec<BucketInfo>> {
        let client = self.client(&self.account.region, false);
        let mut buckets = Vec::new();
        let mut token = None;
        loop {
            let out = client
                .list_buckets()
                .set_continuation_token(token)
                .send()
                .await
                .map_err(s3_error)?;
            for b in out.buckets() {
                let Some(name) = b.name() else { continue };
                buckets.push(BucketInfo {
                    name: name.to_owned(),
                    created: b.creation_date().map(|d| d.secs()),
                    region: b.bucket_region().map(str::to_owned),
                    home: None,
                });
            }
            token = out.continuation_token().filter(|t| !t.is_empty()).map(str::to_owned);
            if token.is_none() {
                break;
            }
        }
        if self.account.kind == AccountKind::AmazonS3 {
            let mut regions = self.regions.lock().expect("region cache poisoned");
            for b in &buckets {
                if let Some(r) = &b.region {
                    regions.insert(b.name.clone(), r.clone());
                }
            }
        }
        buckets.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(buckets)
    }

    /// Region that serves `bucket`: the account region for S3-compatible endpoints, else
    /// ListBuckets/GetBucketLocation (cached), else the `x-amz-bucket-region` redirect header.
    pub async fn bucket_region(&self, bucket: &str) -> Result<String> {
        if self.account.kind == AccountKind::S3Compatible {
            return Ok(self.account.region.clone());
        }
        if let Some(r) = self.regions.lock().expect("region cache poisoned").get(bucket) {
            return Ok(r.clone());
        }
        let client = self.client(&self.account.region, false);
        let region = match client.get_bucket_location().bucket(bucket).send().await {
            Ok(out) => normalize_location(out.location_constraint().map(|c| c.as_str())),
            Err(e) => redirect_region(&e).ok_or_else(|| s3_error(e))?,
        };
        self.remember_region(bucket, &region);
        Ok(region)
    }

    /// Client for uploads into `bucket` (TRF-3): the Transfer Acceleration endpoint when the
    /// account asks for it and the bucket has it `Enabled`; otherwise the regular endpoint plus
    /// a warning explaining why acceleration is not used.
    pub(crate) async fn upload_client(&self, bucket: &str) -> Result<(Client, Option<String>)> {
        let region = self.bucket_region(bucket).await?;
        if !self.account.uses_acceleration(&self.settings) {
            return Ok((self.client(&region, false), None));
        }
        if self.account.kind == AccountKind::S3Compatible {
            let warning = "Transfer Acceleration is only available on Amazon S3; using the configured endpoint";
            return Ok((self.client(&region, false), Some(warning.to_owned())));
        }
        let cached = self
            .accelerated
            .lock()
            .expect("accelerate cache poisoned")
            .get(bucket)
            .copied();
        let enabled = match cached {
            Some(enabled) => enabled,
            None => {
                let out = self
                    .client(&region, false)
                    .get_bucket_accelerate_configuration()
                    .bucket(bucket)
                    .send()
                    .await;
                let enabled = out.is_ok_and(|o| o.status().is_some_and(|s| s.as_str() == "Enabled"));
                self.accelerated
                    .lock()
                    .expect("accelerate cache poisoned")
                    .insert(bucket.to_owned(), enabled);
                enabled
            }
        };
        if enabled {
            Ok((self.client(&region, true), None))
        } else {
            let warning =
                format!("Transfer Acceleration is not enabled on bucket {bucket}; using the regular endpoint");
            Ok((self.client(&region, false), Some(warning)))
        }
    }

    /// Client for the region that serves `bucket`.
    pub(crate) async fn bucket_client(&self, bucket: &str) -> Result<Client> {
        let region = self.bucket_region(bucket).await?;
        Ok(self.client(&region, false))
    }

    /// Every key under `prefix` (no delimiter), one ListObjectsV2 call at a time (FIL-3,
    /// FIL-4).
    pub(crate) async fn list_flat(&self, bucket: &str, prefix: &str, on_objects: OnObjects<'_>) -> Result<()> {
        let client = self.bucket_client(bucket).await?;
        let mut token = None;
        loop {
            let out = client
                .list_objects_v2()
                .bucket(bucket)
                .prefix(prefix)
                .set_continuation_token(token.take())
                .send()
                .await
                .map_err(s3_error)?;
            token = if out.is_truncated() == Some(true) {
                out.next_continuation_token().map(str::to_owned)
            } else {
                None
            };
            let objects: Vec<ObjectInfo> = out
                .contents()
                .iter()
                .filter(|o| o.key().is_some())
                .map(object_info)
                .collect();
            if !on_objects(&objects, token.is_none()) || token.is_none() {
                return Ok(());
            }
        }
    }

    /// Recursive search below `prefix`, see [`crate::storage::search`].
    pub async fn search(
        &self,
        bucket: &str,
        prefix: &str,
        matcher: &Matcher,
        max_results: usize,
        on_chunk: impl FnMut(SearchChunk) + Send,
    ) -> Result<()> {
        crate::storage::search(self, bucket, prefix, matcher, max_results, on_chunk).await
    }

    fn remember_region(&self, bucket: &str, region: &str) {
        self.regions
            .lock()
            .expect("region cache poisoned")
            .insert(bucket.to_owned(), region.to_owned());
    }

    /// One page of `prefix` (delimiter `/`) starting at `start_token`, filled with consecutive
    /// ListObjectsV2 calls until `page_size` entries or the end of the listing (FIL-7).
    pub async fn list_page(
        &self,
        bucket: &str,
        prefix: &str,
        start_token: Option<String>,
        page_size: u32,
    ) -> Result<Page> {
        let region = self.bucket_region(bucket).await?;
        let client = self.client(&region, false);
        match fill_page(&client, bucket, prefix, start_token.clone(), page_size).await {
            Ok(page) => Ok(page),
            Err(e) => match redirect_region(&e).filter(|r| *r != region) {
                Some(actual) => {
                    self.remember_region(bucket, &actual);
                    let client = self.client(&actual, false);
                    fill_page(&client, bucket, prefix, start_token, page_size)
                        .await
                        .map_err(|e| s3_error(*e))
                }
                None => Err(s3_error(*e)),
            },
        }
    }
}

type ListError = SdkError<aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Error>;

async fn fill_page(
    client: &Client,
    bucket: &str,
    prefix: &str,
    mut token: Option<String>,
    page_size: u32,
) -> std::result::Result<Page, Box<ListError>> {
    let mut page = Page::default();
    let mut remaining = page_size as usize;
    loop {
        let out = client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .delimiter("/")
            .max_keys(remaining.min(MAX_KEYS_PER_CALL) as i32)
            .set_continuation_token(token.take())
            .send()
            .await
            .map_err(Box::new)?;
        remaining = remaining.saturating_sub(out.common_prefixes().len() + out.contents().len());
        page.folders.extend(
            out.common_prefixes()
                .iter()
                .filter_map(|p| p.prefix())
                .map(str::to_owned),
        );
        page.objects.extend(
            out.contents()
                .iter()
                // A zero-byte "folder marker" equal to the prefix is the folder itself.
                .filter(|o| o.key().is_some_and(|k| k != prefix))
                .map(object_info),
        );
        token = if out.is_truncated() == Some(true) {
            out.next_continuation_token().map(str::to_owned)
        } else {
            None
        };
        if token.is_none() || remaining == 0 {
            page.next_token = token;
            return Ok(page);
        }
    }
}

fn object_info(o: &aws_sdk_s3::types::Object) -> ObjectInfo {
    ObjectInfo {
        key: o.key().unwrap_or_default().to_owned(),
        size: o.size().unwrap_or(0).max(0) as u64,
        last_modified: o.last_modified().map(|d| d.secs()),
        storage_class: o.storage_class().map(|c| c.as_str().to_owned()),
    }
}

/// Custom endpoint for the SDK; `None` lets the SDK resolve the regional AWS endpoint.
pub fn endpoint_url(account: &Account, region: &str) -> Option<String> {
    let scheme = if account.use_tls { "https" } else { "http" };
    match account.kind {
        AccountKind::S3Compatible | AccountKind::Sftp => {
            let endpoint = account.endpoint.trim().trim_end_matches('/');
            Some(if endpoint.contains("://") {
                endpoint.to_owned()
            } else {
                format!("{scheme}://{endpoint}")
            })
        }
        AccountKind::AmazonS3 if account.use_tls => None,
        AccountKind::AmazonS3 => Some(format!("http://s3.{region}.amazonaws.com")),
    }
}

/// GetBucketLocation constraint → region name.
fn normalize_location(constraint: Option<&str>) -> String {
    match constraint {
        None | Some("") => "us-east-1".to_owned(),
        Some("EU") => "eu-west-1".to_owned(),
        Some(r) => r.to_owned(),
    }
}

fn redirect_region<E>(err: &SdkError<E>) -> Option<String> {
    err.raw_response()?
        .headers()
        .get("x-amz-bucket-region")
        .map(str::to_owned)
}

/// Error chains can embed whole response bodies (e.g. an unparseable XML document); keep the
/// first line, at most 300 characters.
fn shorten(text: String) -> String {
    const MAX: usize = 300;
    let line = text.lines().next().unwrap_or_default();
    match line.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None if line.len() < text.len() => format!("{line}…"),
        None => text,
    }
}

pub(super) fn s3_error<E>(err: SdkError<E>) -> CoreError
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    describe(&err)
}

/// `s3_error` without taking the error, for callers that keep it (e.g. to retry).
pub(super) fn describe<E>(err: &SdkError<E>) -> CoreError
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    match err.code() {
        Some(code) => CoreError::S3 {
            code: Some(code.to_owned()),
            message: err.message().unwrap_or(code).to_owned(),
        },
        None => CoreError::S3 {
            code: None,
            message: shorten(DisplayErrorContext(err).to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_errors_are_shortened() {
        assert_eq!(shorten("short".into()), "short");
        assert_eq!(shorten("first\nsecond".into()), "first…");
        let long = "界".repeat(400);
        assert_eq!(shorten(long).chars().count(), 301);
    }

    #[test]
    fn location_constraints() {
        assert_eq!(normalize_location(None), "us-east-1");
        assert_eq!(normalize_location(Some("")), "us-east-1");
        assert_eq!(normalize_location(Some("EU")), "eu-west-1");
        assert_eq!(normalize_location(Some("us-west-1")), "us-west-1");
    }

    #[test]
    fn endpoints() {
        let mut aws = Account::new("a", AccountKind::AmazonS3);
        assert_eq!(endpoint_url(&aws, "us-west-1"), None);
        aws.use_tls = false;
        assert_eq!(
            endpoint_url(&aws, "us-west-1").as_deref(),
            Some("http://s3.us-west-1.amazonaws.com")
        );

        let mut minio = Account::new("m", AccountKind::S3Compatible);
        minio.endpoint = "127.0.0.1:9000/".into();
        assert_eq!(endpoint_url(&minio, "x").as_deref(), Some("https://127.0.0.1:9000"));
        minio.use_tls = false;
        assert_eq!(endpoint_url(&minio, "x").as_deref(), Some("http://127.0.0.1:9000"));
        minio.endpoint = "https://s3.example.com".into();
        assert_eq!(endpoint_url(&minio, "x").as_deref(), Some("https://s3.example.com"));
    }
}
