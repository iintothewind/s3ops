//! Read-only tests against real AWS; ignored by default. Run with
//! `cargo test -p s3ops-core --test live_aws -- --ignored` and these variables set:
//! `S3OPS_TEST_ACCESS_KEY`, `S3OPS_TEST_SECRET_KEY`, `S3OPS_TEST_BUCKET`, `S3OPS_TEST_REGION`.

use s3ops_core::config::{Account, AccountKind, DEFAULT_REGION, Settings};
use s3ops_core::s3::{PropValue, S3Session, UrlStatus};
use s3ops_core::secrets::Credentials;
use s3ops_core::sftp::SshPaths;
use s3ops_core::storage::Matcher;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn session() -> S3Session {
    // Default region us-east-1: buckets elsewhere must still work (BKT-3).
    let account = Account::new("live", AccountKind::AmazonS3);
    assert_eq!(account.region, DEFAULT_REGION);
    let creds = Credentials::new(env("S3OPS_TEST_ACCESS_KEY"), env("S3OPS_TEST_SECRET_KEY"));
    S3Session::new(account, Settings::default(), creds)
}

#[test]
#[ignore = "needs AWS credentials in S3OPS_TEST_*"]
fn live_list_buckets_and_pages_across_regions() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let s = session();
    let bucket = env("S3OPS_TEST_BUCKET");

    let buckets = rt.block_on(s.list_buckets()).unwrap();
    assert!(buckets.iter().any(|b| b.name == bucket), "{bucket} not listed");
    assert!(buckets.windows(2).all(|w| w[0].name <= w[1].name));

    assert_eq!(rt.block_on(s.bucket_region(&bucket)).unwrap(), env("S3OPS_TEST_REGION"));

    let p1 = rt.block_on(s.list_page(&bucket, "", None, 100)).unwrap();
    assert!(!p1.is_empty());
    assert!(p1.len() <= 100);
    if let Some(token) = p1.next_token.clone() {
        let p2 = rt.block_on(s.list_page(&bucket, "", Some(token), 100)).unwrap();
        assert!(p2.folders.iter().all(|f| !p1.folders.contains(f)));
    }

    // Bucket properties: every row is present; region is the real one.
    let props = rt.block_on(s.bucket_props(&bucket)).unwrap();
    assert_eq!(props.len(), 11);
    assert_eq!(props[0].1, PropValue::Value(env("S3OPS_TEST_REGION")));
    for (label, value) in &props {
        assert!(!matches!(value, PropValue::Error(_)), "{label}: {value:?}");
    }

    // First object found by a recursive search drives head, URL and presign checks.
    let mut found = None;
    let matcher = Matcher::new("*").unwrap();
    rt.block_on(s.search(&bucket, "", &matcher, 1, |c| {
        found = found.take().or_else(|| c.matches.first().cloned())
    }))
    .unwrap();
    let object = found.expect("bucket has at least one object");

    let head = rt.block_on(s.head_object(&bucket, &object.key)).unwrap();
    let length = object.size.to_string();
    assert!(head.headers.iter().any(|(k, v)| k == "content-length" && *v == length));

    let urls = rt.block_on(s.web_urls(&bucket, vec![object.key.clone()])).unwrap();
    assert!(urls[0].url.starts_with(&format!(
        "https://{bucket}.s3.{}.amazonaws.com/",
        env("S3OPS_TEST_REGION")
    )));
    assert!(
        matches!(urls[0].status, UrlStatus::Public | UrlStatus::NotPublic),
        "{:?}",
        urls[0]
    );

    let presigned = rt.block_on(s.presign_get(&bucket, &object.key, 300)).unwrap();
    let body = rt.block_on(async { reqwest::get(&presigned).await.unwrap().bytes().await.unwrap() });
    assert_eq!(body.len() as u64, object.size);

    // Descend into the first folder.
    if let Some(folder) = p1.folders.first() {
        let sub = rt.block_on(s.list_page(&bucket, folder, None, 100)).unwrap();
        assert!(sub.folders.iter().all(|f| f.starts_with(folder.as_str())));
        assert!(sub.objects.iter().all(|o| o.key.starts_with(folder.as_str())));
    }
}

