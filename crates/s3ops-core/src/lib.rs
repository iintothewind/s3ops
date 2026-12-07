//! s3ops core: configuration, secrets and platform glue. Has no UI dependencies.

pub mod config;
pub mod error;
pub mod platform;
pub mod redact;
pub mod secrets;

pub use error::{CoreError, Result};
