//! S3 access: client factory, bucket region resolution, listing, search, properties, URLs.

mod keys;
mod object;
mod props;
mod search;
mod session;

pub use keys::{check_name, child_name, folder_key, parent_prefix, parse_location, renamed_key};
pub use object::{MAX_PRESIGN_SECS, ObjectHead, UrlInfo, UrlStatus, encode_key, public_url};
pub use props::PropValue;
pub use search::{Matcher, SearchChunk};
pub(crate) use session::{describe, s3_error};
pub use session::{S3Session, endpoint_url};

/// One bucket from ListBuckets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketInfo {
    pub name: String,
    /// Unix seconds.
    pub created: Option<i64>,
    pub region: Option<String>,
}

/// One object from a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
    /// Unix seconds.
    pub last_modified: Option<i64>,
    pub storage_class: Option<String>,
}

/// One UI page of a delimited listing (FIL-7).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// Full common prefixes, e.g. `photos/2026/`.
    pub folders: Vec<String>,
    pub objects: Vec<ObjectInfo>,
    /// Continuation token that starts the next page; `None` when the listing is complete.
    pub next_token: Option<String>,
}

impl Page {
    pub fn len(&self) -> usize {
        self.folders.len() + self.objects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