/// Uploads (incl. a multipart upload and a cancelled one) under `s3ops-test/<uuid>/` and deletes
/// everything below that prefix afterwards.
#[test]
#[ignore = "needs AWS credentials in S3OPS_TEST_*; writes and deletes under s3ops-test/"]
fn live_upload_multipart_cancel_and_cleanup() {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use aws_sdk_s3::config::{BehaviorVersion, Credentials as SdkCredentials, Region};
    use s3ops_core::config::SecretRef;
    use s3ops_core::events::{Command, Event};
    use s3ops_core::secrets::seal;
    use s3ops_core::service::CoreHandle;
    use s3ops_core::transfer::{TaskAction, TaskKind, TaskState};

    let bucket = env("S3OPS_TEST_BUCKET");
    let prefix = format!("s3ops-test/{}/", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let sdk = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(env("S3OPS_TEST_REGION")))
            .credentials_provider(SdkCredentials::new(
                env("S3OPS_TEST_ACCESS_KEY"),
                env("S3OPS_TEST_SECRET_KEY"),
                None,
                None,
                "test",
            ))
            .build(),
    );

    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    let mut data = vec![0u8; 12 * 1024 * 1024 + 7];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i * 31 % 251) as u8;
    }
    std::fs::write(local.path().join("multi part.bin"), &data).unwrap();
    std::fs::write(local.path().join("cancel.bin"), vec![1u8; 20 * 1024 * 1024]).unwrap();

    let mut settings = Settings::default();
    settings.upload.multipart_threshold_mib = 5;
    settings.upload.part_size_mib = 5;
    settings.upload.parts_per_file = 3;
    // Slow enough that the cancel arrives while parts are still in flight.
    settings.network.upload_limit_kibps = 4096;
    settings.download.multithread_threshold_mib = 5;
    settings.download.chunk_size_mib = 2;
    settings.download.ranges_per_file = 3;
    // About 3 s for 12 MiB, so a pause lands mid-download.
    settings.network.download_limit_kibps = 4096;
    let mut account = Account::new("live", AccountKind::AmazonS3);
    let creds = Credentials::new(env("S3OPS_TEST_ACCESS_KEY"), env("S3OPS_TEST_SECRET_KEY"));
    account.secret = SecretRef::Master(seal("pw", &creds.clone().into()).unwrap());
    let account_id = account.id;
    let core = CoreHandle::start(Arc::new(|| {}), &local.path().join("data").join("transfers.db"), SshPaths::default()).unwrap();
    core.send(Command::SetAccount { account, settings });
    core.send(Command::Unlock {
        account_id,
        password: "pw".into(),
    });

    #[derive(Default)]
    struct Seen {
        ids: HashMap<String, u64>,
        states: HashMap<u64, TaskState>,
        progress: HashMap<u64, u64>,
    }
    impl Seen {
        fn state(&self, name: &str) -> Option<TaskState> {
            self.ids.get(name).and_then(|id| self.states.get(id)).copied()
        }
        fn pump(&mut self, core: &CoreHandle, done: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(300);
            while !done(self) {
                assert!(Instant::now() < deadline, "timed out: {:?}", self.states);
                match core.try_recv() {
                    Some(Event::TaskAdded(info)) => {
                        let name = info.key.rsplit('/').next().unwrap();
                        let name = match info.kind {
                            // Copy/Move never run in this test; kept exhaustive on purpose.
                            TaskKind::Upload | TaskKind::Copy | TaskKind::Move => name.to_owned(),
                            TaskKind::Download => format!("dl:{name}"),
                            TaskKind::Delete => continue,
                        };
                        self.ids.insert(name, info.id);
                    }
                    Some(Event::TaskState { id, state, error }) => {
                        assert!(state != TaskState::Failed, "task {id} failed: {error:?}");
                        self.states.insert(id, state);
                    }
                    Some(Event::TaskProgress { id, bytes_done, .. }) => {
                        self.progress.insert(id, bytes_done);
                    }
                    Some(_) => {}
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        }
    }
    let mut seen = Seen::default();

    let enqueue = |name: &str| Command::EnqueueUploads {
        bucket: bucket.clone(),
        prefix: prefix.clone(),
        paths: vec![local.path().join(name)],
    };

    // Multipart upload (3 parts of 5 MiB) arrives intact.
    core.send(enqueue("multi part.bin"));
    seen.pump(&core, |s| s.state("multi part.bin") == Some(TaskState::Completed));

    // Download the folder back in ranges, pausing once mid-way (FIL-3, TRF-5, TRF-6).
    core.send(Command::EnqueueDownloads {
        bucket: bucket.clone(),
        root: "s3ops-test/".into(),
        files: Vec::new(),
        prefixes: vec![prefix.clone()],
        target_dir: local.path().join("dl"),
    });
    seen.pump(&core, |s| {
        s.ids
            .get("dl:multi part.bin")
            .and_then(|id| s.progress.get(id))
            .is_some_and(|b| *b > 0)
    });
    let download_id = seen.ids["dl:multi part.bin"];
    core.send(Command::TaskCtl {
        id: download_id,
        action: TaskAction::Pause,
    });
    seen.pump(&core, |s| s.states.get(&download_id) == Some(&TaskState::Paused));
    core.send(Command::TaskCtl {
        id: download_id,
        action: TaskAction::Resume,
    });
    seen.pump(&core, |s| s.states.get(&download_id) == Some(&TaskState::Completed));
    let uuid_dir = prefix.trim_start_matches("s3ops-test/").trim_end_matches('/');
    let downloaded = std::fs::read(local.path().join("dl").join(uuid_dir).join("multi part.bin")).unwrap();
    let downloaded_ok = downloaded == data;

    // Cancel a multipart upload mid-way: no object and no unfinished upload remains.
    core.send(enqueue("cancel.bin"));
    seen.pump(&core, |s| {
        s.ids
            .get("cancel.bin")
            .and_then(|id| s.progress.get(id))
            .is_some_and(|b| *b > 0)
    });
    let cancel_id = seen.ids["cancel.bin"];
    core.send(Command::TaskCtl {
        id: cancel_id,
        action: TaskAction::Cancel,
    });
    seen.pump(&core, |s| s.states.get(&cancel_id) == Some(&TaskState::Cancelled));
    std::thread::sleep(Duration::from_secs(3));

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert!(downloaded_ok, "downloaded file differs from the uploaded one");
        rt.block_on(async {
            let key = format!("{prefix}multi part.bin");
            let got = sdk.get_object().bucket(&bucket).key(&key).send().await.unwrap();
            let body = got.body.collect().await.unwrap().into_bytes();
            assert!(body[..] == data[..], "multipart object differs");

            let cancelled = sdk
                .head_object()
                .bucket(&bucket)
                .key(format!("{prefix}cancel.bin"))
                .send()
                .await;
            assert!(cancelled.is_err(), "cancelled upload left an object");
            let pending = sdk
                .list_multipart_uploads()
                .bucket(&bucket)
                .prefix(&prefix)
                .send()
                .await
                .unwrap();
            assert!(
                pending.uploads().is_empty(),
                "cancelled multipart upload was not aborted"
            );
        })
    }));

    // Cleanup regardless of the outcome above.
    rt.block_on(async {
        let pending = sdk
            .list_multipart_uploads()
            .bucket(&bucket)
            .prefix(&prefix)
            .send()
            .await
            .unwrap();
        for u in pending.uploads() {
            let _ = sdk
                .abort_multipart_upload()
                .bucket(&bucket)
                .key(u.key().unwrap_or_default())
                .upload_id(u.upload_id().unwrap_or_default())
                .send()
                .await;
        }
        let listed = sdk
            .list_objects_v2()
            .bucket(&bucket)
            .prefix(&prefix)
            .send()
            .await
            .unwrap();
        for o in listed.contents() {
            sdk.delete_object()
                .bucket(&bucket)
                .key(o.key().unwrap())
                .send()
                .await
                .unwrap();
        }
        let left = sdk
            .list_objects_v2()
            .bucket(&bucket)
            .prefix(&prefix)
            .send()
            .await
            .unwrap();
        assert_eq!(left.key_count(), Some(0), "cleanup left objects under {prefix}");
    });
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Server-side copy, move and folder delete under `s3ops-test/<uuid>/`; the delete phase is also
/// the cleanup, with an SDK fallback for failed runs.
#[test]
#[ignore = "needs AWS credentials in S3OPS_TEST_*; writes and deletes under s3ops-test/"]
fn live_copy_move_and_delete() {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use aws_sdk_s3::config::{BehaviorVersion, Credentials as SdkCredentials, Region};
    use s3ops_core::config::SecretRef;
    use s3ops_core::events::{Command, Event};
    use s3ops_core::secrets::seal;
    use s3ops_core::service::CoreHandle;
    use s3ops_core::transfer::TaskState;

    let bucket = env("S3OPS_TEST_BUCKET");
    let prefix = format!("s3ops-test/{}/", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let sdk = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(env("S3OPS_TEST_REGION")))
            .credentials_provider(SdkCredentials::new(
                env("S3OPS_TEST_ACCESS_KEY"),
                env("S3OPS_TEST_SECRET_KEY"),
                None,
                None,
                "test",
            ))
            .build(),
    );

    let body = b"s3ops copy/move test".to_vec();
    for key in [format!("{prefix}src/a.txt"), format!("{prefix}src/sub/b.txt")] {
        rt.block_on(
            sdk.put_object()
                .bucket(&bucket)
                .key(key)
                .body(body.clone().into())
                .send(),
        )
        .unwrap();
    }

    let local = tempfile::Builder::new().prefix("s3ops-test-").tempdir().unwrap();
    let mut account = Account::new("live", AccountKind::AmazonS3);
    let creds = Credentials::new(env("S3OPS_TEST_ACCESS_KEY"), env("S3OPS_TEST_SECRET_KEY"));
    account.secret = SecretRef::Master(seal("pw", &creds.clone().into()).unwrap());
    let account_id = account.id;
    let core = CoreHandle::start(Arc::new(|| {}), &local.path().join("transfers.db"), SshPaths::default()).unwrap();
    core.send(Command::SetAccount {
        account,
        settings: Settings::default(),
    });
    core.send(Command::Unlock {
        account_id,
        password: "pw".into(),
    });

    /// Collects task states until `expect` tasks are all completed.
    #[derive(Default)]
    struct Seen {
        states: HashMap<u64, TaskState>,
    }
    impl Seen {
        fn pump(&mut self, core: &CoreHandle, expect: usize) {
            let deadline = Instant::now() + Duration::from_secs(300);
            while self.states.len() < expect || !self.states.values().all(|s| matches!(s, TaskState::Completed)) {
                assert!(Instant::now() < deadline, "timed out: {:?}", self.states);
                match core.try_recv() {
                    Some(Event::TaskAdded(info)) => {
                        self.states.insert(info.id, TaskState::Queued);
                    }
                    Some(Event::TaskState { id, state, error }) => {
                        assert_ne!(state, TaskState::Failed, "task failed: {error:?}");
                        self.states.insert(id, state);
                    }
                    Some(_) => {}
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        }
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Copy: one file plus the folder below it; both land under `dst/`, sources remain.
        core.send(Command::EnqueueCopies {
            bucket: bucket.clone(),
            root: format!("{prefix}src/"),
            dest_prefix: format!("{prefix}dst/"),
            files: vec![(format!("{prefix}src/a.txt"), body.len() as u64)],
            prefixes: vec![format!("{prefix}src/sub/")],
            as_move: false,
        });
        let mut seen = Seen::default();
        seen.pump(&core, 2);
        for key in [format!("{prefix}dst/a.txt"), format!("{prefix}dst/sub/b.txt")] {
            let got = rt.block_on(sdk.get_object().bucket(&bucket).key(key.clone()).send());
            assert!(got.is_ok(), "copy missing {key}: {got:?}");
            let bytes = rt.block_on(async { got.unwrap().body.collect().await.unwrap().into_bytes() });
            assert_eq!(&bytes[..], &body[..]);
        }
        assert!(
            rt.block_on(
                sdk.head_object()
                    .bucket(&bucket)
                    .key(format!("{prefix}src/a.txt"))
                    .send()
            )
            .is_ok()
        );

        // Move: `a.txt` to `moved/`; its source disappears with the copy.
        core.send(Command::EnqueueCopies {
            bucket: bucket.clone(),
            root: format!("{prefix}src/"),
            dest_prefix: format!("{prefix}moved/"),
            files: vec![(format!("{prefix}src/a.txt"), body.len() as u64)],
            prefixes: Vec::new(),
            as_move: true,
        });
        let mut seen = Seen::default();
        seen.pump(&core, 1);
        assert!(
            rt.block_on(
                sdk.head_object()
                    .bucket(&bucket)
                    .key(format!("{prefix}moved/a.txt"))
                    .send()
            )
            .is_ok()
        );
        assert!(
            rt.block_on(
                sdk.head_object()
                    .bucket(&bucket)
                    .key(format!("{prefix}src/a.txt"))
                    .send()
            )
            .is_err(),
            "move left the source behind"
        );

        // Delete: one folder key wipes everything below it — this is also the cleanup.
        core.send(Command::EnqueueDeletes {
            bucket: bucket.clone(),
            keys: vec![prefix.clone()],
        });
        let mut seen = Seen::default();
        seen.pump(&core, 1);
    }));

    // SDK fallback for a failed run; then nothing may remain under the prefix.
    rt.block_on(async {
        let listed = sdk
            .list_objects_v2()
            .bucket(&bucket)
            .prefix(&prefix)
            .send()
            .await
            .unwrap();
        for o in listed.contents() {
            sdk.delete_object()
                .bucket(&bucket)
                .key(o.key().unwrap())
                .send()
                .await
                .unwrap();
        }
        let left = sdk
            .list_objects_v2()
            .bucket(&bucket)
            .prefix(&prefix)
            .send()
            .await
            .unwrap();
        assert_eq!(left.key_count(), Some(0), "cleanup left objects under {prefix}");
    });
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
#[ignore = "needs AWS credentials in S3OPS_TEST_*; writes and deletes under s3ops-test/"]
fn live_create_folder_markers() {
    use aws_sdk_s3::config::{BehaviorVersion, Credentials as SdkCredentials, Region};

    let bucket = env("S3OPS_TEST_BUCKET");
    let prefix = format!("s3ops-test/{}/", uuid::Uuid::new_v4());
    let key = format!("{prefix}a/b/");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let s = session();

    // mkdir -p: both levels get zero-byte markers and show up as folders in a delimited listing.
    assert_eq!(rt.block_on(s.create_folder(&bucket, &key)).unwrap(), true);
    let page = rt.block_on(s.list_page(&bucket, &prefix, None, 100)).unwrap();
    assert!(page.folders.contains(&format!("{prefix}a/")), "{:?}", page.folders);
    // Idempotent: the target exists now (its own marker), so nothing is written again.
    assert_eq!(rt.block_on(s.create_folder(&bucket, &key)).unwrap(), false);

    let result: std::thread::Result<()> = std::panic::catch_unwind(|| {
        rt.block_on(async {
            // Cleanup through the SDK: only keys under our unique prefix are touched.
            let sdk = aws_sdk_s3::Client::from_conf(
                aws_sdk_s3::Config::builder()
                    .behavior_version(BehaviorVersion::latest())
                    .region(Region::new(env("S3OPS_TEST_REGION")))
                    .credentials_provider(SdkCredentials::new(
                        env("S3OPS_TEST_ACCESS_KEY"),
                        env("S3OPS_TEST_SECRET_KEY"),
                        None,
                        None,
                        "test",
                    ))
                    .build(),
            );
            for level in [&key, &format!("{prefix}a/")] {
                sdk.delete_object().bucket(&bucket).key(level).send().await.unwrap();
            }
        });
    });
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
