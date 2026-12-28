//! S3 access: client factory, bucket region resolution, listing, properties, URLs, and the S3
//! transfer workers. Implements [`crate::storage::Storage`].

mod copy;
mod delete;
mod download;
mod object;
mod props;
mod retry;
mod session;
mod storage;
mod upload;

pub use object::{MAX_PRESIGN_SECS, ObjectHead, UrlInfo, UrlStatus, encode_key, public_url};
pub use props::PropValue;
pub use retry::retryable_response;
pub use session::{S3Session, endpoint_url};
use session::{describe, s3_error};
