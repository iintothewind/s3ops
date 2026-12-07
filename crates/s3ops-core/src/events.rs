//! Messages between the GUI thread and core (docs/design.md §3). Variants are added with the
//! milestone that first uses them.

use uuid::Uuid;

use crate::config::{Account, Settings};
use crate::redact::SecretString;
use crate::s3::{BucketInfo, Page};
use crate::secrets::Credentials;

/// Correlates a request with its response; the GUI drops responses whose id is stale.
pub type ReqId = u64;

#[derive(Debug)]
pub enum Command {
    /// Make `account` active. Core loads its keys and answers with `AccountReady`,
    /// `NeedMasterPassword` or `AccountError`.
    SetAccount { account: Account, settings: Settings },
    /// Master password for the account that asked for it.
    Unlock { account_id: Uuid, password: SecretString },
    /// List buckets of the active account.
    ListBuckets,
    ListPage {
        req_id: ReqId,
        bucket: String,
        prefix: String,
        start_token: Option<String>,
        page_size: u32,
    },
    /// Cancels an in-flight request; it then produces no event.
    CancelRequest { req_id: ReqId },
    /// ListBuckets with unsaved dialog values (ACC-5). `credentials: None` uses the stored keys
    /// of an already unlocked or keyring-backed account.
    TestConnection {
        req_id: ReqId,
        account: Account,
        settings: Settings,
        credentials: Option<Credentials>,
    },
}

#[derive(Debug)]
pub enum Event {
    AccountReady {
        account_id: Uuid,
    },
    NeedMasterPassword {
        account_id: Uuid,
        wrong_password: bool,
    },
    AccountError {
        account_id: Uuid,
        message: String,
    },
    Buckets {
        account_id: Uuid,
        result: Result<Vec<BucketInfo>, String>,
    },
    Page {
        req_id: ReqId,
        result: Result<Page, String>,
    },
    /// `Ok` carries the number of buckets seen.
    ConnectionTested {
        req_id: ReqId,
        result: Result<usize, String>,
    },
}
