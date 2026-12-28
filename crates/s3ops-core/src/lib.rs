//! s3ops core: configuration, secrets, storage access and the core runtime. Has no UI dependencies.

pub mod config;
pub mod error;
pub mod events;
pub mod format;
pub mod logging;
pub mod platform;
pub mod redact;
pub mod s3;
pub mod secrets;
pub mod service;
pub mod sftp;
pub mod storage;
pub mod transfer;

pub use error::{CoreError, Result};
