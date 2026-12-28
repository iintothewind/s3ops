//! File log (LOG-1): failed requests and Event log lines reach the daily log file. Runs in its
//! own test binary because the logger is process-global.

use std::sync::Arc;
use std::time::{Duration, Instant};

use s3ops_core::sftp::SshPaths;
use s3ops_core::events::{Command, Event};
use s3ops_core::logging;
use s3ops_core::service::CoreHandle;
use s3ops_core::transfer::LogLevel;

#[test]
fn failed_requests_reach_the_event_log_and_the_file() {
    let dir = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    let logs = dir.path().join("logs");
    let guard = logging::init(&logs).unwrap();
    let core = CoreHandle::start(Arc::new(|| {}), &dir.path().join("transfers.db"), SshPaths::default()).unwrap();
    // No active account: the listing fails.
    core.send(Command::ListPage {
        req_id: 1,
        bucket: "b".into(),
        prefix: String::new(),
        start_token: None,
        page_size: 100,
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut logged = None;
    while logged.is_none() {
        assert!(Instant::now() < deadline, "no Event log line");
        match core.try_recv() {
            Some(Event::Log { level, message }) => logged = Some((level, message)),
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    let (level, message) = logged.unwrap();
    assert_eq!(level, LogLevel::Error);
    assert_eq!(message, "Listing failed: no active account");
    drop(core);
    drop(guard);

    let files: Vec<_> = std::fs::read_dir(&logs).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("s3ops.") && name.ends_with(".log"), "{name}");
    let text = std::fs::read_to_string(&files[0]).unwrap();
    assert!(
        text.contains("ERROR") && text.contains("Listing failed: no active account"),
        "{text}"
    );
}
