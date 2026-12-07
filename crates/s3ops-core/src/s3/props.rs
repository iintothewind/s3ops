//! Read-only bucket properties (BKT-2). Every property is fetched independently; one failing
//! call never fails the others.

use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};

use super::session::{S3Session, s3_error};
use crate::Result;

/// Outcome of one property.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropValue {
    Value(String),
    NotConfigured,
    Denied,
    Error(String),
}

/// Maps a failed Get*: `NoSuch*` and "not found" codes mean "not configured".
fn classify<E>(err: SdkError<E>) -> PropValue
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    match err.code() {
        Some(code) if code.starts_with("NoSuch") || code.ends_with("NotFoundError") => PropValue::NotConfigured,
        Some("AccessDenied" | "AllAccessDisabled") => PropValue::Denied,
        _ => PropValue::Error(s3_error(err).to_string()),
    }
}

fn prop<T, E>(result: std::result::Result<T, SdkError<E>>, describe: impl FnOnce(T) -> Option<String>) -> PropValue
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    match result {
        Ok(out) => describe(out).map_or(PropValue::NotConfigured, PropValue::Value),
        Err(e) => classify(e),
    }
}

fn non_empty(parts: Vec<String>, sep: &str) -> Option<String> {
    (!parts.is_empty()).then(|| parts.join(sep))
}

fn flag(value: Option<bool>) -> &'static str {
    if value == Some(true) { "on" } else { "off" }
}

impl S3Session {
    /// `(label, value)` rows in display order; `Err` only when the bucket region is unknown.
    pub async fn bucket_props(&self, bucket: &str) -> Result<Vec<(String, PropValue)>> {
        let region = self.bucket_region(bucket).await?;
        let c = self.client(&region, false);
        let (versioning, accelerate, encryption, public_block, policy, tags, cors, lifecycle, website, logging) = tokio::join!(
            c.get_bucket_versioning().bucket(bucket).send(),
            c.get_bucket_accelerate_configuration().bucket(bucket).send(),
            c.get_bucket_encryption().bucket(bucket).send(),
            c.get_public_access_block().bucket(bucket).send(),
            c.get_bucket_policy_status().bucket(bucket).send(),
            c.get_bucket_tagging().bucket(bucket).send(),
            c.get_bucket_cors().bucket(bucket).send(),
            c.get_bucket_lifecycle_configuration().bucket(bucket).send(),
            c.get_bucket_website().bucket(bucket).send(),
            c.get_bucket_logging().bucket(bucket).send(),
        );

        let rows = [
            ("Region", PropValue::Value(region)),
            (
                "Versioning",
                prop(versioning, |o| {
                    let status = o.status()?.as_str().to_owned();
                    Some(match o.mfa_delete() {
                        Some(mfa) => format!("{status} (MFA delete: {})", mfa.as_str()),
                        None => status,
                    })
                }),
            ),
            (
                "Transfer acceleration",
                prop(accelerate, |o| o.status().map(|s| s.as_str().to_owned())),
            ),
            (
                "Default encryption",
                prop(encryption, |o| {
                    let rules = o.server_side_encryption_configuration()?.rules();
                    let parts = rules
                        .iter()
                        .filter_map(|r| {
                            let d = r.apply_server_side_encryption_by_default()?;
                            let mut text = d.sse_algorithm().as_str().to_owned();
                            if let Some(key) = d.kms_master_key_id() {
                                text.push_str(&format!(" (key {key})"));
                            }
                            if r.bucket_key_enabled() == Some(true) {
                                text.push_str(", bucket key enabled");
                            }
                            Some(text)
                        })
                        .collect();
                    non_empty(parts, "; ")
                }),
            ),
            (
                "Public access block",
                prop(public_block, |o| {
                    let c = o.public_access_block_configuration()?;
                    Some(format!(
                        "BlockPublicAcls {}, IgnorePublicAcls {}, BlockPublicPolicy {}, RestrictPublicBuckets {}",
                        flag(c.block_public_acls()),
                        flag(c.ignore_public_acls()),
                        flag(c.block_public_policy()),
                        flag(c.restrict_public_buckets())
                    ))
                }),
            ),
            (
                "Policy status",
                prop(policy, |o| {
                    let public = o.policy_status()?.is_public()?;
                    Some(if public { "Public" } else { "Not public" }.to_owned())
                }),
            ),
            (
                "Tags",
                prop(tags, |o| {
                    let parts = o
                        .tag_set()
                        .iter()
                        .map(|t| format!("{}={}", t.key(), t.value()))
                        .collect();
                    non_empty(parts, ", ")
                }),
            ),
            (
                "CORS",
                prop(cors, |o| {
                    (!o.cors_rules().is_empty()).then(|| format!("{:#?}", o.cors_rules()))
                }),
            ),
            (
                "Lifecycle",
                prop(lifecycle, |o| {
                    (!o.rules().is_empty()).then(|| format!("{:#?}", o.rules()))
                }),
            ),
            (
                "Website",
                prop(website, |o| {
                    let mut parts = Vec::new();
                    if let Some(index) = o.index_document() {
                        parts.push(format!("Index document: {}", index.suffix()));
                    }
                    if let Some(error) = o.error_document() {
                        parts.push(format!("Error document: {}", error.key()));
                    }
                    if let Some(redirect) = o.redirect_all_requests_to() {
                        parts.push(format!("Redirect all requests to: {}", redirect.host_name()));
                    }
                    if !o.routing_rules().is_empty() {
                        parts.push(format!("{} routing rule(s)", o.routing_rules().len()));
                    }
                    non_empty(parts, "\n")
                }),
            ),
            (
                "Logging",
                prop(logging, |o| {
                    Some(match o.logging_enabled() {
                        Some(l) => format!("s3://{}/{}", l.target_bucket(), l.target_prefix()),
                        None => "Disabled".to_owned(),
                    })
                }),
            ),
        ];
        Ok(rows
            .into_iter()
            .map(|(label, value)| (label.to_owned(), value))
            .collect())
    }
}
